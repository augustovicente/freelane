# Design

## Goals

1. **Cost is a dial, never a surprise.** Every request runs under a named mode that declares its own ceiling and budget. Cost is enforced at admission, before anything is dispatched, and reconciled from real `usage` afterwards. A request never escalates to a dearer mode on its own; it only ever degrades to a cheaper one.
2. **Always answer.** One call survives a provider dying mid-request, two providers being rate-limited, and every remote being down — ending on-device.
3. **Provider-agnostic.** The router knows nothing about vendors. A provider is configuration; a preset is pre-filled configuration.
4. **Fast.** < 1 ms p99 of routing decisions, < 15 ms p95 of proxy overhead. Everything the hot path needs is in memory.
5. **Self-healing.** Promotions, retirements, new free models and quota resets are discovered, not configured.
6. **Explainable.** Every response names the endpoint chosen and why.
7. **Trivial to adopt.** One binary, one `init` command, no docs required.

## Non-goals

Multi-user auth, hosting, unbounded spending, benchmarking, cross-provider prompt caching, protocols other than OpenAI (plus Anthropic and Gemini through their OpenAI-compatible endpoints).

## Modes

A mode is the unit of policy. It is what a client selects, and what the router obeys.

```toml
[modes.free]
label            = "Free"
max_price        = { input = 0.0, output = 0.0 }
max_request_cost = 0.0
monthly_budget   = 0.0
min_quality      = 0.0
objective        = "quality"
on_budget_end    = "fail"        # free has nothing to degrade to but on-device

[modes.low]
label            = "Low cost"
max_price        = { input = 0.50, output = 1.50 }
max_request_cost = 0.02
monthly_budget   = 10.0
min_quality      = 0.55
objective        = "cost"
on_budget_end    = "degrade"     # low -> free
```

Design constraints that matter:

- **Modes are configuration.** Adding `balanced`, `best`, or `client-x` is a `[modes.*]` block and a new model ID; no code changes.
- **Every mode has a budget and a quality floor.** A mode with no floor will happily route to a model that cannot hold a tool schema, which is more expensive than the model it replaced.
- **Only downward degradation.** `low` may fall to `free`; `free` may never rise to `low`. Cost surprises are the one failure this product cannot have.
- **Model IDs are derived, not enumerated.** `[modes.X]` plus the class list yields `X`, `X-fast`, `X-smart`, `X-long`, `X-vision`, all served from `/v1/models`.
- **`free` is a mode, not a special case.** `max_request_cost = 0` makes `cost_score` constant, so the `quality` objective naturally means "best free model". One code path, not two.
- **Compression is global.** One `[compression]` block applies to every mode; no mode carries its own compression field. The guardrails and the header are in [`ROUTING.md`](ROUTING.md) § Compression.

See [`ROUTING.md`](ROUTING.md) § Objectives for how each mode ranks its eligible set.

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

Credentials are always references. A literal key in `lanemux.toml` is rejected, not merely discouraged.

### 3. Price and limits

Price is what modes are enforced against, so it needs a trust hierarchy rather than a single source:

