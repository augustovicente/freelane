//! M18: `init` must leave `lanemux` runnable from an interactive shell.
//!
//! The owner's failure was a shell divergence: `zsh -lc 'command -v lanemux'`
//! found the binary, `zsh -ic` did not, because `.zshrc` replaced `PATH`.
//! These tests use a fake `$SHELL` with separate login and interactive PATHs,
//! so the exact shape is exercised without touching the real machine.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::routing::{get, post};
use axum::{Json, Router as AxumRouter};
use serde_json::{Value, json};

use lanemux::clock::{Clock, ManualClock};
use lanemux::provider::build_client;
use lanemux::setup::{
    CliPathOutcome, CommandOutput, CommandRunner, InitOptions, ProcessRunner, SetupEnv, run_doctor,
    run_init,
};

const NOW: i64 = 1_767_225_600_000;
const DEAD: &str = "http://127.0.0.1:9/v1";

/// Everything except the fake shell is refused: init's detection must not run
/// the real `gh`, `security` or `launchctl` on the machine running the tests.
struct ShellOnlyRunner {
    shell: PathBuf,
}

impl CommandRunner for ShellOnlyRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        stdin: Option<&str>,
    ) -> Result<CommandOutput, String> {
        if Path::new(program) == self.shell {
            ProcessRunner.run(program, args, stdin)
        } else {
            Ok(CommandOutput {
                status: 1,
                stdout: String::new(),
                stderr: "not available in this test".to_owned(),
            })
        }
    }
}

fn unique_root(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("test-tmp")
        .join("m18");
    let index = COUNTER.fetch_add(1, Ordering::SeqCst);
    let root = root.join(format!("{tag}-{}-{index}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("test root");
    root
}

/// A shell whose login and interactive PATHs differ. `command -v lanemux`
/// searches the PATH for the flag it was called with, exactly as the two
/// real shells did.
fn fake_shell(root: &Path, login_path: &str, interactive_path: &str) -> PathBuf {
    let path = root.join("zsh");
    let script = format!(
        r#"#!/bin/sh
case "$1" in
  -lc) search='{login_path}' ;;
  -ic) search='{interactive_path}' ;;
  *) exit 2 ;;
esac
case "$2" in
  *"command -v"*)
    old_ifs=$IFS
    IFS=:
    for dir in $search; do
      if [ -x "$dir/lanemux" ]; then printf '\n%s\n' "$dir/lanemux"; exit 0; fi
    done
    IFS=$old_ifs
    printf '\n\n'
    exit 0
    ;;
  *)
    printf '\n%s\n' "$search"
    exit 0
    ;;
esac
"#
    );
    std::fs::write(&path, script).expect("fake shell");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&path)
            .expect("shell metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("shell mode");
    }
    path
}

fn write_install(root: &Path) -> (PathBuf, PathBuf) {
    let home = root.join("home");
    let bin_dir = home.join(".local/bin");
    std::fs::create_dir_all(&bin_dir).expect("install dir");
    let binary = bin_dir.join("lanemux");
    std::fs::write(&binary, "#!/bin/sh\n").expect("fake binary");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&binary)
            .expect("binary metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&binary, permissions).expect("binary mode");
    }
    // The owner's dotfiles: the one thing init must never touch.
    std::fs::write(
        home.join(".zshrc"),
        "# fake zshrc, byte-identical or the test fails\nexport PATH=/usr/local/bin:/usr/bin:/bin\n",
    )
    .expect("zshrc");
    std::fs::write(
        home.join(".zprofile"),
        "# fake zprofile\nexport PATH=\"$HOME/.local/bin:$PATH\"\n",
    )
    .expect("zprofile");
    (home, binary)
}

fn setup_env(home: &Path, shell: &Path, binary: &Path) -> SetupEnv {
    let local_urls = ["ollama", "lmstudio", "vllm", "llamacpp"]
        .into_iter()
        .map(|name| (name.to_owned(), DEAD.to_owned()))
        .collect();
    SetupEnv {
        home: home.to_path_buf(),
        env: HashMap::from([("SHELL".to_owned(), shell.display().to_string())]),
        runner: Arc::new(ShellOnlyRunner {
            shell: shell.to_path_buf(),
        }),
        client: build_client().expect("client"),
        clock: Arc::new(ManualClock::new(NOW)) as Arc<dyn Clock>,
        base_urls: HashMap::new(),
        local_urls,
        commands_enabled: true,
        interactive: false,
        lanemux_bin: binary.to_path_buf(),
        config_path: home.join(".config/lanemux/lanemux.toml"),
        state_dir: home.join(".local/state/lanemux"),
    }
}

