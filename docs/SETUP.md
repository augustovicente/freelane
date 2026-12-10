# Setup

The requirement is blunt: a person with a different setup should get to a working router without reading this file. So `lanemux init` is a component with a spec, not a convenience wrapper.

## The one command

```bash
lanemux init
```

Roughly 30 seconds, and at the end a gateway is running on `127.0.0.1:8787` and at least one client is pointed at it.

```
lanemux init

  detecting credentials
  ✓ openrouter        from ~/.local/share/opencode/auth.json
  ✓ opencode-go       from ~/.local/share/opencode/auth.json
  ✓ ollama            running on 127.0.0.1:11434
  ✓ apple             lanemux-apple /health: available
  · copilot           gh installed, not signed in — skip? [Y/n]
  · groq              paste a key, or leave blank to skip: ****

  verifying
  ✓ openrouter        412 models, 37 free
  ✓ opencode-go       9 models, 3 free
  ✓ ollama            4 models, all free

  probing new free models (37)  ████████████████████ 37/37
  ✓ 31 usable · 4 no tools · 2 failed context

  writing ~/.config/lanemux/lanemux.toml           (0600)
  writing ~/.config/opencode/opencode.jsonc          (backup: .bak)
  installing launchd service                          lanemux.serve, lanemux.apple

  ready → http://127.0.0.1:8787/v1   (key in LANEMUX_KEY)
  first request: auto → openrouter/glm-4.6:free (tier 3, 1.2s)
```

## Steps

### 1. Detect

Nothing is written in this phase. Every source is read-only.

| Source | Path / mechanism | Provides |
| --- | --- | --- |
| OpenCode auth store | `~/.local/share/opencode/auth.json` | `opencode`, `opencode-go`, `openrouter` and any other provider the user already connected in OpenCode |
| Orca / OpenCode config | `~/.config/opencode/opencode.jsonc` | existing provider blocks to reuse and to extend |
| environment | `OPENROUTER_API_KEY`, `GROQ_API_KEY`, `CEREBRAS_API_KEY`, `TOGETHER_API_KEY`, `MISTRAL_API_KEY`, `DEEPSEEK_API_KEY`, `GEMINI_API_KEY`, `OPENAI_API_KEY` | bearer keys |
| GitHub CLI | `gh auth token` | Copilot, via token exchange |
| local runtimes | `127.0.0.1:11434` `/api/tags` and `/v1/models` | Ollama |
| | `127.0.0.1:1234/v1` | LM Studio |
| | `127.0.0.1:8000/v1` | vLLM |
| | `127.0.0.1:8080/v1` | llama.cpp |
| Apple helper | `GET http://127.0.0.1:8790/health` | on-device availability |

Reading another app's auth store is only ever a *proposal*. The key is displayed masked, and nothing is imported without a yes. A key is copied into the Keychain; the original file is never modified.

### 2. Propose

A single table of "here is what I found, here is what I would use". Anything missing is asked for once, one line, skippable. Nothing is mandatory: a machine with only Ollama is a valid setup.

### 3. Verify

Every detected provider is hit concurrently: `/models` reachable, key accepted, free models enumerated. A dead key is reported as dead *now*, with the provider's own error string, and excluded — rather than discovered during a request later.

Distinguishes: `401` (bad key), `402` (no entitlement / exhausted), `404` (wrong base URL), network error (offline or wrong port). Those four are the entire onboarding failure surface.

### 4. Admit

Admission probes run for every newly discovered free model (see DESIGN § Admission gate), in parallel, capped so a fresh install cannot burn a daily quota before serving a single request.

Models that fail `tools` are recorded and routed only to `auto-fast`. Models that fail `smoke` are excluded.

### 5. Write

| File | Contents | Mode |
| --- | --- | --- |
| `~/.config/lanemux/lanemux.toml` | providers, limits, router defaults | `0600` |
| `~/.config/lanemux/lanemux.env` | `LANEMUX_KEY`, the local client key | `0600` |
| Keychain | one entry per provider key, plus `lanemux/client` | — |
| `~/.local/state/lanemux/lanemux.db` | catalog, ledger, evidence | `0600` |

Credentials land in the Keychain, and the config holds `keychain:` references only. On Linux, the equivalent is the Secret Service (`libsecret`) with an env fallback.

The client key is generated once: a re-run of `init` reuses it. `lanemux key` prints it for any client on the machine, and the installed service gets the same value from the env file (Linux) or the plist (macOS).

### 6. Wire clients

Detected clients are offered a patch, with a backup and a diff:

| Client | Action |
| --- | --- |
| OpenCode / Orca | add `providers.lanemux` to `opencode.jsonc` with no credential plumbing; loopback trust mode serves it |
| shell | `export LANEMUX_KEY="$(lanemux key)"` and a `curl` example |
| dotfiles | `init --print-config` emits a config with no secrets for committing |

Nothing is patched without a yes, and the exact block is shown first.

OpenCode cannot send a credential for a custom provider id, so when `init` finds an
OpenCode config it writes `[server] auth = "none"` and says so in its summary. That
is a loopback trust mode: any process running as this user can use the gateway
without a key. It is refused unless `bind` is a loopback address, and every request
carrying an `Origin` header is refused with `403` so a browser page cannot reach it.
A fresh install with no OpenCode stays on `bearer`, and an explicit
`[server] auth = "bearer"` written by the owner is never overwritten. To switch back,
set `auth = "bearer"` and restart the service; the trade-off is that OpenCode will
then fail again, because it does not send the `Authorization` header.

### 7. Install

| Platform | Mechanism |
| --- | --- |
| macOS | `~/Library/LaunchAgents/dev.lanemux.serve.plist` and `dev.lanemux.apple.plist`, `KeepAlive`, logs in `~/Library/Logs/lanemux/` |
| Linux | `~/.config/systemd/user/lanemux.service`, `Restart=always`, `EnvironmentFile` for the key |
| other | `lanemux serve` output, and a printed warning that nothing supervises it |

The generated plist sets `PATH` starting with `/opt/homebrew/bin`, because a LaunchAgent otherwise inherits a minimal `PATH` and cannot find `gh auth token` or `security`. `lanemux service uninstall` reverses it.

A LaunchAgent captures its environment at `bootstrap`. When `init` writes or changes the plist it `bootout`s the label and `bootstrap`s it again, rather than `kickstart`ing it; a kickstart would keep the old environment (including a stale `LANEMUX_KEY`) and leave a service that starts and rejects every client.

### 8. Smoke

Up to three eligible, free endpoints are tried in a deterministic order, showing which model answered and how long it took. A single `429` moves to the next candidate; if all three are rate-limited, setup exits non-zero with `no provider with headroom right now (earliest reset …)` instead of a false failure. Smoke never writes admission evidence, the ledger or a breaker.

`lanemux doctor` calls the gateway's authenticated `/_system/health`; `running` means a request answered, not that launchd has a record. Otherwise it prints `not serving (<reason>)`, the last exit code and the stderr tail.

## Flags

| Flag | Effect |
| --- | --- |
| `--yes` | non-interactive: env only, skip anything requiring a prompt, install the service |
| `--no-service` | write config, do not install a background service |
| `--no-probe` | skip admission (fast, but the first request pays the cost) |
| `--providers a,b` | restrict to these providers |
| `--print-config` | emit config to stdout, write nothing |
| `--allow-paid` | permit paid providers as a last resort; off by default and printed loudly when on |
| `--copilot-direct` | write `direct_token_fallback = true` for Copilot: sends the GitHub CLI credential to the Copilot host with the VS Code Copilot identity headers. Off by default; a terms-of-service judgement |
| `--force` | overwrite existing config instead of diffing |

## Copilot direct-credential fallback

`lanemux init --copilot-direct` is the one action that enables it:

```toml
[providers.copilot]
preset = "copilot"
direct_token_fallback = true
```

The flag makes `init` write that line once and prints exactly what it means: the GitHub CLI token (`gh auth token`) is sent directly to the Copilot account host with the VS Code Copilot identity headers (`Copilot-Integration-Id: vscode-chat`, `Editor-Version: vscode/1.104.1`, `Editor-Plugin-Version: copilot-chat/0.48.1`). This is a terms-of-service judgement you are making, not a neutral setting. It is off by default, cannot be enabled from an environment variable, and re-running `init` without the flag never turns a `false` into `true`.

A rejected credential is loud: one WARN with the stable text `provider credential rejected`, one macOS notification, a line in `doctor` and `last_rejection` in `/_system/health`. The WARN is once per rejection episode; a later successful request re-arms it. `[notify] provider_rejected = false` suppresses only the desktop notification.

## Idempotency

`init` is a reconciler, not a generator: it reads existing config, diffs against what it would write, and proposes. Running it on a configured machine adds newly found providers and reports drift — it does not reset quotas, breakers, or evidence.

