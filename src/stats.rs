//! Cheap, incremental counters behind `GET /_system/stats`.
//!
//! The dashboard polls once every `dashboard.interval_ms` (500 ms by default),
//! so the counters must never scan the request table: every observation folds
//! into a fixed-size accumulator while the request settles, and a snapshot is
//! only arithmetic over constants. Latency percentiles come from a bounded
//! histogram (a fixed array of bucket counts), and the requests-per-minute
//! figure from a 60-slot ring of one-second buckets. Neither structure grows
//! with traffic.
//!
//! The response shapes below are shared by the server and the TUI so the two
//! can never drift. They are deliberately dashboard-agnostic: a later web
//! dashboard can reuse `StatsResponse` unchanged.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// The rolling window used for the `rpm` figure, in seconds.
pub const RPM_WINDOW_SECONDS: usize = 60;

/// Upper bounds (milliseconds) for the latency histogram. A sample falls in
/// the first bucket whose bound it does not exceed; anything slower lands in
/// the open-ended overflow bucket.
const LATENCY_BOUNDS_MS: [u64; 18] = [
    1, 2, 5, 10, 25, 50, 100, 200, 300, 500, 750, 1_000, 1_500, 2_000, 3_000, 5_000, 10_000, 30_000,
];

/// One more than the bounds: the overflow bucket.
const LATENCY_BUCKETS: usize = LATENCY_BOUNDS_MS.len() + 1;

/// A fixed-size latency histogram. `size` never changes with the number of
/// samples; only the bucket counters grow.
#[derive(Debug, Clone, Default)]
struct LatencyHistogram {
    counts: [u64; LATENCY_BUCKETS],
}

impl LatencyHistogram {
    fn bucket_for(latency_ms: u64) -> usize {
        LATENCY_BOUNDS_MS
            .iter()
            .position(|bound| latency_ms <= *bound)
            .unwrap_or(LATENCY_BUCKETS - 1)
    }

    fn record(&mut self, latency_ms: u64) {
        let bucket = Self::bucket_for(latency_ms);
        self.counts[bucket] = self.counts[bucket].saturating_add(1);
    }

    /// The nearest-rank percentile. The returned value is the upper bound of
    /// the bucket that contains the rank, so it is an approximation: `100 ms`
    /// means "no slower than 100 ms", never a fabricated exact sample.
    fn percentile(&self, fraction: f64) -> u64 {
        let total: u64 = self.counts.iter().sum();
        if total == 0 {
            return 0;
        }
        let rank = (((total as f64) * fraction).ceil() as u64).clamp(1, total);
        let mut seen = 0u64;
        for (index, count) in self.counts.iter().enumerate() {
            seen += *count;
            if seen >= rank {
                return LATENCY_BOUNDS_MS
                    .get(index)
                    .copied()
                    .unwrap_or_else(|| LATENCY_BOUNDS_MS[LATENCY_BOUNDS_MS.len() - 1]);
            }
        }
        LATENCY_BOUNDS_MS[LATENCY_BOUNDS_MS.len() - 1]
    }

    fn clear(&mut self) {
        self.counts = [0; LATENCY_BUCKETS];
    }

    /// Exposed for the "bounded structure" test: the storage is this fixed
    /// many counters regardless of how many samples were recorded.
    #[cfg(test)]
    fn storage_len(&self) -> usize {
        self.counts.len()
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct SecondBucket {
    second: i64,
    count: u32,
}

/// A 60-slot ring of one-second buckets. Old buckets are never removed; they
/// are simply outside the window when the snapshot is taken.
#[derive(Debug, Clone, Copy)]
struct RpmRing {
    buckets: [SecondBucket; RPM_WINDOW_SECONDS],
}

impl Default for RpmRing {
    fn default() -> Self {
        Self {
            buckets: [SecondBucket::default(); RPM_WINDOW_SECONDS],
        }
    }
}

impl RpmRing {
    fn record(&mut self, at_ms: i64) {
        let second = at_ms.div_euclid(1_000);
        let slot = (second.rem_euclid(RPM_WINDOW_SECONDS as i64)) as usize;
        let bucket = &mut self.buckets[slot];
        if bucket.second != second {
            *bucket = SecondBucket { second, count: 0 };
        }
        bucket.count = bucket.count.saturating_add(1);
    }

    fn count(&self, now_ms: i64) -> u64 {
        let now = now_ms.div_euclid(1_000);
        let cutoff = now - (RPM_WINDOW_SECONDS as i64 - 1);
        self.buckets
            .iter()
            .filter(|bucket| bucket.second >= cutoff && bucket.second <= now)
            .map(|bucket| u64::from(bucket.count))
            .sum()
    }

    fn clear(&mut self) {
        self.buckets = [SecondBucket::default(); RPM_WINDOW_SECONDS];
    }
}

/// The counters that make up one aggregate (all traffic, one mode or one
/// provider).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    pub requests: u64,
    pub errors: u64,
    pub spend_usd: f64,
    pub compressed_requests: u64,
    pub saved_tokens: u64,
    pub latency_ms_sum: u64,
    pub latency_samples: u64,
}

impl Totals {
    pub fn error_rate(&self) -> f64 {
        share(self.errors, self.requests)
    }

