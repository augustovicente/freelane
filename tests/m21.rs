//! M21: presets that gained fields reach existing configs.
//!
//! An old generated block materialized the preset's fields instead of keeping
//! a `preset` reference. When the preset later gains a field, the block must
//! still inherit it: on load for the running process, and in the file when
//! `init` reconciles it.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::routing::{get, post};
use axum::{Json, Router as AxumRouter};
use serde_json::{Value, json};

use lanemux::catalog::{AdmissionStatus, Catalog, Endpoint, ProviderStatus};
use lanemux::clock::{Clock, ManualClock};
use lanemux::config::Config;
use lanemux::mode::Mode;
use lanemux::model::{Capabilities, Pricing, UpstreamModel};
use lanemux::pricing::{PriceSource, ResolvedPrice};
use lanemux::quality::QualityTable;
use lanemux::router::{Decision, Router};
use lanemux::setup::{
    CommandOutput, CommandRunner, InitOptions, SetupEnv, patch_preset_fields, run_init,
};
use lanemux::spec::FreeRule;

const NOW: i64 = 1_767_225_600_000;

/// The owner's block before M20: every preset field is materialized and there
/// is no `preset` reference to inherit from. The auth strategy is `none` in
/// the fixture only because parsing `gh:cli` requires `gh` to be logged in;
/// the shape that matters is a materialized block without `preset`.
const OLD_COPILOT_BLOCK: &str = r#"
[router]
default_mode = "free"

[providers.copilot]
base_url = "https://api.individual.githubcopilot.com"
auth = { type = "none" }
free = { kind = "all" }
limits = { monthly = 200 }
"#;

fn copilot_spec(config: &Config) -> &lanemux::spec::ProviderSpec {
    config
        .providers
        .iter()
        .find(|provider| provider.id == "copilot")
        .expect("copilot provider")
}

/// An old materialized block inherits a field the preset gained, and the
/// patch writes it without touching the values already there.
#[test]
fn an_old_block_inherits_a_preset_field_and_the_patch_writes_it() {
    let config = Config::parse(OLD_COPILOT_BLOCK).expect("old config parses");
    let copilot = copilot_spec(&config);
    assert!(
        copilot.metered,
        "the copilot preset's metered = true is effective"
    );

    let patch = patch_preset_fields(OLD_COPILOT_BLOCK)
        .expect("patchable")
        .expect("metered is missing");
    let lines = patch
        .additions
        .iter()
        .map(|(id, addition)| addition.log_line(id))
        .collect::<Vec<_>>();
    assert_eq!(
        lines,
        vec!["provider copilot: added metered = true (preset)"]
    );
    assert!(patch.text.contains("metered = true"), "{}", patch.text);
    assert!(
        patch.text.contains("limits = { monthly = 200 }"),
        "explicit limits survive: {}",
        patch.text
    );
    assert!(
        patch
            .text
            .contains("base_url = \"https://api.individual.githubcopilot.com\""),
        "explicit base_url survives: {}",
        patch.text
    );

    let patched = Config::parse(&patch.text).expect("patched config parses");
    assert!(copilot_spec(&patched).metered);
}

/// An explicit value is the user's decision and always wins, even when it
/// contradicts the preset.
#[test]
fn an_explicit_value_never_moves() {
    let text = r#"
[router]
default_mode = "free"

[providers.copilot]
base_url = "https://api.individual.githubcopilot.com"
auth = { type = "none" }
free = { kind = "none" }
metered = false
"#;
    let config = Config::parse(text).expect("explicit config parses");
    let copilot = copilot_spec(&config);
    assert!(!copilot.metered, "explicit metered = false wins");
    assert_eq!(copilot.free, FreeRule::None);

    let patch = patch_preset_fields(text).expect("patchable");
    assert!(patch.is_none(), "nothing to add: {patch:?}");
}

/// A preset reference plus user overrides survives a preset that gains a
/// field: the missing field is added, the overrides are not.
#[test]
fn a_preset_block_with_overrides_keeps_them_while_gaining_fields() {
    let text = r#"
[router]
default_mode = "free"

[providers.copilot]
preset = "copilot"
base_url = "https://proxy.example/v1"
auth = { type = "none" }
metered = false
"#;
    let config = Config::parse(text).expect("override config parses");
    let copilot = copilot_spec(&config);
    assert_eq!(copilot.base_url, "https://proxy.example/v1");
    assert!(!copilot.metered);

    let patch = patch_preset_fields(text)
        .expect("patchable")
        .expect("free is missing");
    let fields = patch
        .additions
        .iter()
        .map(|(_, addition)| addition.field)
        .collect::<Vec<_>>();
    assert!(fields.contains(&"free"), "{fields:?}");
    assert!(!fields.contains(&"metered"), "{fields:?}");
    assert!(!fields.contains(&"base_url"), "{fields:?}");
    assert!(!fields.contains(&"auth"), "{fields:?}");
    assert!(
        patch.text.contains("preset = \"copilot\""),
        "{}",
        patch.text
    );

    let patched = Config::parse(&patch.text).expect("patched config parses");
    let copilot = copilot_spec(&patched);
    assert_eq!(copilot.base_url, "https://proxy.example/v1");
    assert!(!copilot.metered);
}

