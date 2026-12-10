//! `lanemux dashboard`: a realtime terminal view of a serving gateway.
//!
//! The screen is a client, not a second server: it talks to the running
//! gateway over `/_system/stats` and `/_system/decisions` with the same client
//! key every other client uses. Reading the SQLite file directly would fight
//! the serving process for WAL, and the live in-memory state is the truth
//! while it serves.
//!
//! Everything except the terminal plumbing is pure: [`App`] owns the last
//! sample, the feed, the filters and the paused bit, and [`App::render`] draws
//! it into any ratatui [`Frame`]. The tests drive that with `TestBackend`, so
//! no test ever opens a socket.

use std::io;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::{CrosstermBackend, TestBackend};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::{Frame, Terminal, TerminalOptions, Viewport};
use serde::Deserialize;

use crate::clock::{iso_utc, parse_iso_utc};
use crate::config::{AuthMode, Config, ConfigError, resolve_config_path};
use crate::setup::{self, SetupEnv};
use crate::stats::{ModeStatsView, ProviderStatsView, QuotaView, StatsResponse};

/// The width below which the mode table drops its compression and latency
/// columns instead of wrapping into mush.
pub const NARROW_WIDTH: u16 = 90;

/// How long one stats/decisions poll may take before it reads as "not
/// serving", matching `doctor`'s own 3 s health timeout.
const FETCH_TIMEOUT: Duration = Duration::from_secs(3);

/// The quiet retry cadence while the gateway is down.
const RETRY_INTERVAL: Duration = Duration::from_secs(3);

/// A pty created by `script` (or another non-interactive harness) can report
/// a 0x0 window. Rendering into that would emit an empty frame and nothing
/// else, so a zero size falls back to a full, readable viewport.
pub const FALLBACK_WIDTH: u16 = 120;
pub const FALLBACK_HEIGHT: u16 = 40;

/// The width `--once` uses when stdout is not a terminal and `--width` is
/// absent.
const ONCE_WIDTH: u16 = 120;

/// Options for [`run`]. Every field defaults, so the command works with no
/// config and no flags.
#[derive(Debug, Clone, Default)]
pub struct DashboardOptions {
    pub config_path: Option<PathBuf>,
    pub interval: Option<Duration>,
    pub history: Option<usize>,
    /// Fetch once, render one frame to stdout and exit; no raw mode.
    pub once: bool,
    /// Width for `--once`; `None` detects the terminal, then falls back to 120.
    pub width: Option<u16>,
}

/// One decision row from `/_system/decisions`, decoded for the feed.
#[derive(Debug, Clone, Deserialize)]
pub struct DecisionView {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub at: String,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub mode_from: Option<String>,
    #[serde(default)]
    pub score: f64,
    #[serde(default)]
    pub why: Vec<String>,
    #[serde(default)]
    pub degraded: Vec<String>,
    #[serde(default)]
    pub hedge: Option<String>,
    #[serde(default)]
    pub compression: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DecisionsResponse {
    #[serde(default)]
    decisions: Vec<DecisionView>,
}

/// Why the last poll failed. Rendered exactly like `doctor`'s service line.
#[derive(Debug, Clone)]
struct Failure {
    reason: String,
    url: String,
}

/// Everything the screen shows. Ingest and render are separated so the pause
/// and filter tests can exercise the feed without a terminal or a socket.
pub struct App {
    /// Gateway origin, `http://127.0.0.1:8787`.
    pub origin: String,
    pub interval: Duration,
    pub history: usize,
    pub paused: bool,
    pub help: bool,
    pub provider_filter: Option<String>,
    pub mode_filter: Option<String>,
    stats: Option<StatsResponse>,
    feed: Vec<DecisionView>,
    failure: Option<Failure>,
    last_success_ms: Option<i64>,
    stats_url: String,
    decisions_url: String,
}

impl App {
    pub fn new(origin: impl Into<String>, interval: Duration, history: usize) -> Self {
        let origin = origin.into();
        let stats_url = format!("{origin}/_system/stats");
        Self {
            decisions_url: format!("{origin}/_system/decisions"),
            stats_url: stats_url.clone(),
            origin,
            interval,
            history: history.max(1),
            paused: false,
            help: false,
            provider_filter: None,
            mode_filter: None,
            stats: None,
            feed: Vec::new(),
            // A fresh dashboard has no sample yet. Paint that honestly on the
            // first frame instead of an empty screen while the first fetch is
            // still in flight; a successful sample clears it immediately.
            failure: Some(Failure {
                reason: "waiting for the first sample".to_owned(),
                url: stats_url,
            }),
            last_success_ms: None,
        }
    }