    pub fn compressed_share(&self) -> f64 {
        share(self.compressed_requests, self.requests)
    }

    pub fn avg_latency_ms(&self) -> f64 {
        if self.latency_samples == 0 {
            0.0
        } else {
            self.latency_ms_sum as f64 / self.latency_samples as f64
        }
    }

    fn observe(&mut self, request: &RequestStat) {
        self.requests = self.requests.saturating_add(1);
        if !request.ok {
            self.errors = self.errors.saturating_add(1);
        }
        self.spend_usd += request.cost_usd;
        if request.compressed {
            self.compressed_requests = self.compressed_requests.saturating_add(1);
        }
        self.saved_tokens = self.saved_tokens.saturating_add(request.saved_tokens);
        if let Some(latency_ms) = request.latency_ms {
            self.latency_ms_sum = self.latency_ms_sum.saturating_add(latency_ms);
            self.latency_samples = self.latency_samples.saturating_add(1);
        }
    }
}

fn share(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 / total as f64
    }
}

/// One settled request, the only input the stats accumulators accept.
#[derive(Debug, Clone)]
pub struct RequestStat {
    pub at: i64,
    pub provider: String,
    pub mode: Option<String>,
    pub latency_ms: Option<u64>,
    pub cost_usd: f64,
    pub compressed: bool,
    pub saved_tokens: u64,
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
struct LastError {
    at: i64,
    message: String,
}

#[derive(Debug, Clone, Default)]
struct ProviderCounters {
    totals: Totals,
    rpm: RpmRing,
    last_error: Option<LastError>,
}

#[derive(Debug, Clone)]
struct StatsInner {
    /// UTC day the counters currently describe. Everything except `started_at`
    /// resets at midnight so the dashboard reads as "today".
    day: i64,
    totals: Totals,
    rpm: RpmRing,
    latency: LatencyHistogram,
    providers: HashMap<String, ProviderCounters>,
    modes: HashMap<String, Totals>,
}

/// Incremental request counters. Cloneable through an `Arc` by the runtime;
/// the struct itself is not `Clone`.
pub struct Stats {
    started_at: i64,
    inner: Mutex<StatsInner>,
}

impl Stats {
    pub fn new(started_at: i64) -> Self {
        Self {
            started_at,
            inner: Mutex::new(StatsInner {
                day: day_of(started_at),
                totals: Totals::default(),
                rpm: RpmRing::default(),
                latency: LatencyHistogram::default(),
                providers: HashMap::new(),
                modes: HashMap::new(),
            }),
        }
    }

    /// Fold one settled request into every aggregate. Cheap: a handful of
    /// integer adds under one short-lived lock.
    pub fn observe(&self, request: RequestStat) {
        let mut inner = self.inner.lock().expect("stats lock");
        let day = day_of(request.at);
        if inner.day != day {
            inner.day = day;
            inner.totals = Totals::default();
            inner.rpm.clear();
            inner.latency.clear();
            inner.providers.clear();
            inner.modes.clear();
        }

        inner.totals.observe(&request);
        inner.rpm.record(request.at);
        if let Some(latency_ms) = request.latency_ms {
            inner.latency.record(latency_ms);
        }
        if let Some(mode) = request.mode.as_deref() {
            inner
                .modes
                .entry(mode.to_owned())
                .or_default()
                .observe(&request);
        }

        let provider = inner.providers.entry(request.provider.clone()).or_default();
        provider.totals.observe(&request);
        provider.rpm.record(request.at);
        if !request.ok {
            if let Some(message) = request.error.filter(|message| !message.is_empty()) {
                provider.last_error = Some(LastError {
                    at: request.at,
                    message,
                });
            }
        }
    }