/// A block that delegates entirely to the preset is not stale: it already
/// inherits every field the preset gains, so `init` must not materialize it.
#[test]
fn a_preset_only_block_keeps_delegating() {
    let text = r#"
[router]
default_mode = "free"

[providers.ollama]
preset = "ollama"
"#;
    let config = Config::parse(text).expect("preset-only config");
    let ollama = config
        .providers
        .iter()
        .find(|provider| provider.id == "ollama")
        .expect("ollama");
    assert_eq!(ollama.free, FreeRule::All);
    assert!(ollama.base_url.starts_with("http://127.0.0.1:11434"));
    assert!(patch_preset_fields(text).expect("patchable").is_none());
}

fn zero() -> Pricing {
    Pricing {
        prompt: 0.0,
        completion: 0.0,
    }
}

fn endpoint(provider: &str, model: &str, metered: bool) -> Endpoint {
    Endpoint {
        provider_index: 0,
        provider_id: provider.to_owned(),
        model: UpstreamModel {
            id: model.to_owned(),
            family: None,
            context_length: Some(131_072),
            max_output_tokens: Some(8_192),
            text_output: true,
            pricing: Some(zero()),
            supported_parameters: Vec::new(),
            capabilities: Capabilities {
                tools: true,
                vision: false,
                json_schema: true,
            },
        },
        free: true,
        metered,
        price: Some(ResolvedPrice {
            pricing: zero(),
            source: PriceSource::Provider,
        }),
        admission: AdmissionStatus::Passed,
        observed: None,
    }
}

fn provider(id: &str, metered: bool) -> ProviderStatus {
    ProviderStatus {
        id: id.to_owned(),
        base_url: format!("http://{id}.invalid/v1"),
        reachable: true,
        model_count: 1,
        free_count: 1,
        error: None,
        free_rule: FreeRule::All,
        metered,
    }
}

fn route(metered: bool) -> Decision {
    let catalog = Catalog {
        endpoints: vec![
            endpoint("copilot", "copilot-model", metered),
            endpoint("opencode", "unmetered-model", false),
        ],
        providers: vec![provider("copilot", metered), provider("opencode", false)],
    };
    let mut quality = HashMap::new();
    quality.insert("copilot-model".to_owned(), 0.90);
    quality.insert("unmetered-model".to_owned(), 0.75);
    let quality = QualityTable::from_config_with_models(&HashMap::new(), &quality);
    let router = Router::configured(
        vec![Mode::free()],
        "free".to_owned(),
        900,
        30,
        quality,
        Arc::new(ManualClock::new(NOW)),
    );
    let body = json!({
        "messages": [{"role": "user", "content": "Name three cities in Brazil."}],
        "max_tokens": 128
    });
    let request = router.request("free", None, &body).expect("request");
    router
        .choose_with(&request, &catalog, &lanemux::router::OpenState)
        .expect("a free choice")
}

/// The reconciled flag reaches routing: the old config no longer lets
/// `free` drain the Copilot allowance, while an explicit `metered = false`
/// still does what the user asked.
#[test]
fn the_reconciled_flag_changes_which_provider_free_chooses() {
    let old = Config::parse(OLD_COPILOT_BLOCK).expect("old config");
    let decision = route(copilot_spec(&old).metered);
    assert_eq!(decision.model_id, "unmetered-model");
    assert!(!decision.why.contains(&"metered-fallback".to_owned()));

    let opted_out = format!("{OLD_COPILOT_BLOCK}\nmetered = false\n");
    let explicit = Config::parse(&opted_out).expect("opted-out config");
    let decision = route(copilot_spec(&explicit).metered);
    assert_eq!(decision.model_id, "copilot-model");
    assert!(!decision.why.contains(&"metered-fallback".to_owned()));
}

// ---- init: the patch is what reaches disk --------------------------------

