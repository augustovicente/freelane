# Design

## Goals

1. **Zero cost, structurally.** Cost is a filter applied before scoring, not a weight inside it. If no free endpoint qualifies, the request fails with a diagnostic. There is no code path that can bill a paid model.
2. **Always answer.** A single call should survive one provider dying mid-request, two providers being rate-limited, and every remote being unavailable — in that order, ending on-device.
3. **Fast.** The router adds < 1 ms p99 of decisions and < 15 ms p95 of proxy overhead. Everything the hot path needs is in memory.
4. **Self-healing and self-updating.** Promotions, retirements, new free models and quota resets are discovered, not configured.
5. **Explainable.** Every response names the endpoint chosen and why. Debugging must never require reading logs.

## Non-goals

Multi-user auth, hosting, spending money, model quality benchmarking, prompt caching across providers, and vendor-specific clients beyond OpenAI + a thin Anthropic shim.

## Components

| Component | Responsibility | Runs |
| --- | --- | --- |
| **Front door** | OpenAI routes, streaming, auth, request limits | per request |
| **Normalizer** | Detect requirements (tools, images, JSON schema, context size), estimate tokens, normalize tool/reasoning shapes | per request |
| **Catalog** | Live set of endpoints with price, caps, limits; diffs on sync | sync loop |
| **Admission** | One-time evidence run before a new model joins the pool; observed caps override advertised | event |
| **Router** | Eligibility filter → score → stickiness → hedge plan | per request |
| **State store** | Breakers, quota ledger, latency EWMA, evidence, request metadata | async |
| **Adapters** | Per-provider auth, headers, model listing, error mapping | per request |
| **Admin** | Health, decisions, catalog, metrics, dashboard | on demand |

## Request lifecycle

```
1  auth + parse            reject unknown model IDs, oversize bodies
2  normalize               required caps, est_tokens, max_tokens clamp
3  sticky?                 session key seen recently → pin that endpoint
4  eligible                free ∧ breaker-closed ∧ quota>0 ∧ caps ⊇ required ∧ ctx ≥ est+max
5  score + plan            ranked list; decide whether the top 2 are close enough to hedge
6  dispatch                stream to client; keep an abort handle per arm
7  first token              settle: cancel losing arms, record latency
8  stream                  pure passthrough; usage captured from the final chunk
9  observe                 breaker update, EWMA update, ledger reconcile, decision record
```

Steps 3–5 do no I/O. The state store is written *after* the response settles.

## Failure semantics

The single most important rule: **a request can be retried or hedged only before the first byte is sent to the client.**

| Phase | Failure | Action |
| --- | --- | --- |
| eligible set empty | nothing matches | degradation ladder (see ROUTING) → `503` + `Retry-After` |
| connect / headers | timeout, 5xx, 429 | next candidate, max 3 attempts, still zero tokens emitted |
| hedging window | no first token by deadline | start arm 2, first byte wins, abort the loser |
| after first token | upstream stream error | **never retry.** Emit an SSE `error` event with `freelane.partial=true` and stop. Mark breaker. |
| after first token, client opted in | `X-FreeLane-Retry: safe` on an idempotent, tool-free request | may restart once |
| tool arguments | truncated / invalid JSON | one repair pass on the same model, then fail that tool call |

A truncated stream is not a routing failure. Silently restarting it would duplicate output, corrupt tool-call state, and double-bill the quota.

## Quota ledger

Free quotas are undocumented and shift. So the ledger is an *estimate with a confidence*, never a source of truth:

```
quota_windows(provider, kind, window_start, limit, used, confidence, reset_at)
  kind: rpm | rpd | monthly | credits
```

- Optimistically `used += 1` when a request is dispatched, so concurrent requests cannot all believe the last slot is free.
- Reconcile from response headers when the provider exposes them (`Retry-After`, `X-RateLimit-*`).
- `429` sets `exhausted_until = now + Retry-After`, which is stronger than any estimate.
- Windows persist in SQLite, so a restart does not hand back quota that is already spent.
- `confidence` drops with age; a low-confidence window is still used for ordering, but not for the "low headroom" gates that suppress probing and hedging.