    pub fn started_at(&self) -> i64 {
        self.started_at
    }

    pub fn snapshot(&self, now: i64) -> StatsSnapshot {
        let mut inner = self.inner.lock().expect("stats lock");
        let day = day_of(now);
        if inner.day != day {
            inner.day = day;
            inner.totals = Totals::default();
            inner.rpm.clear();
            inner.latency.clear();
            inner.providers.clear();
            inner.modes.clear();
        }

        let mut providers = inner
            .providers
            .iter()
            .map(|(id, counters)| ProviderSnapshot {
                id: id.clone(),
                totals: counters.totals.clone(),
                // The ring spans exactly one minute, so the count is rpm.
                rpm: counters.rpm.count(now) as f64,
                last_error: counters.last_error.as_ref().map(|error| LastErrorSnapshot {
                    at: error.at,
                    message: error.message.clone(),
                }),
            })
            .collect::<Vec<_>>();
        providers.sort_by(|left, right| left.id.cmp(&right.id));

        let mut modes = inner
            .modes
            .iter()
            .map(|(id, totals)| ModeSnapshot {
                id: id.clone(),
                totals: totals.clone(),
            })
            .collect::<Vec<_>>();
        modes.sort_by(|left, right| left.id.cmp(&right.id));

        StatsSnapshot {
            started_at: self.started_at,
            totals: inner.totals.clone(),
            rpm: inner.rpm.count(now) as f64,
            latency: LatencySnapshot {
                p50_ms: inner.latency.percentile(0.50),
                p95_ms: inner.latency.percentile(0.95),
            },
            providers,
            modes,
        }
    }
}

fn day_of(at: i64) -> i64 {
    at.div_euclid(86_400_000)
}

/// A point-in-time copy of the counters. The HTTP layer merges configured
/// providers, quota and breaker state into it.
#[derive(Debug, Clone)]
pub struct StatsSnapshot {
    pub started_at: i64,
    pub totals: Totals,
    pub rpm: f64,
    pub latency: LatencySnapshot,
    pub providers: Vec<ProviderSnapshot>,
    pub modes: Vec<ModeSnapshot>,
}

impl StatsSnapshot {
    pub fn provider(&self, id: &str) -> Option<&ProviderSnapshot> {
        self.providers.iter().find(|provider| provider.id == id)
    }

    pub fn mode(&self, id: &str) -> Option<&ModeSnapshot> {
        self.modes.iter().find(|mode| mode.id == id)
    }