fn init_options() -> InitOptions {
    InitOptions {
        yes: true,
        no_service: true,
        no_probe: true,
        ..InitOptions::default()
    }
}

// A minimal Ollama-compatible upstream, so init reaches the summary instead of
// stopping at "no provider passed verification".
fn fake_model() -> Value {
    json!({
        "id": "free-glm",
        "context_length": 131_072,
        "max_output_tokens": 4096,
        "pricing": {"prompt": "0", "completion": "0"},
        "supported_parameters": ["tools", "response_format"]
    })
}

async fn fake_models() -> Json<Value> {
    Json(json!({"data": [fake_model()]}))
}

async fn fake_tags() -> Json<Value> {
    Json(json!({"models": []}))
}

async fn fake_chat() -> Json<Value> {
    Json(json!({
        "id": "chatcmpl-m18",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ready"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 1}
    }))
}

async fn fake_upstream() -> (String, tokio::task::JoinHandle<()>) {
    let router = AxumRouter::new()
        .route("/v1/models", get(fake_models))
        .route("/api/tags", get(fake_tags))
        .route("/v1/chat/completions", post(fake_chat));
    common::spawn(router).await
}

fn readonly_dir(root: &Path) -> PathBuf {
    let dir = root.join("readonly-bin");
    std::fs::create_dir_all(&dir).expect("readonly dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("readonly mode");
    }
    dir
}

fn writable_dir(root: &Path) -> PathBuf {
    let dir = root.join("writable-bin");
    std::fs::create_dir_all(&dir).expect("writable dir");
    dir
}

/// 1 + 4. Login sees it, interactive does not: init links into the first
/// writable directory the interactive shell searches and reports it. The fake
/// dotfiles stay byte-identical.
#[tokio::test]
async fn init_links_the_binary_where_the_interactive_shell_can_see_it() {
    let root = unique_root("links");
    let (home, binary) = write_install(&root);
    let writable = writable_dir(&root);
    let readonly = readonly_dir(&root);
    let shell = fake_shell(
        &root,
        &format!(
            "{}:{}:{}",
            home.join(".local/bin").display(),
            writable.display(),
            readonly.display()
        ),
        &format!("{}:{}", readonly.display(), writable.display()),
    );
    let (upstream, _upstream) = fake_upstream().await;
    let mut env = setup_env(&home, &shell, &binary);
    env.local_urls
        .insert("ollama".to_owned(), format!("{upstream}/v1"));

    let zshrc_before = std::fs::read(home.join(".zshrc")).expect("zshrc before");
    let zprofile_before = std::fs::read(home.join(".zprofile")).expect("zprofile before");

    let outcome = run_init(&env, &init_options()).await.expect("init");

    assert!(outcome.healthy, "{:?}", outcome.notes);
    match outcome.cli.as_ref().expect("cli outcome") {
        CliPathOutcome::Linked { link, target } => {
            assert_eq!(link, &writable.join("lanemux"));
            assert_eq!(target, &binary);
        }
        other => panic!("expected a symlink, got {other:?}"),
    }
    let link = writable.join("lanemux");
    assert_eq!(
        std::fs::read_link(&link).expect("symlink"),
        binary,
        "the link must point at the installed binary"
    );
    assert!(!readonly.join("lanemux").exists());

    assert_eq!(
        std::fs::read(home.join(".zshrc")).expect("zshrc after"),
        zshrc_before
    );
    assert_eq!(
        std::fs::read(home.join(".zprofile")).expect("zprofile after"),
        zprofile_before
    );
}

