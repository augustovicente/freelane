// M13 — persisted quota windows are reconciled with the config on load.
//
// Every test uses its own provider id and its own SQLite file so the shared
// log capture can be filtered by provider even while tests run in parallel.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use lanemux::clock::{Clock, ManualClock};
use lanemux::config::Config;
use lanemux::state::{QuotaKind, RuntimeState};
use lanemux::store::Database;

const NOW: i64 = 1_767_225_600_000; // 2026-01-01T00:00:00Z
const DAY_MS: i64 = 86_400_000;

fn unique_store_path(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("test-tmp");
    std::fs::create_dir_all(&directory).expect("create test tmp dir");
    let index = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = directory.join(format!("m13-{tag}-{}-{index}.db", std::process::id()));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

fn config(provider: &str, limits: &str) -> Config {
    Config::parse(&format!(
        r#"
[router]
default_mode = "low"

[modes.low]
monthly_budget = 10.0

[providers.{provider}]
base_url = "http://127.0.0.1:9/v1"
auth = {{ type = "none" }}
free = {{ kind = "all" }}
limits = {{ {limits} }}
"#
    ))
    .expect("config")
}

fn open(path: &Path, config: &Config, clock: &Arc<ManualClock>) -> RuntimeState {
    RuntimeState::open(path, config, clock.clone()).expect("runtime state")
}

fn find_window(
    rows: &[(String, QuotaKind, lanemux::state::QuotaWindow)],
    kind: QuotaKind,
) -> Option<&lanemux::state::QuotaWindow> {
    rows.iter()
        .find(|(_, row_kind, _)| *row_kind == kind)
        .map(|(_, _, window)| window)
}

// ---- log capture --------------------------------------------------------

static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();

#[derive(Clone)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("logs lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn init_logs() -> Arc<Mutex<Vec<u8>>> {
    let logs = LOGS
        .get_or_init(|| Arc::new(Mutex::new(Vec::new())))
        .clone();
    let _ = tracing_subscriber::fmt()
        .with_writer(Capture(logs.clone()))
        .with_ansi(false)
        .try_init();
    logs
}

fn log_text(logs: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&logs.lock().expect("logs lock")).into_owned()
}

/// One WARN per dropped row, so this is a count of the provider name in the
/// formatted log; every test uses a provider id no other test names.
fn warnings_for(logs: &Arc<Mutex<Vec<u8>>>, provider: &str) -> usize {
    log_text(logs).matches(provider).count()
}

// ---- tests --------------------------------------------------------------

#[test]
fn a_window_removed_from_config_is_deleted_with_one_warning() {
    let logs = init_logs();
    let path = unique_store_path("drop-rpd");
    let clock = Arc::new(ManualClock::new(NOW));
    let provider = "drop-rpd";

    {
        let state = open(&path, &config(provider, "rpd = 3"), &clock);
        for _ in 0..3 {
            state.take_quota(provider);
        }
        let rows = state.quota_snapshot();
        assert_eq!(
            find_window(&rows, QuotaKind::Rpd).and_then(|window| window.limit),
            Some(3)
        );
        assert!(
            state
                .admission_exclusion(provider, "m", None, 0.0)
                .is_some(),
            "the old window must gate the endpoint"
        );
        state.flush();
    }

    {
        let state = open(&path, &config(provider, ""), &clock);
        assert!(
            state
                .quota_snapshot()
                .iter()
                .all(|(_, kind, _)| *kind != QuotaKind::Rpd),
            "rpd must not be live after the config dropped it"
        );
        assert!(
            state
                .admission_exclusion(provider, "m", None, 0.0)
                .is_none(),
            "the endpoint must be eligible again"
        );
        state.flush();
    }

    let rows = Database::open_readonly(&path)
        .expect("read-only database")
        .load_quota()
        .expect("quota rows");
    assert!(
        rows.iter().all(|row| row.kind != "rpd"),
        "the persisted rpd row must be gone: {rows:?}"
    );
    assert_eq!(warnings_for(&logs, provider), 1, "{}", log_text(&logs));
}

#[test]
fn raising_a_limit_keeps_used_and_reopens_the_window() {
    let path = unique_store_path("raise-rpd");
    let clock = Arc::new(ManualClock::new(NOW));
    let provider = "raise-rpd";

    {
        let state = open(&path, &config(provider, "rpd = 3"), &clock);
        for _ in 0..3 {
            state.take_quota(provider);
        }
        assert!(
            state
                .admission_exclusion(provider, "m", None, 0.0)
                .is_some()
        );
        state.flush();
    }

    let state = open(&path, &config(provider, "rpd = 10"), &clock);
    let rows = state.quota_snapshot();
    let rpd = find_window(&rows, QuotaKind::Rpd).expect("rpd window");
    assert_eq!(rpd.limit, Some(10), "the new ceiling must be adopted");
    assert_eq!(rpd.used, 3, "used must survive a limit change");
    assert!(
        state
            .admission_exclusion(provider, "m", None, 0.0)
            .is_none(),
        "3/10 used must be eligible again"
    );
    state.flush();
}