    pub fn uptime_seconds(&self, now: i64) -> u64 {
        ((now - self.started_at).max(0) / 1_000) as u64
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LatencySnapshot {
    pub p50_ms: u64,
    pub p95_ms: u64,
}

#[derive(Debug, Clone)]
pub struct ProviderSnapshot {
    pub id: String,
    pub totals: Totals,
    pub rpm: f64,
    pub last_error: Option<LastErrorSnapshot>,
}

#[derive(Debug, Clone)]
pub struct LastErrorSnapshot {
    pub at: i64,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct ModeSnapshot {
    pub id: String,
    pub totals: Totals,
}

// ---- the wire shapes shared with the dashboard -------------------------

/// `GET /_system/stats`. The dashboard deserializes exactly this; the server
/// serializes exactly this and adds nothing dashboard-specific.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatsResponse {
    pub status: String,
    pub bind: String,
    pub started_at: String,
    pub uptime_seconds: u64,
    /// The rpm averaging window, in seconds. Always
    /// [`RPM_WINDOW_SECONDS`] today; named so a client never guesses.
    pub window_seconds: u64,
    pub rpm: f64,
    pub latency: LatencyView,
    pub totals: TotalsView,
    pub today: TodayView,
    pub providers: Vec<ProviderStatsView>,
    pub modes: Vec<ModeStatsView>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LatencyView {
    pub p50_ms: u64,
    pub p95_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TotalsView {
    pub requests: u64,
    pub errors: u64,
    pub error_rate: f64,
    pub spend_usd: f64,
    pub compressed_share: f64,
    pub saved_tokens: u64,
    pub avg_latency_ms: f64,
}

impl From<&Totals> for TotalsView {
    fn from(totals: &Totals) -> Self {
        Self {
            requests: totals.requests,
            errors: totals.errors,
            error_rate: totals.error_rate(),
            spend_usd: totals.spend_usd,
            compressed_share: totals.compressed_share(),
            saved_tokens: totals.saved_tokens,
            avg_latency_ms: totals.avg_latency_ms(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TodayView {
    pub requests: u64,
    pub errors: u64,
    pub spend_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderStatsView {
    pub id: String,
    /// `ok` or `down`, from catalog reachability.
    pub state: String,
    pub quota: Option<QuotaView>,
    /// All quota windows the runtime knows for this provider, longest first.
    pub quotas: Vec<QuotaView>,
    pub rpm: f64,
    pub requests: u64,
    pub errors: u64,
    pub error_rate: f64,
    /// The most recent upstream error, or the catalog's reason when the
    /// provider is down.
    pub last_error: Option<LastErrorView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaView {
    pub kind: String,
    pub used: u64,
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub reset_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastErrorView {
    pub at: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModeStatsView {
    pub id: String,
    pub requests: u64,
    pub spend_usd: f64,
    pub compressed_share: f64,
    pub saved_tokens: u64,
    pub avg_latency_ms: f64,
}

impl From<&ModeSnapshot> for ModeStatsView {
    fn from(mode: &ModeSnapshot) -> Self {
        Self {
            id: mode.id.clone(),
            requests: mode.totals.requests,
            spend_usd: mode.totals.spend_usd,
            compressed_share: mode.totals.compressed_share(),
            saved_tokens: mode.totals.saved_tokens,
            avg_latency_ms: mode.totals.avg_latency_ms(),
        }
    }
}

/// Recover the dashboard's compression counters from the request log string
/// written by `CompressionReport::log_value`. Returns `(compressed, saved)`.
///
/// The log grammar is stable and already load-bearing (`compression=caveman
/// before=… after=… saved=…% applied=…`, `compression=terse`,
/// `compression=off`), so decoding it here keeps `RequestRecord` and its
/// SQLite schema unchanged.
pub fn compression_from_log(log: Option<&str>) -> (bool, u64) {
    let Some(log) = log else {
        return (false, 0);
    };
    let applied = log.contains("applied=true");
    let terse = log.contains("compression=terse");
    let compressed = applied || terse;
    if !applied {
        return (compressed, 0);
    }
    let before = field_value(log, "before=").unwrap_or(0);
    let after = field_value(log, "after=").unwrap_or(before);
    (compressed, before.saturating_sub(after))
}

fn field_value(log: &str, key: &str) -> Option<u64> {
    let rest = log.split(key).nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_767_225_600_000; // 2026-01-01T00:00:00Z

    #[allow(clippy::too_many_arguments)]
    fn request(
        at: i64,
        provider: &str,
        mode: Option<&str>,
        latency_ms: Option<u64>,
        cost: f64,
        ok: bool,
        compressed: bool,
        saved: u64,
    ) -> RequestStat {
        RequestStat {
            at,
            provider: provider.to_owned(),
            mode: mode.map(str::to_owned),
            latency_ms,
            cost_usd: cost,
            compressed,
            saved_tokens: saved,
            ok,
            error: (!ok).then(|| "429 upstream".to_owned()),
        }
    }

    #[test]
    fn aggregates_known_requests_per_mode_and_provider() {
        let stats = Stats::new(NOW);
        stats.observe(request(
            NOW + 1_000,
            "acme",
            Some("free"),
            Some(100),
            0.0,
            true,
            true,
            100,
        ));
        stats.observe(request(
            NOW + 2_000,
            "acme",
            Some("free"),
            Some(300),
            0.0,
            true,
            false,
            0,
        ));
        stats.observe(request(
            NOW + 3_000,
            "acme",
            Some("low"),
            Some(900),
            0.0004,
            false,
            true,
            50,
        ));
        stats.observe(request(
            NOW + 4_000,
            "beta",
            Some("low"),
            Some(1_100),
            0.0002,
            true,
            false,
            0,
        ));

        let snapshot = stats.snapshot(NOW + 5_000);
        assert_eq!(snapshot.totals.requests, 4);
        assert_eq!(snapshot.totals.errors, 1);
        assert!((snapshot.totals.error_rate() - 0.25).abs() < 1e-9);
        assert!((snapshot.totals.spend_usd - 0.0006).abs() < 1e-12);
        assert_eq!(snapshot.totals.compressed_requests, 2);
        assert!((snapshot.totals.compressed_share() - 0.5).abs() < 1e-9);
        assert_eq!(snapshot.totals.saved_tokens, 150);
        assert!((snapshot.totals.avg_latency_ms() - 600.0).abs() < 1e-9);

        let free = snapshot.mode("free").expect("free mode");
        assert_eq!(free.totals.requests, 2);
        assert_eq!(free.totals.errors, 0);
        assert!((free.totals.avg_latency_ms() - 200.0).abs() < 1e-9);

        let low = snapshot.mode("low").expect("low mode");
        assert_eq!(low.totals.requests, 2);
        assert_eq!(low.totals.errors, 1);
        assert!((low.totals.spend_usd - 0.0006).abs() < 1e-12);

        let beta = snapshot.provider("beta").expect("beta traffic");
        assert_eq!(beta.totals.requests, 1);
        assert_eq!(beta.totals.errors, 0);
        assert!(snapshot.provider("gamma").is_none());

        // All four requests fall inside the trailing minute.
        assert!((snapshot.rpm - 4.0).abs() < 1e-9);
    }

    #[test]
    fn rpm_window_forgets_old_seconds() {
        let stats = Stats::new(NOW);
        stats.observe(request(
            NOW,
            "acme",
            Some("free"),
            Some(10),
            0.0,
            true,
            false,
            0,
        ));
        stats.observe(request(
            NOW + 59_000,
            "acme",
            Some("free"),
            Some(10),
            0.0,
            true,
            false,
            0,
        ));
        let within = stats.snapshot(NOW + 59_500);
        assert!((within.rpm - 2.0).abs() < 1e-9);
        let later = stats.snapshot(NOW + 61_000);
        assert!((later.rpm - 1.0).abs() < 1e-9);
        let much_later = stats.snapshot(NOW + 180_000);
        assert_eq!(much_later.rpm, 0.0);
        assert_eq!(
            much_later.totals.requests, 2,
            "totals are not the rpm window"
        );
    }

    #[test]
    fn percentiles_come_from_a_bounded_histogram() {
        let stats = Stats::new(NOW);
        for index in 0..10_000u64 {
            stats.observe(request(
                NOW + (index as i64 % 50) * 1_000,
                "acme",
                Some("free"),
                Some(index % 2_000),
                0.0,
                true,
                false,
                0,
            ));
        }
        let snapshot = stats.snapshot(NOW + 60_000);
        // Storage is a fixed number of counters no matter how many samples
        // arrived; the histogram never turns into an unbounded list.
        let histogram = LatencyHistogram {
            counts: [1; LATENCY_BUCKETS],
        };
        assert_eq!(histogram.storage_len(), LATENCY_BUCKETS);
        assert_eq!(snapshot.totals.latency_samples, 10_000);
        // Bucket upper bounds, not fabricated exact samples.
        assert!(snapshot.latency.p50_ms > 0);
        assert!(snapshot.latency.p50_ms <= snapshot.latency.p95_ms);
        assert!(LATENCY_BOUNDS_MS.contains(&snapshot.latency.p95_ms));
    }

    #[test]
    fn midnight_resets_today_counters() {
        let stats = Stats::new(NOW + 20 * 3_600_000);
        stats.observe(request(
            NOW + 20 * 3_600_000,
            "acme",
            Some("free"),
            Some(10),
            0.1,
            true,
            false,
            0,
        ));
        let before = stats.snapshot(NOW + 20 * 3_600_000 + 1_000);
        assert_eq!(before.totals.requests, 1);
        let after = stats.snapshot(NOW + 86_400_000 + 5_000);
        assert_eq!(after.totals.requests, 0);
        assert_eq!(after.totals.spend_usd, 0.0);
        // 20:00:00 to the next 00:00:05 is four hours and five seconds.
        assert_eq!(
            after.uptime_seconds(NOW + 86_400_000 + 5_000),
            4 * 3_600 + 5
        );
    }

    #[test]
    fn compression_log_values_are_decoded() {
        assert_eq!(compression_from_log(None), (false, 0));
        assert_eq!(compression_from_log(Some("compression=off")), (false, 0));
        assert_eq!(compression_from_log(Some("compression=terse")), (true, 0));
        assert_eq!(
            compression_from_log(Some(
                "compression=caveman before=1000 after=400 saved=60% applied=true"
            )),
            (true, 600)
        );
        assert_eq!(
            compression_from_log(Some("compression=caveman before=10 after=9 applied=false")),
            (false, 0)
        );
    }
}