    /// A successful poll. The feed is replaced only while the view is live:
    /// pausing freezes it, but the aggregates and the ingress keep moving.
    pub fn ingest_sample(
        &mut self,
        stats: StatsResponse,
        mut decisions: Vec<DecisionView>,
        now_ms: i64,
    ) {
        self.stats = Some(stats);
        self.failure = None;
        self.last_success_ms = Some(now_ms);
        if !self.paused {
            // The endpoint already returns newest first.
            decisions.truncate(self.history);
            self.feed = decisions;
        }
    }

    /// A failed poll. The previous sample is kept (the failure screen only
    /// hides it) so recovery is instant once the gateway answers again.
    pub fn ingest_failure(&mut self, reason: impl Into<String>) {
        self.failure = Some(Failure {
            reason: reason.into(),
            url: self.stats_url.clone(),
        });
    }

    pub fn failure_reason(&self) -> Option<&str> {
        self.failure.as_ref().map(|failure| failure.reason.as_str())
    }

    pub fn stats(&self) -> Option<&StatsResponse> {
        self.stats.as_ref()
    }

    pub fn feed(&self) -> &[DecisionView] {
        &self.feed
    }

    pub fn toggle_pause(&mut self) {
        self.paused = !self.paused;
    }

    pub fn toggle_help(&mut self) {
        self.help = !self.help;
    }

    pub fn provider_names(&self) -> Vec<String> {
        self.stats
            .as_ref()
            .map(|stats| stats.providers.iter().map(|p| p.id.clone()).collect())
            .unwrap_or_default()
    }

    pub fn mode_names(&self) -> Vec<String> {
        self.stats
            .as_ref()
            .map(|stats| stats.modes.iter().map(|m| m.id.clone()).collect())
            .unwrap_or_default()
    }

    /// `f`: all → first provider → … → all.
    pub fn cycle_provider_filter(&mut self) {
        self.provider_filter = next_filter(&self.provider_names(), self.provider_filter.as_deref());
    }

    /// `m`: all → first mode → … → all.
    pub fn cycle_mode_filter(&mut self) {
        self.mode_filter = next_filter(&self.mode_names(), self.mode_filter.as_deref());
    }

    /// Decisions that match the active filters, newest first.
    pub fn visible_feed(&self) -> Vec<&DecisionView> {
        self.feed
            .iter()
            .filter(|decision| {
                self.provider_filter
                    .as_deref()
                    .is_none_or(|provider| decision.provider == provider)
            })
            .filter(|decision| {
                self.mode_filter
                    .as_deref()
                    .is_none_or(|mode| decision.mode.as_deref() == Some(mode))
            })
            .collect()
    }