Providers that publish nothing are modelled with conservative defaults and learned from 429s. When the ledger is wrong, it is wrong by being too cautious, which costs latency, not money.

## Catalog sync and churn

Every 15 minutes, fetch each provider's model list (cheap, no tokens). Diff against the previous snapshot:

| Change | Effect |
| --- | --- |
| new free model | queued for admission; joins the pool on pass |
| model became paid | evicted immediately, in-flight streams finish |
| model removed | evicted, breaker reset |
| context or price changed | snapshot updated, evidence invalidated if the version moved |

A sync can also be forced when the gateway sees a burst of `404 model_not_found` or `402`, because those usually mean the snapshot is stale.

Sync is diff-only and hot-reloads: no restart, no config regeneration. The virtual model IDs never change, which is why nothing downstream needs updating.

## Admission gate

Providers overstate capabilities. A model that advertises tools but emits malformed `tool_calls` will break an agent loop in a way that looks like a user error.

Before a model is routable it runs four tiny probes, once per model version, cost of a few hundred tokens:

| Probe | Passes when |
| --- | --- |
| smoke | non-empty completion, HTTP 200 |
| tools | returns a well-formed `tool_calls` for a trivial `get_time` schema |
| json | returns valid JSON under `response_format: json_schema` |
| context | accepts a prompt near its advertised window (only if advertised ≥ 32k) |

Results are stored as `model_evidence` with a date and model version. **Observed caps override advertised caps** for routing. Failed probes keep the model out of the pool; a model that passes `smoke` but fails `tools` is still usable for `auto-fast`, just never for `auto`.

Admission is quota-aware: at most a few probes per hour per provider, skipped when headroom is low.

## Storage

SQLite in WAL mode at `~/Library/Application Support/freelane/freelane.db`.

| Table | Contents | Retention |
| --- | --- | --- |
| `endpoints` | latest catalog snapshot | current |
| `health` | sliding outcomes per endpoint | 24 h |
| `quota_windows` | ledger | current |
| `model_evidence` | admission results | per model version |
| `requests` | metadata only: endpoint, tokens, latency, outcome | 7 days |

Prompts and completions are **not** stored by default. Body logging is opt-in and redacted.

## Configuration

`freelane.toml`, overridden by `FREELANE_*` env vars, then flags. Secrets are references, never literals:

```toml
[server]
port = 8787
bind = "127.0.0.1"

[router]
hedge_after_ms = 900          # no first token → start the second arm
max_attempts = 3
sticky_ttl_minutes = 30
prefer = ["tools", "quality", "headroom"]

[providers.openrouter]
key = "keychain:freelane/openrouter"
free_only = true

[providers.copilot]
key = "keychain:freelane/copilot"

[providers.apple]
enabled = true
max_context = 3800            # leave room for the completion

[quality.tiers]
# curated, versioned in git: family → 0.0–1.0
```

## Security

- Binds `127.0.0.1` only; no `0.0.0.0` option without an explicit flag and a warning.
- One bearer key for local clients (`Authorization: Bearer $FREELANE_KEY`), compared in constant time.
- Provider credentials from the macOS Keychain via `keychain:` refs, or env. Never written to config, logs, or the database.
- No prompt/completion logging by default. `X-FreeLane-Log: body` is per-request and still redacted.
- The admin surface (`/_system/*`) requires the same key and is never proxied upstream.

## Observability

| Endpoint | Purpose |
| --- | --- |
| `GET /_system/health` | per-endpoint breaker state, headroom, last error |
| `GET /_system/catalog` | current pool with observed caps and tier |
| `GET /_system/decisions?limit=50` | last N routing decisions with scores |
| `GET /metrics` | Prometheus: requests, fallbacks, hedge wins, 429s, TTFT |

Plus a static dashboard at `/` — one page, no build step: pool table, breakers, quota bars, live decision feed.

## Performance budget

| Stage | Budget |
| --- | --- |
| auth + parse | < 1 ms |
| normalize + estimate | < 2 ms |
| route (in-memory) | < 0.5 ms p99 |
| proxy overhead, total | < 15 ms p95 |
| memory | < 80 MB steady |

Upstream time-to-first-token dominates everything and is not ours to fix — which is exactly why hedging exists.