| Source | Used when | Freshness |
| --- | --- | --- |
| provider `/models` | it publishes `pricing` (OpenRouter does, most do not) | every sync |
| [models.dev](https://models.dev) | the provider publishes nothing; 9,898 models, 327 providers | every sync |
| `[pricing.override]` in config | you know better, or you are behind a reseller | at load |
| none | nothing knows | excluded from every capped mode |

```toml
pricing = { source = "provider" }            # trust /models
pricing = { source = "models.dev" }          # look it up
pricing = { source = "all_free" }            # local runtime
pricing = { override = { "llama-3.3-70b" = { input = 0.59, output = 0.79 } } }
limits  = { rpm = 20, rpd = 50, monthly = 2000, reset = "monthly:UTC+0" }
limits.headers = { remaining = "x-ratelimit-remaining-requests", reset = "x-ratelimit-reset-requests" }
```

A model whose price is unknown is **not rare** — most providers omit pricing — and treating "unknown" as "free" is how a project accidentally spends money. It is excluded from `free`, `low` and any capped mode, and stays available in `best` with a warning on `/_system/catalog`.

`limits` is an *estimate seed*; `429` and `Retry-After` are the truth and always win. Providers that publish nothing get conservative defaults and learn from failures.

### Presets

A preset is a TOML fragment: base URL, auth strategy, price source, limits, and a few quirks. Adding a provider to the product is adding a fragment, not adding code. See [`PROVIDERS.md`](PROVIDERS.md).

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
| after first token | upstream stream error | **never retry.** SSE `error` with `lanemux.partial=true`, then stop. Mark breaker. |
| after first token, opted in | `X-Lanemux-Retry: safe` on an idempotent, tool-free request | one restart allowed |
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

## Spend ledger

Quota is "how many requests"; spend is "how much money", and modes care about both.

```
spend(mode, provider, period, usd, confidence)
```

- Charged from the provider's reported `usage` (prompt, completion, cached tokens) at the price that was in force at dispatch time — never at today's price, because a repricing mid-month must not rewrite history.
- When a provider reports no usage, estimate from the token counter used for admission and mark the row `estimated`, so `lanemux spend` can say how much of the total is guesswork.
- Reconciled against the provider's own billing dashboard at setup and on demand, which catches systematic drift in one step.
- `monthly_budget` is enforced at admission using worst-case cost, so the budget can be slightly under-spent but never over.

The `objectives` in [`ROUTING.md`](ROUTING.md) rank by *expected* cost; admission enforces *worst-case* cost. Ranking optimistic and admitting pessimistic is what keeps a cheap mode from quietly becoming an expensive one.

## Catalog sync

Every 5 minutes at rest, 60 s for five minutes after an error burst, backing off to 15 minutes when quiet, fetch each provider's model list (no tokens). Diff against the snapshot:

| Change | Effect |
| --- | --- |
| new free model | queued for admission; joins on pass |
| became paid | evicted at once; in-flight streams finish |
| removed | evicted, breaker reset |
| context or price changed | snapshot updated; evidence invalidated if the version moved |

A sync can be forced by a burst of `404 model_not_found` or `402`, which usually means the snapshot is stale. Sync is diff-only and hot: no restart, no config edit. Virtual model IDs never change, which is why nothing downstream needs updating.

## Admission gate

Providers overstate capabilities. A model that advertises tools but emits malformed `tool_calls` breaks an agent loop in a way that looks like user error.

Every model runs four probes once per model version. Smoke/tools/json are a few hundred tokens; the context probe is capped at 32k prompt tokens so a large advertised window is tested without spending a million tokens. A model with no evidence yet, or an inconclusive probe (429/402/5xx/network), is still eligible with a confidence penalty; only a definitive bad payload or capability failure removes it:

| Probe | Passes when |
| --- | --- |
| smoke | 200 and non-empty completion |
| tools | well-formed `tool_calls` for a trivial `get_time` schema |
| json | valid JSON under `response_format: json_schema` |
| context | accepts a prompt near its advertised window (only if ≥ 32k) |

Results are stored with a date, status and model version. **Observed caps override declared caps** for routing; a 429 is stored as `inconclusive`, never `failed`. A model that passes `smoke` but fails `tools` is still eligible for `auto-fast`, never for `auto`.

Admission is quota-aware: a few probes per hour per provider, skipped when headroom is low. `lanemux init` runs it once so the first request is already fast.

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

SQLite in WAL mode at the platform config dir (`~/Library/Application Support/lanemux/lanemux.db` on macOS, `~/.local/state/lanemux/` on Linux).

| Table | Contents | Retention |
| --- | --- | --- |
| `endpoints` | latest catalog snapshot | current |
| `health` | sliding outcomes per endpoint | 24 h |
| `quota_windows` | ledger | current |
| `model_evidence` | admission results | per model version |
| `spend` | per-mode, per-provider USD from real `usage` | current month |
| `requests` | metadata only: endpoint, tokens, cost, latency, outcome | 7 days |

Prompts and completions are **not** stored by default. Body logging is opt-in and redacted.

## Configuration

`lanemux.toml` (project, then user), overridden by `LANEMUX_*` env, then flags.

```toml
[server]
port = 8787
bind = "127.0.0.1"
auth = "bearer"          # bearer (default) | none (loopback trust, see Security)

[router]
hedge_after_ms = 900
max_attempts = 3
sticky_ttl_minutes = 30
default_mode = "low"

[compression]
enabled = true
mode = "caveman"          # none | caveman | terse | caveman+terse
min_saving = 0.15
compress_system = false

[modes.free]
max_price = { input = 0.0, output = 0.0 }
max_request_cost = 0.0
objective = "quality"

[modes.low]
max_price = { input = 0.50, output = 1.50 }
max_request_cost = 0.02
monthly_budget = 10.0
min_quality = 0.55
objective = "cost"
on_budget_end = "degrade"

[providers.openrouter]
preset = "openrouter"
key = "keychain:lanemux/openrouter"

[quality]
# curated family → 0.0–1.0, versioned in git
```

## Security

- Binds `127.0.0.1`; `0.0.0.0` requires an explicit flag and prints a warning.
- One bearer key for local clients, constant-time compared. This is the default (`auth = "bearer"`).
- `auth = "none"` is a loopback trust mode for clients that cannot send a header (OpenCode's custom providers). It is legal only with a loopback `bind`; anything else is a hard startup error. Any process running as this user can use the gateway without a key, so it logs one startup WARN.
- Under `auth = "none"`, any request carrying an `Origin` header is refused with `403`. A browser page must never be able to reach a keyless local gateway; a non-browser client does not send `Origin`.
- Provider credentials from the macOS Keychain (`keychain:` refs) or env. Literal keys in config are a hard error.
- No prompt or completion logging by default; `X-Lanemux-Log: body` is per-request and still redacted.
- `/_system/*` requires the client key and is never proxied upstream.

## Observability

| Endpoint | Purpose |
| --- | --- |
| `GET /_system/health` | breaker state, headroom, last error per endpoint |
| `GET /_system/catalog` | pool with observed caps and tier |
| `GET /_system/decisions?limit=50` | recent decisions with scores |
| `GET /_system/stats` | per-provider and per-mode aggregates for the dashboard: quota, rpm, error rate, last error, spend, compression and latency percentiles |
| `GET /metrics` | Prometheus: requests, fallbacks, hedge wins, 429s, TTFT |

Plus a one-page dashboard at `/`, no build step: pool, breakers, quota bars, live decision feed. The terminal view is `lanemux dashboard`: it polls `/_system/stats` and `/_system/decisions` and never opens the database, so it can run alongside the serving process without fighting WAL.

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