    /// Handle a key. Returns `true` when the dashboard should exit.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind != KeyEventKind::Press {
            return false;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return true;
        }
        if self.help {
            match key.code {
                KeyCode::Esc | KeyCode::Char('?') => {
                    self.help = false;
                    return false;
                }
                KeyCode::Char('q') => return true,
                _ => return false,
            }
        }
        match key.code {
            KeyCode::Char('q') => true,
            KeyCode::Char(' ') => {
                self.toggle_pause();
                false
            }
            KeyCode::Char('f') => {
                self.cycle_provider_filter();
                false
            }
            KeyCode::Char('m') => {
                self.cycle_mode_filter();
                false
            }
            KeyCode::Char('?') => {
                self.toggle_help();
                false
            }
            KeyCode::Esc => false,
            _ => false,
        }
    }

    /// Draw the whole screen. One frame, no tabs, no scrolling history: the
    /// area is fixed and only the feed tail is shown.
    pub fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        if let Some(failure) = &self.failure {
            self.render_failure(frame, area, failure);
            return;
        }

        let provider_rows = self
            .stats
            .as_ref()
            .map(|stats| stats.providers.len())
            .unwrap_or(0)
            .max(1) as u16;
        let mode_rows = self
            .stats
            .as_ref()
            .map(|stats| stats.modes.len())
            .unwrap_or(0)
            .max(1) as u16;

        let chunks = Layout::vertical([
            Constraint::Length(1), // header
            Constraint::Length(1), // provider column titles
            Constraint::Length(provider_rows),
            Constraint::Length(1), // rule
            Constraint::Length(1), // mode column titles
            Constraint::Length(mode_rows),
            Constraint::Length(1), // rule
            Constraint::Min(1),    // decision feed
            Constraint::Length(1), // keybindings
        ])
        .split(area);

        self.render_header(frame, chunks[0]);
        self.render_providers(frame, chunks[1], chunks[2]);
        render_rule(frame, chunks[3]);
        self.render_modes(frame, chunks[4], chunks[5]);
        render_rule(frame, chunks[6]);
        self.render_feed(frame, chunks[7]);
        render_footer(frame, chunks[8]);

        if self.help {
            render_help(frame, area);
        }
    }

    fn render_header(&self, frame: &mut Frame, area: Rect) {
        let mut header = match &self.stats {
            Some(stats) => format!(
                " lanemux ─ {} ─ up {} ─ {:.0} req/min ─ p50 {} p95 {} ─ ${:.4} today",
                stats.bind,
                human_duration(stats.uptime_seconds),
                stats.rpm,
                human_latency(stats.latency.p50_ms as f64),
                human_latency(stats.latency.p95_ms as f64),
                stats.today.spend_usd,
            ),
            None => format!(" lanemux ─ {} ─ connecting…", self.origin),
        };
        if self.paused {
            header.push_str(" ─ PAUSED");
        }
        if let Some(provider) = &self.provider_filter {
            header.push_str(&format!(" ─ provider={provider}"));
        }
        if let Some(mode) = &self.mode_filter {
            header.push_str(&format!(" ─ mode={mode}"));
        }
        let style = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(header, style))),
            area,
        );
    }

    fn render_providers(&self, frame: &mut Frame, titles: Rect, rows: Rect) {
        let header = format!(
            "{:<14} {:<7} {:<30} {:>12} {:>7} {}",
            "PROVIDER", "STATE", "QUOTA", "RPM", "ERR", "LAST ERROR"
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                header,
                Style::default().add_modifier(Modifier::BOLD),
            ))),
            titles,
        );

        let mut lines = Vec::new();
        if let Some(stats) = &self.stats {
            let now = self.last_success_ms.unwrap_or(0);
            for provider in &stats.providers {
                lines.push(provider_line(provider, now));
            }
        }
        if lines.is_empty() {
            lines.push(Line::from(" —"));
        }
        frame.render_widget(Paragraph::new(Text::from(lines)), rows);
    }

    fn render_modes(&self, frame: &mut Frame, titles: Rect, rows: Rect) {
        let narrow = frame.area().width < NARROW_WIDTH;
        let title = if narrow {
            format!(
                "{:<10} {:>7} {:>13} {:>14}",
                "MODE", "REQ", "SPEND", "SAVED TOKENS"
            )
        } else {
            format!(
                "{:<10} {:>7} {:>13} {:>11} {:>14} {:>13}",
                "MODE", "REQ", "SPEND", "COMPRESSED", "SAVED TOKENS", "AVG LATENCY"
            )
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                title,
                Style::default().add_modifier(Modifier::BOLD),
            ))),
            titles,
        );

        let mut lines = Vec::new();
        if let Some(stats) = &self.stats {
            for mode in &stats.modes {
                lines.push(mode_line(mode, narrow));
            }
        }
        if lines.is_empty() {
            lines.push(Line::from(" —"));
        }
        frame.render_widget(Paragraph::new(Text::from(lines)), rows);
    }

    fn render_feed(&self, frame: &mut Frame, area: Rect) {
        let visible = self.visible_feed();
        let mut lines = Vec::new();
        if visible.is_empty() {
            lines.push(Line::from(
                match (&self.provider_filter, &self.mode_filter) {
                    (None, None) => " no decisions yet".to_owned(),
                    _ => " no decisions match the filter".to_owned(),
                },
            ));
        }
        for decision in visible {
            let time = decision.at.get(11..19).unwrap_or(decision.at.as_str());
            let mode = decision
                .mode_from
                .as_deref()
                .map(|from| format!("{from}→{}", decision.mode.as_deref().unwrap_or("?")))
                .or_else(|| decision.mode.clone())
                .unwrap_or_else(|| "pin".to_owned());
            let target = format!("{}/{}", decision.provider, decision.model);
            let why = if decision.why.is_empty() {
                "—".to_owned()
            } else {
                decision.why.join(",")
            };
            let glyph = if decision.hedge.is_some() {
                "↷"
            } else if decision.degraded.is_empty() {
                "✓"
            } else {
                "!"
            };
            lines.push(Line::from(format!(
                " {time}  {mode:<6} {target:<28} {:>5}  {why:<22} {:>6}  {glyph}",
                format_score(decision.score),
                "—",
            )));
        }
        frame.render_widget(Paragraph::new(Text::from(lines)), area);
    }

    fn render_failure(&self, frame: &mut Frame, area: Rect, failure: &Failure) {
        let last = self
            .last_success_ms
            .map(iso_utc)
            .unwrap_or_else(|| "never".to_owned());
        let lines = vec![
            Line::from(Span::styled(
                "lanemux dashboard",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                format!(" not serving ({})", failure.reason),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )),
            Line::from(format!(" url: {}", failure.url)),
            Line::from(format!(" last successful sample: {last}")),
            Line::from(""),
            Line::from(" retrying quietly every 3s · q quit"),
        ];
        frame.render_widget(Paragraph::new(Text::from(lines)), area);
    }
}

fn next_filter(options: &[String], current: Option<&str>) -> Option<String> {
    if options.is_empty() {
        return None;
    }
    match current {
        None => Some(options[0].clone()),
        Some(current) => options
            .iter()
            .position(|option| option == current)
            .and_then(|index| options.get(index + 1).cloned()),
    }
}