/// 2. No writable directory on the interactive PATH: print the export line,
/// create nothing, and fail init instead of claiming success.
#[tokio::test]
async fn init_prints_the_export_line_and_fails_when_no_path_dir_is_writable() {
    let root = unique_root("unwritable");
    let (home, binary) = write_install(&root);
    let readonly = readonly_dir(&root);
    let shell = fake_shell(
        &root,
        &format!(
            "{}:{}",
            home.join(".local/bin").display(),
            readonly.display()
        ),
        &readonly.display().to_string(),
    );
    let (upstream, _upstream) = fake_upstream().await;
    let mut env = setup_env(&home, &shell, &binary);
    env.local_urls
        .insert("ollama".to_owned(), format!("{upstream}/v1"));

    let zshrc_before = std::fs::read(home.join(".zshrc")).expect("zshrc before");
    let outcome = run_init(&env, &init_options()).await.expect("init");

    assert!(!outcome.healthy, "{:?}", outcome.notes);
    let export = match outcome.cli.as_ref().expect("cli outcome") {
        CliPathOutcome::Unreachable { export_line } => export_line.clone(),
        other => panic!("expected Unreachable, got {other:?}"),
    };
    assert!(
        export.starts_with("export PATH=\"") && export.contains("$PATH"),
        "{export}"
    );
    assert!(
        outcome
            .notes
            .iter()
            .any(|note| note.contains(&export) && note.contains("not reachable")),
        "{:?}",
        outcome.notes
    );
    assert!(!readonly.join("lanemux").exists());
    assert_eq!(
        std::fs::read(home.join(".zshrc")).expect("zshrc after"),
        zshrc_before
    );
}

/// 5. A binary the interactive shell already resolves is left alone: no
/// second link, no write anywhere.
#[tokio::test]
async fn init_leaves_an_already_reachable_binary_alone() {
    let root = unique_root("idempotent");
    let (home, binary) = write_install(&root);
    let spare = writable_dir(&root);
    let shell = fake_shell(
        &root,
        &home.join(".local/bin").display().to_string(),
        &home.join(".local/bin").display().to_string(),
    );
    let (upstream, _upstream) = fake_upstream().await;
    let mut env = setup_env(&home, &shell, &binary);
    env.local_urls
        .insert("ollama".to_owned(), format!("{upstream}/v1"));

    let outcome = run_init(&env, &init_options()).await.expect("init");

    assert!(outcome.healthy, "{:?}", outcome.notes);
    assert_eq!(
        outcome.cli,
        Some(CliPathOutcome::Reachable {
            path: binary.clone()
        })
    );
    assert!(
        !spare.join("lanemux").exists(),
        "nothing should be linked when the CLI already resolves"
    );
}

/// 3. Doctor reports both states on its own line, plus the login/interactive
/// divergence that caused the original bug.
#[tokio::test]
async fn doctor_reports_found_not_found_and_the_divergence() {
    let root = unique_root("doctor");
    let (home, binary) = write_install(&root);
    let shell = fake_shell(
        &root,
        &home.join(".local/bin").display().to_string(),
        &home.join(".local/bin").display().to_string(),
    );
    let env = setup_env(&home, &shell, &binary);
    let report = run_doctor(&env).await.expect("doctor found");
    let expected = format!("cli on PATH: {}", binary.display());
    assert!(
        report.lines.iter().any(|line| line == &expected),
        "{:?}",
        report.lines
    );

    let missing_home = root.join("missing-home");
    std::fs::create_dir_all(&missing_home).expect("missing home");
    let missing_shell_dir = root.join("missing-shell");
    std::fs::create_dir_all(&missing_shell_dir).expect("missing shell dir");
    let missing_shell = fake_shell(
        &missing_shell_dir,
        &home.join(".local/bin").display().to_string(),
        "/nonexistent/empty",
    );
    let missing_env = setup_env(&missing_home, &missing_shell, &binary);
    let report = run_doctor(&missing_env).await.expect("doctor missing");
    let not_found = report
        .lines
        .iter()
        .find(|line| line.starts_with("cli not on PATH"))
        .unwrap_or_else(|| panic!("no cli line in {:?}", report.lines));
    assert!(not_found.contains("add export PATH="), "{not_found}");
    assert!(!report.healthy, "{:?}", report.lines);
    assert!(
        report
            .lines
            .iter()
            .any(|line| line.contains("interactive shell does not")),
        "doctor must name the login/interactive divergence: {:?}",
        report.lines
    );
}
