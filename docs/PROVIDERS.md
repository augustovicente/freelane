# Providers

A provider is configuration. Presets are that configuration, pre-filled. Nothing above this layer knows a vendor's name, which is what makes "works with your setup" true instead of a slogan.

## The three declarative axes

### Transport

OpenAI-compatible HTTP only: `POST {base_url}/chat/completions` and `GET {base_url}/models`. That single protocol is spoken by every hosted and local option worth having, so the router stays vendor-neutral by construction.

### Auth

```toml
auth = { type = "none" }
auth = { type = "bearer", key = "keychain:lanemux/openrouter" }
auth = { type = "bearer", key = "env:GROQ_API_KEY" }
auth = { type = "header", headers = { "X-Api-Key" = "keychain:lanemux/acme" } }
auth = { type = "github_copilot", token = "gh:cli" }
```

`key` must be a reference — `keychain:`, `env:`, or `gh:` (read `gh auth token` at startup). A literal secret in the config is rejected with an error that tells the user to run `lanemux providers add`, because a config file ends up in dotfiles repos.

`github_copilot` is the only strategy with real logic: exchange the GitHub token for a short-lived Copilot token, refresh it in the background, attach the required identity headers.

### Free rule

Every provider defines "free" differently, so it is data:

| `kind` | Meaning |
| --- | --- |
| `pricing_zero` | `/models` reports `pricing.prompt == 0 && pricing.completion == 0` (OpenRouter, and anything that adopts its shape) |
| `id_suffix` | free models carry a suffix, e.g. `value = ":free"` |
| `allow` | explicit list of model IDs |
| `all` | everything is free (local runtimes) |
| `none` | never free — the provider is excluded unless `--allow-paid` |

`pricing_zero` is the most robust because it survives renaming, and it is why the catalog is re-synced rather than cached forever: a model that moves from `$0` to `$0.20/M` is evicted on the next sync with no human involved.

## Presets

| Preset | Base URL | Auth | Free rule | Notes |
| --- | --- | --- | --- | --- |
| `openrouter` | `https://openrouter.ai/api/v1` | bearer | `pricing_zero` | widest free pool; `/models` is public so sync costs nothing |
| `opencode` | `https://opencode.ai/zen/v1` | bearer | `pricing_zero` | promotions rotate out without notice |
| `opencode-go` | `https://opencode.ai/zen/v1` | bearer | `pricing_zero` | plan windows; verify base URL in M0 |
| `copilot` | `https://api.githubcopilot.com` | `github_copilot` | `allow` | monthly allowance; token lifetime ~30 min |
| `apple` | `stdio://lanemux-apple` | none | `all` | on-device, ~4k context, last resort |
| `groq` | `https://api.groq.com/openai/v1` | bearer | `pricing_zero` | very fast; free tier is per-model |
| `cerebras` | `https://api.cerebras.ai/v1` | bearer | `pricing_zero` | fast |
| `together` | `https://api.together.xyz/v1` | bearer | `allow` | free list is explicit |
| `mistral` | `https://api.mistral.ai/v1` | bearer | `allow` | |
| `deepseek` | `https://api.deepseek.com/v1` | bearer | `allow` | |
| `gemini` | generativelanguage OpenAI-compatible path | bearer | `pricing_zero` | |
| `ollama` | `http://127.0.0.1:11434/v1` | none | `all` | auto-detected |
| `lmstudio` | `http://127.0.0.1:1234/v1` | none | `all` | auto-detected |
| `vllm` | `http://127.0.0.1:8000/v1` | none | `all` | auto-detected |
| `llamacpp` | `http://127.0.0.1:8080/v1` | none | `all` | auto-detected |

Exact URLs, header sets and subtle quirks are verified in milestone M0 and recorded in the preset file next to the value. Anything not listed is still supported:

```toml
[providers.myllm]
base_url = "http://localhost:8081/v1"
auth = { type = "none" }
free = { kind = "all" }
```

## Per-provider notes

### OpenRouter

Free detection should trust `pricing`, not the `:free` name — they normally agree, and when they do not, price wins. `supported_parameters` is a useful hint (`tools`, `structured_outputs`) but admission still verifies. Two limits apply at once (per-minute and per-day), so the ledger needs both windows. Highest churn of any provider: this is the one that most justifies frequent sync.

### Field notes from a live catalog (2026-12-07)

Pulled from OpenRouter's public `/models`, which needs no key — this is the shape `list_models()` has to handle:

| Measure | Value |
| --- | --- |
| models listed | 464 |
| `pricing.prompt == 0 && pricing.completion == 0` | 15 |
| …that output only text | 13 |
| …with `tools` in `supported_parameters` | 13 |
| …with ≥ 64k context | 15 |

Three things this settled:

- **The free pool is thin.** 15 of 464 models, on the provider with the widest free selection. One provider is not a pool; cross-provider failover is the product, not a nicety.
- **Price is not enough.** Two of the 15 are text-to-audio generators. Eligibility must check `output_modalities`.
- **`pricing_zero` beats name matching.** One free ID is `~recursive/flint-latest:free`, a variant alias that an `id_suffix` rule would have to special-case. Price is the honest signal, which is why it is the default.

Also worth knowing: `openrouter/free` is itself a router over OpenRouter's free models. It is a legitimate last remote candidate — but it hides which model answered, so it scores low on affinity and never qualifies for `auto-long` or `auto-vision`.

### OpenCode / OpenCode Go

Free models are promotional, not a tier. A `402` means "this model is no longer free", which is an eviction signal — mark it paid, refresh the catalog, never retry. No published quota, so conservative seeds and `429` learning.

### GitHub Copilot

The awkward one, and the most valuable, because free-tier Copilot includes strong models.

- The GitHub OAuth token is not the API credential: it is exchanged for a short-lived Copilot token, which must be refreshed proactively. A stale token surfaces as a `401` mid-stream — the worst moment.
- Requests need Copilot identity headers (integration id, editor version). Without them responses are rejected or subtly wrong.
- Free tier is a monthly *allowance*, not a rate limit: it runs out and stays out until reset. Model it as a `monthly` window with a long breaker cooldown.
- **Licensing:** Copilot Free is for individual interactive use in a supported client. Serving other apps from it is the user's judgement call; the project keeps one account, surfaces the allowance, and never retries into a `403`.

### Apple Intelligence

Not HTTP, so it needs a bridge: a small Swift executable over `FoundationModels`, speaking `/v1/chat/completions` on stdio, supervised by the gateway.

| Constraint | Value | Consequence |
| --- | --- | --- |
| context | ~4,096 tokens | only short tasks |
| vision | none | never `auto-vision` |
| tools | assume unsupported until probed | never `auto`, never mid-loop |
| concurrency | serialized | semaphore of 1, short queue timeout |
| availability | can be off or still downloading | must report *down*, never error-loop |

`SystemLanguageModel.availability` drives `/health`. This is the floor of the degradation ladder, and it is a real floor: a short daily-task prompt still works on the 28th of the month when every account is exhausted.

### Local runtimes

Free by definition, zero latency overhead, no quota. Their value is that they make the product usable offline and make the "agnostic" claim honest. They are auto-detected on the standard ports during `init`; if none is running, nothing is lost.

## M0 verification checklist

Run these against real APIs before writing the preset file. Every answer goes into a comment next to the preset value.

- [ ] **OpenRouter** — `/models` unauthenticated; free rule holds on 3 known-free models; capture a real `429` and its headers; confirm `tools` + `response_format` on a free model; measure TTFT over 10 requests to calibrate `hedge_after_ms`.
- [ ] **OpenCode / Go** — list models, identify the current free set, confirm the error code when a promo model becomes paid, confirm whether Go shares Zen's base URL and headers, identify window reset semantics.
- [ ] **Copilot** — complete the token exchange manually, capture required headers, confirm `/models` and whether entitlement filters it, time the token lifetime, capture the exhaustion error and reset header.
- [ ] **Apple** — a 30-line Swift harness: availability, one completion, one stream, behaviour at 3.5k/4k/4.5k input tokens, and whether a tool-calling API exists in this SDK.
- [ ] **Groq / Cerebras / Together** — confirm the free rule and capture their `429` shape.
- [ ] **All** — record the exact error body for 401/402/404/429/5xx so `map_error()` has one table instead of fifteen.

## Provider trait

```rust
trait Provider: Send + Sync {
    fn id(&self) -> &str;
    async fn list_models(&self) -> Result<Vec<UpstreamModel>>;
    async fn chat(&self, req: ChatRequest) -> Result<ChatStream>;
    fn map_error(&self, status: StatusCode, body: &str) -> UpstreamError;
}

enum UpstreamError { RateLimit { retry_after: Option<Duration> }, Auth, Quota, NotFound, Server, Network }
```

Cancellation is drop-based: the response stream owns the `reqwest` response, so dropping it closes the upstream request. No separate cancellation token is needed (`reqwest` cancels on drop).

Six failure kinds, fifteen providers. That asymmetry is the whole point of the boundary.
