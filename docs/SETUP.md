# Setup

The requirement is blunt: a person with a different setup should get to a working router without reading this file. So `freelane init` is a component with a spec, not a convenience wrapper.

## The one command

```bash
freelane init
```

Roughly 30 seconds, and at the end a gateway is running on `127.0.0.1:8787` and at least one client is pointed at it.

```
freelane init

  detecting credentials
  ✓ openrouter        from ~/.local/share/opencode/auth.json
  ✓ opencode-go       from ~/.local/share/opencode/auth.json
  ✓ ollama            running on 127.0.0.1:11434
  ✓ apple             helper installed, model available
  · copilot           gh installed, not signed in — skip? [Y/n]
  · groq              paste a key, or leave blank to skip: ****

  verifying
  ✓ openrouter        412 models, 37 free
  ✓ opencode-go       9 models, 3 free
  ✓ ollama            4 models, all free

  probing new free models (37)  ████████████████████ 37/37
  ✓ 31 usable · 4 no tools · 2 failed context

  writing ~/.config/freelane/freelane.toml           (0600)
  writing ~/.config/opencode/opencode.jsonc          (backup: .bak)
  installing launchd service                          freelane.serve

  ready → http://127.0.0.1:8787/v1   (key in FREELANE_KEY)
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
| Apple helper | `freelane-apple --probe` | on-device availability |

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
| `~/.config/freelane/freelane.toml` | providers, limits, router defaults | `0600` |
| Keychain | one entry per provider key | — |
| `~/.local/state/freelane/freelane.db` | catalog, ledger, evidence | `0600` |

Credentials land in the Keychain, and the config holds `keychain:` references only. On Linux, the equivalent is the Secret Service (`libsecret`) with an env fallback.

### 6. Wire clients

Detected clients are offered a patch, with a backup and a diff:

| Client | Action |
| --- | --- |
| OpenCode / Orca | add `providers.freelane` to `opencode.jsonc` |
| shell | print `export FREELANE_KEY=…` and a `curl` example |
| dotfiles | `init --print-config` emits a config with no secrets for committing |

Nothing is patched without a yes, and the exact block is shown first.

### 7. Install

| Platform | Mechanism |
| --- | --- |
| macOS | `~/Library/LaunchAgents/dev.freelane.serve.plist`, `KeepAlive`, logs in `~/Library/Logs/freelane/` |
| Linux | `~/.config/systemd/user/freelane.service`, `Restart=always` |
| other | `freelane serve` output, and a printed warning that nothing supervises it |

`freelane service uninstall` reverses it.

### 8. Smoke

One real request through `auto`, showing which model answered and how long it took. If this fails, setup is not finished — and it says so.

## Flags

| Flag | Effect |
| --- | --- |
| `--yes` | non-interactive: env only, skip anything requiring a prompt, install the service |
| `--no-service` | write config, do not install a background service |
| `--no-probe` | skip admission (fast, but the first request pays the cost) |
| `--providers a,b` | restrict to these providers |
| `--print-config` | emit config to stdout, write nothing |
| `--allow-paid` | permit paid providers as a last resort; off by default and printed loudly when on |
| `--force` | overwrite existing config instead of diffing |

## Idempotency

`init` is a reconciler, not a generator: it reads existing config, diffs against what it would write, and proposes. Running it on a configured machine adds newly found providers and reports drift — it does not reset quotas, breakers, or evidence.

## `doctor`

The recovery path when something is wrong. No arguments, one page, exits non-zero if unhealthy:

```
freelane doctor

  service     running, pid 4821, up 3d 02h
  bind        127.0.0.1:8787
  config      ~/.config/freelane/freelane.toml (ok)
  database    ok, 1.2 MB, wal

  provider      auth        quota            health
  openrouter    ok          rpd 41/50        2 open, 35 ok
  opencode-go   ok          —                9 ok
  ollama        none        —                4 ok
  apple         ok          1 slot            ok

  last 3 fallbacks
    openrouter/qwen3:free   429 → opencode-go/glm:free
    ...
```

## Failure philosophy

Setup never leaves the machine in a half state that looks finished. Either a provider is verified and written, or it is reported and skipped. `--yes` is allowed to end with zero providers, in which case it exits non-zero and says exactly what to set.