Preset fields a block predates are patched in place rather than re-rendered. The
patch inserts only the missing assignments into the existing
`[providers.<id>]` table, keeps comments and field order, prints one
`provider copilot: added metered = true (preset)` line per addition, and writes
`lanemux.toml.bak` first. Explicit values are never changed, and a second run
reports `config unchanged`. A provider block with only `preset = "..."`
inherits new fields automatically and is left untouched.

## `doctor`

The recovery path when something is wrong. No arguments, one page, exits non-zero if unhealthy:

```
lanemux doctor

  service     running, pid 4821, up 3d 02h
  bind        127.0.0.1:8787
  compression enabled, mode caveman (all modes; min_saving 15%, system prompts off)
  config      ~/.config/lanemux/lanemux.toml (ok)
  database    ok, 1.2 MB, wal

  provider      auth        quota            health
  openrouter    ok          rpd 41/50        2 open, 35 ok
  opencode-go   ok          —                9 ok
  ollama        none        —                4 ok
  apple         ok          1 slot            ok

  last rejection
    copilot HTTP 401 at 2026-12-07T18:14:05Z: stale token

  last 3 fallbacks
    openrouter/qwen3:free   429 → opencode-go/glm:free
    ...
```

## Implementation notes (M4)

These are deliberate bounds on the spec above:

- **Admission probes are inconclusive, not fatal, on 429/402/5xx/timeouts/network errors.** The model is stored as `unproven (reason)`, remains eligible with a confidence penalty and ranks below a proven model. Only a 200 with a malformed/empty payload, a 400, 404 or 422 is a definitive failure. A 429 stops the sweep and is retried after `Retry-After` on a later sync. Two probes run in flight (three for local runtimes). Meta-routers (`openrouter/auto`, `openrouter/free`, `openrouter/pareto-*`) are excluded from the catalog, admission and quality warnings, and a context probe failure lowers the advertised window to 32k.
- **Admission context probe** is capped at 32k prompt tokens. It still catches a wildly overstated window, and it keeps a fresh install from spending a million tokens per 1M-context model. Models advertising less than 32k skip the probe entirely.
- **Admission is bounded per run** to 64 models per provider and is skipped for a provider whose ledger headroom is below 25%. `init` probes free models; the running gateway queues every model without complete evidence, including models that appear during catalog sync.
- **Evidence is keyed by a model fingerprint** (id, context, output limit, price, declared capabilities, supported parameters), so a price or context change invalidates it automatically. It is stored as `provider/model/version/probe` rows in `model_evidence`.
- **Copilot and Apple are detected, then skipped** with an explicit reason until the Copilot token exchange and the Apple bridge land (M4b/M4c). Detection is still read-only and still shows the masked source.
- **OpenCode wiring** emits the V2 provider block (`name`, `package`, `settings`, `models`, plus `env` only when `auth = "bearer"`), patches it into `opencode.jsonc` as text so comments and key order survive, backs the file up to `opencode.jsonc.bak`, and prints the block and diff before writing. The block lists `auto`, `free`, `free-raw`, `low`, `low-raw`, `best` and `best-raw`: OpenCode V2.4.5 ignores provider-level headers for a custom `openai-compatible` provider, so the model id is the only reliable control and the raw twins must be in the picker. Re-running `init` replaces an old four-model block in place. If the file cannot be parsed safely it refuses and prints the block for manual pasting. `--yes` is the explicit yes; without it the file is untouched.
- **`init --compression inherit|off|caveman|terse`** chooses the install-time default in `[compression]` (`inherit` keeps the built-in `caveman`; `off` writes `enabled = false`). Per-request overrides still come from `X-Lanemux-Compression` or a `-raw` model id.
- **`--dry-run` still verifies, admits and smokes**, because those are reads. It writes no config, no client patch, no service unit and no evidence.
- **Linux credentials** use `secret-tool` (Secret Service) with the same `keychain:` references. macOS uses `security add-generic-password -s lanemux/<provider>`.
- **`--no-probe`** skips admission during `init`. A gateway started later probes the missing models; until they are admitted they are `unproven` and still eligible with the confidence penalty. The probe cost is moved to startup instead of the first request.
- **Doctor** checks the service, bind, config validity, database, provider auth, quota/health counters and the last three non-OK requests. A rejected key is unhealthy and exits non-zero; a missing service is reported but not fatal.

## Failure philosophy

Setup never leaves the machine in a half state that looks finished. Either a provider is verified and written, or it is reported and skipped. `--yes` is allowed to end with zero providers, in which case it exits non-zero and says exactly what to set.