#[derive(Default)]
struct FakeRunner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl CommandRunner for FakeRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        _stdin: Option<&str>,
    ) -> Result<CommandOutput, String> {
        self.calls
            .lock()
            .expect("calls")
            .push((program.to_owned(), args.to_vec()));
        Ok(CommandOutput {
            status: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

fn unique_home(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("test-tmp")
        .join("m21");
    let index = COUNTER.fetch_add(1, Ordering::SeqCst);
    let home = root.join(format!("{tag}-{}-{index}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).expect("fake home");
    home
}

fn setup_env(home: &Path) -> SetupEnv {
    let runner = Arc::new(FakeRunner::default());
    let dead = "http://127.0.0.1:9/v1".to_owned();
    let local_urls = ["ollama", "lmstudio", "vllm", "llamacpp"]
        .into_iter()
        .map(|name| (name.to_owned(), dead.clone()))
        .collect();
    SetupEnv {
        home: home.to_path_buf(),
        env: HashMap::new(),
        runner,
        client: lanemux::provider::build_client().expect("client"),
        clock: Arc::new(ManualClock::new(NOW)) as Arc<dyn Clock>,
        base_urls: HashMap::new(),
        local_urls,
        commands_enabled: false,
        interactive: false,
        lanemux_bin: PathBuf::from("/usr/local/bin/lanemux"),
        config_path: home.join(".config/lanemux/lanemux.toml"),
        state_dir: home.join(".local/state/lanemux"),
    }
}

fn write_auth_store(home: &Path, entries: &[(&str, &str)]) {
    let path = home.join(".local/share/opencode/auth.json");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("auth dir");
    let mut map = serde_json::Map::new();
    for (id, key) in entries {
        map.insert((*id).to_owned(), json!({"type": "api", "key": key}));
    }
    std::fs::write(
        path,
        serde_json::to_string_pretty(&Value::Object(map)).expect("json"),
    )
    .expect("auth write");
}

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

async fn fake_chat(Json(body): Json<Value>) -> Json<Value> {
    let has_tools = body.get("tools").is_some();
    let wants_json = body.get("response_format").is_some();
    if has_tools {
        Json(json!({
            "id": "chatcmpl-probe",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_probe",
                        "type": "function",
                        "function": {"name": "get_time", "arguments": "{\"timezone\":\"UTC\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }))
    } else if wants_json {
        Json(json!({
            "id": "chatcmpl-probe",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "{\"ok\":true}"},
                "finish_reason": "stop"
            }]
        }))
    } else {
        Json(json!({
            "id": "chatcmpl-probe",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ready"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 1}
        }))
    }
}

async fn fake_upstream() -> (String, tokio::task::JoinHandle<()>) {
    let tags = || async { Json(json!({"models": []})) };
    let router = AxumRouter::new()
        .route("/v1/models", get(fake_models))
        .route("/api/tags", get(tags))
        .route("/v1/chat/completions", post(fake_chat));
    common::spawn(router).await
}

fn init_options() -> InitOptions {
    InitOptions {
        yes: true,
        no_service: true,
        no_probe: true,
        ..InitOptions::default()
    }
}

/// 1 + 3. `init` writes the missing field once, names it, keeps comments, and
/// the next run reports the file unchanged.
#[tokio::test]
async fn init_writes_a_missing_preset_field_once_and_preserves_comments() {
    let home = unique_home("init-preset");
    let (upstream, _upstream) = fake_upstream().await;
    write_auth_store(&home, &[("openrouter", "sk-or-v1-m21-secret-1234")]);
    let mut env = setup_env(&home);
    env.base_urls
        .insert("openrouter".to_owned(), format!("{upstream}/v1"));

    let first = run_init(&env, &init_options()).await.expect("first init");
    assert!(first.healthy, "{:?}", first.notes);
    assert!(first.preset_additions.is_empty());

    // Simulate blocks written before the preset defined `free` and `metered`,
    // and add a comment that a full re-render would lose.
    let path = &env.config_path;
    let before = std::fs::read_to_string(path).expect("config");
    let old = format!(
        "{}\n[providers.copilot]\nbase_url = \"https://api.individual.githubcopilot.com\"\nauth = {{ type = \"github_copilot\", token = \"gh:cli\" }}\ndirect_token_fallback = true\nfree = {{ kind = \"all\" }}\nlimits = {{ monthly = 200 }}\n",
        before.replace(
            "free = { kind = \"pricing_zero\" }\n",
            "# hand-written note next to the strong path\n",
        )
    );
    assert!(!old.contains("free = { kind = \"pricing_zero\" }"));
    std::fs::write(path, &old).expect("old config");

    let second = run_init(&env, &init_options()).await.expect("second init");
    assert!(second.config_changed);
    assert!(
        second
            .preset_additions
            .iter()
            .any(|line| line == "provider copilot: added metered = true (preset)"),
        "{:?}",
        second.preset_additions
    );
    assert!(
        second
            .preset_additions
            .iter()
            .any(|line| line
                == "provider openrouter: added free = { kind = \"pricing_zero\" } (preset)"),
        "{:?}",
        second.preset_additions
    );
    assert!(
        std::fs::read_to_string(path)
            .expect("patched")
            .contains("metered = true"),
        "copilot gains the flag"
    );
    let reconciled = std::fs::read_to_string(path).expect("reconciled config");
    assert!(
        reconciled.contains("free = { kind = \"pricing_zero\" }"),
        "{reconciled}"
    );
    assert!(
        reconciled.contains("# hand-written note next to the strong path"),
        "comments survive: {reconciled}"
    );
    assert!(
        Path::new(&format!("{}.bak", path.display())).is_file(),
        "the patch is backed up"
    );

    let third = run_init(&env, &init_options()).await.expect("third init");
    assert!(!third.config_changed);
    assert!(
        third.preset_additions.is_empty(),
        "{:?}",
        third.preset_additions
    );
    assert_eq!(std::fs::read_to_string(path).expect("config"), reconciled);
}

#[tokio::test]
async fn patch_is_idempotent_and_keeps_the_file_parseable() {
    let once = patch_preset_fields(OLD_COPILOT_BLOCK)
        .expect("patchable")
        .expect("missing metered");
    assert!(
        patch_preset_fields(&once.text)
            .expect("re-parses")
            .is_none()
    );
}
