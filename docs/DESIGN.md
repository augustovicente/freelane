# Design

## Goals

1. **Zero cost, structurally.** Price is a filter applied before scoring. No code path can bill a paid provider unless the user opted in at setup.
2. **Always answer.** One call survives a provider dying mid-request, two providers being rate-limited, and every remote being down — ending on-device.
3. **Provider-agnostic.** The router knows nothing about vendors. A provider is configuration; a preset is pre-filled configuration.
4. **Fast.** < 1 ms p99 of routing decisions, < 15 ms p95 of proxy overhead. Everything the hot path needs is in memory.
5. **Self-healing.** Promotions, retirements, new free models and quota resets are discovered, not configured.
6. **Explainable.** Every response names the endpoint chosen and why.
7. **Trivial to adopt.** One binary, one `init` command, no docs required.

## Non-goals

Multi-user auth, hosting, spending money by default, benchmarking, cross-provider prompt caching, protocols other than OpenAI (plus a thin Anthropic shim if a client insists).

## Stack

| Concern | Choice | Why |
| --- | --- | --- |
| runtime | `tokio` | one process, many concurrent streams |
| HTTP server | `axum` | first-class streaming bodies and SSE |
| HTTP client | `reqwest` + `rustls` | no OpenSSL, streamed responses |
| state | `rusqlite` (bundled) | durable quota windows, ad-hoc inspection |
| config | `serde` + `toml` | readable, commentable, diffable |
| CLI | `clap` (derive) | `init`, `doctor`, `serve`, `providers` |
| logs | `tracing` | structured, level-filtered |

Distribution is a single static binary per target. No runtime, no service manager dependency, no Python.

## Components

| Component | Responsibility | Runs |
| --- | --- | --- |
| **Front door** | OpenAI routes, streaming, auth, limits | per request |
| **Normalizer** | Requirements (tools, images, JSON schema, context), token estimate, shape normalization | per request |
| **Catalog** | Live endpoints with price, caps, limits; diffs on sync | sync loop |
| **Admission** | Evidence run before a model joins the pool; observed caps override declared | event |
| **Router** | Eligibility → score → stickiness → hedge plan | per request |
| **Store** | Breakers, quota ledger, latency EWMA, evidence, request metadata | async |
| **Provider layer** | Declarative specs; auth strategies; error mapping | per request |
| **Setup** | Detect credentials, verify, admit, write config, wire clients, install service | `init` |
| **Admin** | Health, decisions, catalog, metrics, dashboard | on demand |

## The provider layer

Three axes are declarative, and only these three. Everything above them is vendor-neutral.

### 1. Transport

OpenAI-compatible HTTP (`/chat/completions`, `/models`) is the only upstream transport. It is what OpenRouter, Groq, Cerebras, Together, Mistral, DeepSeek, Ollama, vLLM, LM Studio and llama.cpp all speak — which is why "agnostic" is achievable rather than aspirational. Anthropic and Gemini are reachable through their OpenAI-compatible endpoints.

### 2. Auth

| Strategy | Use |
| --- | --- |
| `none` | local runtimes |
| `bearer` | almost everything; `key` is a `keychain:` or `env:` reference |
| `header` | static extra headers with a bearer or without one |
| `github_copilot` | GitHub OAuth token → short-lived Copilot token, refreshed in the background |
| `device_flow` | reserved for future OAuth providers |

Credentials are always references. A literal key in `freelane.toml` is rejected, not merely discouraged.

### 3. Free rule and limits

```toml
free   = { kind = "pricing_zero" }         # /models reports price 0
free   = { kind = "id_suffix", value = ":free" }
free   = { kind = "all" }                   # local runtime
free   = { kind = "allow", models = ["a", "b"] }
limits = { rpm = 20, rpd = 50, monthly = 50, reset = "monthly:UTC+0" }
limits.headers = { remaining = "x-ratelimit-remaining-requests", reset = "x-ratelimit-reset-requests" }
```

`limits` is an *estimate seed*; `429` and `Retry-After` are the truth and always win. Providers that publish nothing get conservative defaults and learn from failures.

### Presets

A preset is a TOML fragment: base URL, auth strategy, free rule, limits, and a few quirks. Adding a provider to the product is adding a fragment, not adding code. See [`PROVIDERS.md`](PROVIDERS.md).

## Request lifecycle

```
1  auth + parse          reject unknown model IDs, oversize bodies
2  normalize             required caps, est_tokens, max_tokens clamp
3  sticky?               session key seen recently → pin that endpoint
4  eligible              free ∧ breaker closed ∧ quota > 0 ∧ caps ⊇ required ∧ ctx ≥ est+max
5  score + plan          rank; decide whether the top two hedge
6  dispatch              stream to client, keep an abort handle per arm
7  first token           settle: cancel losing arms, record latency
8  stream                pure passthrough; usage from the final chunk
9  observe               breaker, EWMA, ledger, decision record
```

Steps 3–5 do no I/O. The store is written after the response settles.

## Failure semantics

**A request may be retried or hedged only before the first byte reaches the client.**

| Phase | Failure | Action |
| --- | --- | --- |
| eligible set empty | nothing matches | degradation ladder → `503` + `Retry-After` |
| connect / headers | timeout, 5xx, 429 | next candidate, max 3, still zero tokens emitted |
| hedging window | no first token by deadline | start arm 2, first byte wins, abort loser |
| after first token | upstream stream error | **never retry.** SSE `error` with `freelane.partial=true`, then stop. Mark breaker. |
| after first token, opted in | `X-FreeLane-Retry: safe` on an idempotent, tool-free request | one restart allowed |
| tool arguments | truncated or invalid JSON | one repair pass on the same model, then fail that call |