#[test]
fn an_unchanged_window_is_left_alone_without_a_warning() {
    let logs = init_logs();
    let path = unique_store_path("kept-rpd");
    let clock = Arc::new(ManualClock::new(NOW));
    let provider = "kept-rpd";

    let before = {
        let state = open(&path, &config(provider, "rpd = 3"), &clock);
        for _ in 0..2 {
            state.take_quota(provider);
        }
        let rows = state.quota_snapshot();
        let window = find_window(&rows, QuotaKind::Rpd).expect("rpd").clone();
        state.flush();
        window
    };

    let state = open(&path, &config(provider, "rpd = 3"), &clock);
    let rows = state.quota_snapshot();
    let after = find_window(&rows, QuotaKind::Rpd).expect("rpd");
    assert_eq!(after.limit, before.limit);
    assert_eq!(after.used, before.used);
    assert_eq!(after.window_start, before.window_start);
    assert_eq!(warnings_for(&logs, provider), 0, "{}", log_text(&logs));
    state.flush();
}

#[test]
fn removing_monthly_drops_its_window_and_its_allowance() {
    let path = unique_store_path("drop-monthly");
    let clock = Arc::new(ManualClock::new(NOW));
    let provider = "drop-monthly";

    {
        let state = open(&path, &config(provider, "monthly = 2"), &clock);
        for _ in 0..2 {
            state.take_quota(provider);
        }
        assert!(
            state
                .admission_exclusion(provider, "m", None, 0.0)
                .is_some(),
            "the old monthly allowance must gate the endpoint"
        );
        state.flush();
    }

    let state = open(&path, &config(provider, ""), &clock);
    assert!(
        state
            .quota_snapshot()
            .iter()
            .all(|(_, kind, _)| *kind != QuotaKind::Monthly),
        "monthly must not be live after the config dropped it"
    );
    assert!(
        state
            .admission_exclusion(provider, "m", None, 0.0)
            .is_none(),
        "the old monthly allowance must not gate the endpoint"
    );
    state.flush();
}

#[test]
fn a_rolled_over_window_still_resets_used() {
    let path = unique_store_path("rolled");
    let clock = Arc::new(ManualClock::new(NOW));
    let provider = "rolled-rpd";

    {
        let state = open(&path, &config(provider, "rpd = 5"), &clock);
        for _ in 0..3 {
            state.take_quota(provider);
        }
        state.flush();
    }

    clock.advance_ms(DAY_MS + 60_000);
    let state = open(&path, &config(provider, "rpd = 5"), &clock);
    let rows = state.quota_snapshot();
    let rpd = find_window(&rows, QuotaKind::Rpd).expect("rpd window");
    assert_eq!(rpd.limit, Some(5), "the configured ceiling still applies");
    assert_eq!(rpd.used, 0, "a genuine rollover must reset used");
    assert_eq!(
        rpd.window_start,
        clock.now_ms().div_euclid(DAY_MS) * DAY_MS,
        "the window start must move to today"
    );
    state.flush();
}

/// The transcript pasted into the PR body. Run with:
///
/// `cargo test --test m13 reproduction_transcript -- --nocapture`
#[test]
fn reproduction_transcript() {
    let logs = init_logs();
    let path = unique_store_path("repro");
    let clock = Arc::new(ManualClock::new(NOW));
    let provider = "copilot";

    println!("== before reload: config limits = {{ rpd = 3 }} ==");
    {
        let state = open(&path, &config(provider, "rpd = 3"), &clock);
        for _ in 0..3 {
            state.take_quota(provider);
        }
        for (owner, kind, window) in state.quota_snapshot() {
            println!(
                "{owner:<10} {:<8} limit {:?} used {}",
                kind.as_str(),
                window.limit,
                window.used
            );
        }
        println!(
            "endpoint: {}",
            state
                .admission_exclusion(provider, "m", None, 0.0)
                .unwrap_or_else(|| "eligible".to_owned())
        );
        state.flush();
    }

    println!("== reload: config limits = {{ }} (rpd removed) ==");
    let state = open(&path, &config(provider, ""), &clock);
    let rows = Database::open_readonly(&path)
        .expect("read-only database")
        .load_quota()
        .expect("quota rows");
    println!("quota_windows rows: {}", rows.len());
    for row in &rows {
        println!(
            "{:<10} {:<8} limit {:?} used {}",
            row.provider, row.kind, row.limit, row.used
        );
    }
    println!(
        "endpoint: {}",
        state
            .admission_exclusion(provider, "m", None, 0.0)
            .unwrap_or_else(|| "eligible".to_owned())
    );
    state.flush();

    for line in log_text(&logs)
        .lines()
        .filter(|line| line.contains(provider))
    {
        println!("WARN {line}");
    }

    assert!(rows.iter().all(|row| row.kind != "rpd"));
    assert!(
        state
            .admission_exclusion(provider, "m", None, 0.0)
            .is_none()
    );
}