fn provider_line(provider: &ProviderStatsView, now_ms: i64) -> Line<'static> {
    let state_style = if provider.state == "ok" {
        Style::default().fg(Color::Green)
    } else {
        Style::default().fg(Color::Red)
    };
    let error = match &provider.last_error {
        Some(error) => format!(
            "{} {}",
            error.message,
            human_age(now_ms, parse_iso_utc(&error.at).unwrap_or(now_ms))
        ),
        None => "—".to_owned(),
    };
    Line::from(vec![
        Span::raw(format!("{:<14} ", truncate(&provider.id, 13))),
        Span::styled(format!("{:<7} ", provider.state), state_style),
        Span::raw(format!(
            "{:<30} {:>12} {:>6.1}% {}",
            truncate(&quota_cell(provider.quota.as_ref(), &provider.quotas), 29),
            format!("{} {}", spark(provider.rpm), provider.rpm),
            provider.error_rate * 100.0,
            error,
        )),
    ])
}

fn mode_line(mode: &ModeStatsView, narrow: bool) -> Line<'static> {
    let savings = human_tokens(mode.saved_tokens);
    let compressed = format!("{:.0}%", mode.compressed_share * 100.0);
    let latency = human_latency(mode.avg_latency_ms);
    if narrow {
        Line::from(format!(
            "{:<10} {:>7} {:>13} {:>14}",
            mode.id,
            mode.requests,
            money(mode.spend_usd),
            savings
        ))
    } else {
        Line::from(format!(
            "{:<10} {:>7} {:>13} {:>11} {:>14} {:>13}",
            mode.id,
            mode.requests,
            money(mode.spend_usd),
            compressed,
            savings,
            latency
        ))
    }
}

fn quota_cell(primary: Option<&QuotaView>, windows: &[QuotaView]) -> String {
    let Some(window) = primary else {
        let used = windows.iter().map(|window| window.used).sum::<u64>();
        return if used == 0 {
            "—".to_owned()
        } else {
            format!("used {used}")
        };
    };
    match window.limit {
        Some(limit) => format!(
            "{} {}/{} {}",
            window.kind,
            window.used,
            limit,
            quota_bar(limit.saturating_sub(window.used), limit)
        ),
        None => format!("{} {}", window.kind, window.used),
    }
}

fn quota_bar(remaining: u64, limit: u64) -> String {
    let slots = 5usize;
    let filled = if limit == 0 {
        0
    } else {
        ((remaining.min(limit) as f64 / limit as f64) * slots as f64).round() as usize
    };
    format!(
        "{}{}",
        "▰".repeat(filled.min(slots)),
        "▱".repeat(slots - filled.min(slots))
    )
}

fn spark(rpm: f64) -> String {
    let levels = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let index = ((rpm.clamp(0.0, 60.0) / 60.0) * (levels.len() - 1) as f64).round() as usize;
    let mut bar = String::new();
    for _ in 0..5 {
        bar.push(levels[index]);
    }
    bar
}

fn render_rule(frame: &mut Frame, area: Rect) {
    let rule = "─".repeat(area.width as usize);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            rule,
            Style::default().fg(Color::DarkGray),
        ))),
        area,
    );
}