A truncated stream is not a routing failure. Restarting it silently would duplicate output, corrupt tool-call state, and double-charge quota.

## Quota ledger

```
quota_windows(provider, kind, window_start, limit, used, confidence, reset_at)
  kind: rpm | rpd | monthly
```

- `used += 1` optimistically at dispatch, so concurrent requests cannot all take the last slot.
- Reconcile from headers when present.
- `429` sets `exhausted_until = now + Retry-After`, stronger than any estimate.
- Windows persist in SQLite. A restart does not hand back spent quota.
- `confidence` decays; a low-confidence window still orders candidates but does not gate probing or hedging.

When the ledger is wrong, it is wrong by being too cautious — costing latency, never money.

## Catalog sync

Every 15 minutes, fetch each provider's model list (no tokens). Diff against the snapshot:

| Change | Effect |
| --- | --- |
| new free model | queued for admission; joins on pass |
| became paid | evicted at once; in-flight streams finish |
| removed | evicted, breaker reset |
| context or price changed | snapshot updated; evidence invalidated if the version moved |

A sync can be forced by a burst of `404 model_not_found` or `402`, which usually means the snapshot is stale. Sync is diff-only and hot: no restart, no config edit. Virtual model IDs never change, which is why nothing downstream needs updating.

## Admission gate

Providers overstate capabilities. A model that advertises tools but emits malformed `tool_calls` breaks an agent loop in a way that looks like user error.

Before a model is routable it runs four tiny probes, once per model version, a few hundred tokens total:

| Probe | Passes when |
| --- | --- |
| smoke | 200 and non-empty completion |
| tools | well-formed `tool_calls` for a trivial `get_time` schema |
| json | valid JSON under `response_format: json_schema` |
| context | accepts a prompt near its advertised window (only if ≥ 32k) |

Results are stored with a date and model version. **Observed caps override declared caps** for routing. A model that passes `smoke` but fails `tools` is still eligible for `auto-fast`, never for `auto`.

Admission is quota-aware: a few probes per hour per provider, skipped when headroom is low. `freelane init` runs it once so the first request is already fast.

## Setup subsystem

Setup is a first-class component, not a README. It must work on a machine it has never seen, with credentials the user already has.

```
detect → propose → verify → admit → write → wire → install → smoke
```

Full behaviour in [`SETUP.md`](SETUP.md). The design constraints that matter:

- **Detection before questions.** Every credential the user already installed is found and reused; only genuinely missing ones are asked for, one line each, skippable.
- **Verify, don't trust.** A key that exists but is dead is reported as dead during setup, not discovered at 3 a.m.
- **Idempotent.** Running `init` twice is safe; it diffs and proposes.
- **Non-interactive.** `init --yes` works from a script, an Ansible task, or a dotfiles bootstrap.
- **Never destructive.** Client config edits are backed up, and shown before writing.

## Storage

SQLite in WAL mode at the platform config dir (`~/Library/Application Support/freelane/freelane.db` on macOS, `~/.local/state/freelane/` on Linux).

| Table | Contents | Retention |
| --- | --- | --- |
| `endpoints` | latest catalog snapshot | current |
| `health` | sliding outcomes per endpoint | 24 h |
| `quota_windows` | ledger | current |
| `model_evidence` | admission results | per model version |
| `requests` | metadata only: endpoint, tokens, latency, outcome | 7 days |

Prompts and completions are **not** stored by default. Body logging is opt-in and redacted.

## Configuration

`freelane.toml` (project, then user), overridden by `FREELANE_*` env, then flags.

```toml
[server]
port = 8787
bind = "127.0.0.1"

[router]
hedge_after_ms = 900
max_attempts = 3
sticky_ttl_minutes = 30

[providers.openrouter]
preset = "openrouter"
key = "keychain:freelane/openrouter"

[quality]
# curated family → 0.0–1.0, versioned in git
```

## Security

- Binds `127.0.0.1`; `0.0.0.0` requires an explicit flag and prints a warning.
- One bearer key for local clients, constant-time compared.
- Provider credentials from the macOS Keychain (`keychain:` refs) or env. Literal keys in config are a hard error.
- No prompt or completion logging by default; `X-FreeLane-Log: body` is per-request and still redacted.
- `/_system/*` requires the client key and is never proxied upstream.

## Observability

| Endpoint | Purpose |
| --- | --- |
| `GET /_system/health` | breaker state, headroom, last error per endpoint |
| `GET /_system/catalog` | pool with observed caps and tier |
| `GET /_system/decisions?limit=50` | recent decisions with scores |
| `GET /metrics` | Prometheus: requests, fallbacks, hedge wins, 429s, TTFT |

Plus a one-page dashboard at `/`, no build step: pool, breakers, quota bars, live decision feed.

## Performance budget

| Stage | Budget |
| --- | --- |
| auth + parse | < 1 ms |
| normalize + estimate | < 2 ms |
| route (in-memory) | < 0.5 ms p99 |
| proxy overhead total | < 15 ms p95 |
| resident memory | < 40 MB steady |
| binary size | < 15 MB stripped |

Upstream time-to-first-token dominates and is not ours to fix, which is exactly why hedging exists.