fn render_footer(frame: &mut Frame, area: Rect) {
    let line = Line::from(vec![
        Span::styled(" q", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(" quit · "),
        Span::styled("space", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(" pause · "),
        Span::styled("f", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(" filter provider · "),
        Span::styled("m", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(" filter mode · "),
        Span::styled("?", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(" help"),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_help(frame: &mut Frame, area: Rect) {
    let width = area.width.saturating_sub(10).clamp(10, 72).min(area.width);
    let height = area.height.saturating_sub(6).clamp(4, 18).min(area.height);
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    let text = Text::from(vec![
        Line::from(Span::styled(
            "lanemux dashboard",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from("q      quit"),
        Line::from("space  pause the feed (ingestion continues)"),
        Line::from("f      cycle the provider filter"),
        Line::from("m      cycle the mode filter"),
        Line::from("?      toggle this help"),
        Line::from("esc    close this help"),
        Line::from(""),
        Line::from("aggregates: GET /_system/stats"),
        Line::from("feed:       GET /_system/decisions"),
        Line::from(""),
        Line::from("Filters narrow the feed only; the aggregates stay whole."),
    ]);
    frame.render_widget(
        Paragraph::new(text).block(
            Block::bordered()
                .title(" help ")
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        popup,
    );
}

fn truncate(value: &str, width: usize) -> String {
    if value.chars().count() <= width {
        return value.to_owned();
    }
    let mut truncated = value
        .chars()
        .take(width.saturating_sub(1))
        .collect::<String>();
    truncated.push('…');
    truncated
}

fn format_score(score: f64) -> String {
    if score <= 0.0 {
        "—".to_owned()
    } else {
        format!("{score:.3}")
    }
}

fn human_duration(seconds: u64) -> String {
    let hours = seconds / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}h{minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m{seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

fn human_latency(milliseconds: f64) -> String {
    if milliseconds <= 0.0 {
        "—".to_owned()
    } else if milliseconds >= 1_000.0 {
        format!("{:.1}s", milliseconds / 1_000.0)
    } else {
        format!("{milliseconds:.0}ms")
    }
}

fn human_age(now_ms: i64, at_ms: i64) -> String {
    let seconds = (now_ms - at_ms).max(0) / 1_000;
    if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3_600 {
        format!("{}m ago", seconds / 60)
    } else {
        format!("{}h{}m ago", seconds / 3_600, (seconds % 3_600) / 60)
    }
}

fn human_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn money(usd: f64) -> String {
    if usd >= 0.01 {
        format!("${usd:.4}")
    } else {
        format!("${usd:.6}")
    }
}

/// Host formatting shared with `doctor`: `0.0.0.0` is printed as loopback, an
/// IPv6 literal keeps its brackets.
pub(crate) fn origin(bind: &str, port: u16) -> String {
    let host = match bind {
        "0.0.0.0" => "127.0.0.1".to_owned(),
        "::" | "[::]" => "[::1]".to_owned(),
        value if value.contains(':') && !value.starts_with('[') => format!("[{value}]"),
        value => value.to_owned(),
    };
    format!("http://{host}:{port}")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// A stats response plus the feed, or the sentence explaining the failure.
async fn fetch(
    client: &reqwest::Client,
    app: &App,
    key: Option<&str>,
) -> Result<(StatsResponse, Vec<DecisionView>), String> {
    let stats = get_json::<StatsResponse>(client, &app.stats_url, key).await?;
    let url = format!("{}?limit={}", app.decisions_url, app.history);
    let decisions = get_json::<DecisionsResponse>(client, &url, key).await?;
    Ok((stats, decisions.decisions))
}

async fn get_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    key: Option<&str>,
) -> Result<T, String> {
    let mut request = client.get(url).timeout(FETCH_TIMEOUT);
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    match request.send().await {
        Ok(response) if response.status().is_success() => response
            .json::<T>()
            .await
            .map_err(|error| format!("{url}: {error}")),
        Ok(response) => Err(format!("HTTP {} from {url}", response.status())),
        Err(error) if error.is_timeout() => Err(format!(
            "{url}: no answer within {}s",
            FETCH_TIMEOUT.as_secs()
        )),
        Err(error) => Err(format!("{url}: {error}")),
    }
}

/// Run the dashboard until `q`. Restores the terminal on every exit path,
/// including errors from `Terminal::draw`.
pub async fn run(options: DashboardOptions) -> anyhow::Result<()> {
    let (config, config_path) = match resolve_config_path(options.config_path) {
        Ok(path) => (Config::load(&path)?, Some(path)),
        // A dashboard with no config still knows the defaults; it is a client,
        // not the server.
        Err(ConfigError::NotFound { .. }) => (Config::parse("")?, None),
        Err(error) => return Err(error.into()),
    };
    if let Some(path) = &config_path {
        tracing::debug!(path = %path.display(), "dashboard config");
    }

    let interval = options
        .interval
        .unwrap_or(Duration::from_millis(config.dashboard.interval_ms));
    let history = options.history.unwrap_or(config.dashboard.history);
    let origin = origin(&config.server.bind, config.server.port);
    let mut app = App::new(origin, interval, history);

    let env = SetupEnv::production();
    let key = setup::load_client_key(&env).map(|secret| secret.expose().to_owned());
    let missing_key = config.server.auth == AuthMode::Bearer && key.is_none();
    if missing_key {
        // The same sentence `doctor` prints for this case.
        app.ingest_failure("no client key; run `lanemux init` or `lanemux key`");
    }

    let client = reqwest::Client::builder()
        .user_agent(format!("lanemux/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(FETCH_TIMEOUT)
        .build()
        .context("building the dashboard HTTP client")?;

    if options.once {
        return run_once(&mut app, &client, key, missing_key, options.width).await;
    }

    enable_raw_mode().context("putting the terminal in raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen).context("entering the alternate screen")?;
    let backend = CrosstermBackend::new(stdout);
    // A pty without a window size reports 0x0. Fullscreen would then draw an
    // empty frame forever; a fixed fallback viewport keeps the screen visible
    // and capturable. Real terminals keep the fullscreen viewport so resizes
    // continue to work normally.
    let viewport = interactive_viewport(crossterm::terminal::size().ok());
    let mut terminal = Terminal::with_options(backend, TerminalOptions { viewport })
        .context("creating the dashboard terminal")?;
    terminal.clear().ok();

    let result = event_loop(&mut terminal, &mut app, &client, key, missing_key).await;

    disable_raw_mode().ok();
    execute!(terminal.backend_mut(), LeaveAlternateScreen).ok();
    terminal.show_cursor().ok();
    result
}

/// Pick the viewport for the live screen. A terminal that reports a real
/// window uses `Fullscreen` (so resizes work); anything else, including the
/// 0x0 pty that `script` creates, uses a fixed readable area. Without this a
/// zero-size pty accepts raw mode and draws nothing at all.
fn interactive_viewport(size: Option<(u16, u16)>) -> Viewport {
    match size {
        Some((width, height)) if width > 0 && height > 0 => Viewport::Fullscreen,
        _ => Viewport::Fixed(Rect::new(0, 0, FALLBACK_WIDTH, FALLBACK_HEIGHT)),
    }
}

/// `--once`: one fetch, one frame, no terminal state. The same [`App`] and
/// the same [`App::render`] as the interactive view, so a captured frame
/// cannot drift from what the live dashboard shows.
async fn run_once(
    app: &mut App,
    client: &reqwest::Client,
    key: Option<String>,
    missing_key: bool,
    width: Option<u16>,
) -> anyhow::Result<()> {
    if !missing_key {
        match fetch(client, app, key.as_deref()).await {
            Ok((stats, decisions)) => app.ingest_sample(stats, decisions, now_ms()),
            Err(reason) => app.ingest_failure(reason),
        }
    }
    let width = once_width(width);
    let height = once_height(app);
    let text = render_to_string(app, width, height)?;
    let mut stdout = io::stdout();
    stdout.write_all(text.as_bytes())?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

/// `--once` width: an explicit width wins, then the terminal, then 120.
fn once_width(width: Option<u16>) -> u16 {
    width
        .or_else(|| {
            crossterm::terminal::size()
                .ok()
                .filter(|(width, height)| *width > 0 && *height > 0)
                .map(|(width, _)| width)
        })
        .unwrap_or(ONCE_WIDTH)
        .max(1)
}

/// Fit the report to its content: header, both tables, the feed and the
/// keybinding line, with no dead rows. The live view stretches to the
/// terminal; a snapshot in a log should not.
fn once_height(app: &App) -> u16 {
    let provider_rows = app
        .stats()
        .map(|stats| stats.providers.len())
        .unwrap_or(0)
        .max(1);
    let mode_rows = app
        .stats()
        .map(|stats| stats.modes.len())
        .unwrap_or(0)
        .max(1);
    let feed_rows = app.visible_feed().len().max(1);
    let height = 1 + 1 + provider_rows + 1 + 1 + mode_rows + 1 + feed_rows + 1;
    height.max(8) as u16
}

/// Render one frame in memory using the interactive renderer and return it as
/// plain text. Trailing blank rows and columns are removed so the output is a
/// tidy log line set; the glyphs and column layout are unchanged.
fn render_to_string(app: &App, width: u16, height: u16) -> io::Result<String> {
    let backend = TestBackend::new(width.max(1), height.max(1));
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|frame| app.render(frame))?;
    let buffer = terminal.backend().buffer();
    let mut lines = Vec::with_capacity(buffer.area.height as usize);
    for y in 0..buffer.area.height {
        let mut line = String::new();
        for x in 0..buffer.area.width {
            let index = y as usize * buffer.area.width as usize + x as usize;
            line.push_str(buffer.content[index].symbol());
        }
        lines.push(line.trim_end().to_owned());
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    Ok(lines.join("\n"))
}

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    client: &reqwest::Client,
    key: Option<String>,
    missing_key: bool,
) -> anyhow::Result<()> {
    let mut last_fetch: Option<Instant> = None;
    loop {
        terminal.draw(|frame| app.render(frame))?;

        let cadence = if app.failure_reason().is_some() {
            RETRY_INTERVAL
        } else {
            app.interval
        };
        let due = last_fetch
            .map(|at: Instant| at.elapsed() >= cadence)
            .unwrap_or(true);

        if due {
            last_fetch = Some(Instant::now());
            // A missing key for a bearer gateway is terminal until the user
            // provisions one, so do not hammer the endpoint every 3 s.
            if !missing_key {
                match fetch(client, app, key.as_deref()).await {
                    Ok((stats, decisions)) => {
                        app.ingest_sample(stats, decisions, now_ms());
                    }
                    Err(reason) => app.ingest_failure(reason),
                }
            }
            continue;
        }

        let remaining = cadence
            .checked_sub(last_fetch.map(|at| at.elapsed()).unwrap_or_default())
            .unwrap_or(Duration::ZERO);
        let wait = remaining.min(Duration::from_millis(100));
        if event::poll(wait)? {
            match event::read()? {
                Event::Key(key) => {
                    if app.handle_key(key) {
                        return Ok(());
                    }
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::{
        LastErrorView, LatencyView, ProviderStatsView, StatsResponse, TodayView, TotalsView,
    };

    fn stats(bind: &str) -> StatsResponse {
        StatsResponse {
            status: "ok".to_owned(),
            bind: bind.to_owned(),
            started_at: "2026-01-01T00:00:00Z".to_owned(),
            uptime_seconds: 11_520,
            window_seconds: 60,
            rpm: 41.0,
            latency: LatencyView {
                p50_ms: 800,
                p95_ms: 3_100,
            },
            totals: TotalsView {
                requests: 221,
                errors: 3,
                error_rate: 0.0136,
                spend_usd: 0.0004,
                compressed_share: 0.61,
                saved_tokens: 18_000,
                avg_latency_ms: 900.0,
            },
            today: TodayView {
                requests: 221,
                errors: 3,
                spend_usd: 0.0004,
            },
            providers: vec![
                ProviderStatsView {
                    id: "copilot".to_owned(),
                    state: "ok".to_owned(),
                    quota: Some(QuotaView {
                        kind: "monthly".to_owned(),
                        used: 168,
                        limit: Some(200),
                        remaining: Some(32),
                        reset_at: "2027-01-01T00:00:00Z".to_owned(),
                    }),
                    quotas: Vec::new(),
                    rpm: 2.0,
                    requests: 120,
                    errors: 0,
                    error_rate: 0.0,
                    last_error: None,
                },
                ProviderStatsView {
                    id: "apple".to_owned(),
                    state: "down".to_owned(),
                    quota: None,
                    quotas: Vec::new(),
                    rpm: 0.0,
                    requests: 0,
                    errors: 0,
                    error_rate: 0.0,
                    last_error: Some(LastErrorView {
                        at: "2026-01-01T00:00:00Z".to_owned(),
                        message: "model unavailable".to_owned(),
                    }),
                },
            ],
            modes: vec![
                ModeStatsView {
                    id: "free".to_owned(),
                    requests: 182,
                    spend_usd: 0.0,
                    compressed_share: 0.61,
                    saved_tokens: 14_200,
                    avg_latency_ms: 900.0,
                },
                ModeStatsView {
                    id: "low".to_owned(),
                    requests: 39,
                    spend_usd: 0.000412,
                    compressed_share: 0.58,
                    saved_tokens: 3_800,
                    avg_latency_ms: 2_200.0,
                },
            ],
        }
    }

    fn decision(at: &str, provider: &str, model: &str) -> DecisionView {
        DecisionView {
            id: 1,
            at: at.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            mode: Some("low".to_owned()),
            mode_from: None,
            score: 0.895,
            why: vec!["cost".to_owned(), "scarcity".to_owned()],
            degraded: Vec::new(),
            hedge: None,
            compression: Some("compression=terse".to_owned()),
        }
    }

    fn app_with_data() -> App {
        let mut app = App::new("http://127.0.0.1:8787", Duration::from_millis(500), 50);
        app.ingest_sample(
            stats("127.0.0.1:8787"),
            vec![decision("2026-01-01T14:32:07Z", "copilot", "gpt-4.1")],
            1_767_225_600_000,
        );
        app
    }

    fn render_text(app: &App, width: u16, height: u16) -> String {
        render_to_string(app, width, height).expect("render dashboard")
    }

    #[test]
    fn fresh_dashboard_paints_not_serving_immediately() {
        let app = App::new("http://127.0.0.1:8787", Duration::from_millis(500), 50);
        let text = render_text(&app, 100, 24);
        assert!(text.contains("not serving"), "{text}");
        assert!(text.contains("waiting for the first sample"), "{text}");
        assert!(text.contains("never"), "{text}");
    }

    #[test]
    fn once_size_honours_the_width_override() {
        let width = once_width(Some(72));
        assert_eq!(width, 72);
        let width = once_width(Some(1));
        assert_eq!(width, 1, "an explicit width is honoured, even a tiny one");
    }

    #[test]
    fn zero_size_pty_gets_a_fixed_viewport_instead_of_an_empty_one() {
        assert_eq!(
            interactive_viewport(None),
            Viewport::Fixed(Rect::new(0, 0, FALLBACK_WIDTH, FALLBACK_HEIGHT))
        );
        assert_eq!(
            interactive_viewport(Some((0, 0))),
            Viewport::Fixed(Rect::new(0, 0, FALLBACK_WIDTH, FALLBACK_HEIGHT))
        );
        assert_eq!(interactive_viewport(Some((100, 30))), Viewport::Fullscreen);
    }

    #[test]
    fn once_height_fits_the_content_instead_of_padding_to_the_terminal() {
        let app = app_with_data();
        // header + provider title/rows + rule + mode title/rows + rule +
        // feed rows + footer.
        let expected = 1 + 1 + 2 + 1 + 1 + 2 + 1 + 1 + 1;
        assert_eq!(once_height(&app), expected);
        let text = render_to_string(&app, 120, once_height(&app)).expect("render");
        assert!(text.contains("q quit"), "{text}");
        assert!(
            !text.ends_with("\n\n"),
            "no trailing dead rows in a snapshot"
        );
    }

    #[test]
    fn renders_bind_provider_mode_decision_and_keys() {
        let app = app_with_data();
        let text = render_text(&app, 120, 40);
        assert!(text.contains("127.0.0.1:8787"), "{text}");
        assert!(text.contains("copilot"), "{text}");
        assert!(text.contains("free"), "{text}");
        assert!(text.contains("copilot/gpt-4.1"), "{text}");
        assert!(text.contains("q quit"), "{text}");
        assert!(text.contains("PROVIDER") && text.contains("MODE"), "{text}");
    }

    #[test]
    fn narrow_terminals_drop_the_documented_columns() {
        let app = app_with_data();
        let text = render_text(&app, 80, 30);
        assert!(!text.contains("COMPRESSED"), "{text}");
        assert!(!text.contains("AVG LATENCY"), "{text}");
        assert!(text.contains("MODE"), "{text}");
        assert!(text.contains("SAVED TOKENS"), "{text}");
        // The provider and decision rows survive the narrow width.
        assert!(text.contains("copilot"), "{text}");
        assert!(text.contains("copilot/gpt-4.1"), "{text}");
    }

    #[test]
    fn gateway_down_renders_not_serving_instead_of_panicking() {
        let mut app = App::new("http://127.0.0.1:8787", Duration::from_millis(500), 50);
        app.ingest_failure("127.0.0.1:8787: connection refused");
        let text = render_text(&app, 100, 24);
        assert!(text.contains("not serving"), "{text}");
        assert!(text.contains("connection refused"), "{text}");
        assert!(
            text.contains("http://127.0.0.1:8787/_system/stats"),
            "{text}"
        );
        assert!(text.contains("never"), "{text}");
        // Degenerate sizes must not panic either.
        let _ = render_text(&app, 20, 6);
    }

    #[test]
    fn pause_freezes_the_feed_while_stats_keep_arriving() {
        let mut app = app_with_data();
        app.toggle_pause();
        assert!(app.paused);
        let frozen = app.feed()[0].model.clone();

        let mut newer = stats("127.0.0.1:8787");
        newer.totals.requests = 999;
        app.ingest_sample(
            newer,
            vec![
                decision("2026-01-01T14:32:09Z", "openrouter", "qwen:free"),
                decision("2026-01-01T14:32:08Z", "copilot", "gpt-4o"),
            ],
            1_767_225_602_000,
        );

        assert_eq!(app.feed().len(), 1, "the feed is frozen");
        assert_eq!(app.feed()[0].model, frozen);
        assert_eq!(
            app.stats().expect("stats").totals.requests,
            999,
            "aggregates keep ingesting while paused"
        );
        assert_eq!(app.stats().expect("stats").rpm, 41.0);
    }

    #[test]
    fn filters_narrow_the_feed_but_not_the_aggregates() {
        let mut app = app_with_data();
        app.ingest_sample(
            stats("127.0.0.1:8787"),
            vec![
                decision("2026-01-01T14:32:09Z", "openrouter", "qwen:free"),
                decision("2026-01-01T14:32:08Z", "copilot", "gpt-4o"),
            ],
            1_767_225_602_000,
        );
        app.cycle_provider_filter();
        assert_eq!(app.provider_filter.as_deref(), Some("copilot"));
        assert_eq!(app.visible_feed().len(), 1);
        assert_eq!(app.stats().expect("stats").totals.requests, 221);

        let text = render_text(&app, 120, 40);
        assert!(text.contains("provider=copilot"), "{text}");
    }

    #[test]
    fn help_overlay_covers_the_screen_and_closes() {
        let mut app = app_with_data();
        app.toggle_help();
        let text = render_text(&app, 100, 30);
        assert!(text.contains("help"), "{text}");
        assert!(text.contains("toggle this help"), "{text}");
        app.toggle_help();
        assert!(!app.help);
    }

    #[test]
    fn pause_and_filter_keys_are_bound() {
        let mut app = app_with_data();
        let press = |code: KeyCode| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(!app.handle_key(press(KeyCode::Char(' '))));
        assert!(app.paused);
        assert!(!app.handle_key(press(KeyCode::Char('f'))));
        assert_eq!(app.provider_filter.as_deref(), Some("copilot"));
        assert!(!app.handle_key(press(KeyCode::Char('?'))));
        assert!(app.help);
        assert!(!app.handle_key(press(KeyCode::Esc)));
        assert!(!app.help);
        assert!(app.handle_key(press(KeyCode::Char('q'))));
    }
}
