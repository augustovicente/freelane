# Providers

Five sources, five different kinds of trouble. Everything below is a *starting hypothesis to be verified in milestone M0* — quotas, promo models and endpoints change constantly, which is exactly why none of it is hardcoded in the router.

## Summary

| Provider | Auth | Free signal | Main failure mode | Role |
| --- | --- | --- | --- | --- |
| OpenRouter | API key | `:free` suffix + zero pricing | daily request cap, 20 rpm | primary pool, widest choice |
| OpenCode Zen | OpenCode API key | promo free models | promos rotate out without notice | primary pool |
| OpenCode Go | OpenCode account | plan-included models | window limits, subscription churn | primary pool |
| GitHub Copilot | GitHub OAuth → short-lived token | free-tier models | monthly chat allowance, token expiry | quality + speed |
| Apple Intelligence | none (on-device) | always | 4k context, no vision, serialized | last resort |

Each adapter implements the same three things: `listModels()`, `chat()`, `mapError()`. Nothing else in the codebase knows a provider exists.

## OpenRouter

- OpenAI-compatible at `https://openrouter.ai/api/v1`; `/models` is public and needs no auth, so catalog sync costs no quota.
- Free detection: `id` ends with `:free` **and** `pricing.prompt == "0"` **and** `pricing.completion == "0"`. Trust the pricing fields, not the name.
- `supported_parameters` gives an honest-enough caps hint (`tools`, `response_format`, `structured_outputs`); admission tests still verify.
- Rate limits are the real constraint: a per-minute window plus a daily cap that depends on lifetime credit. Both arrive as `429` with `Retry-After`; some limits are exposed via `X-RateLimit-*`.
- Optional attribution headers (`HTTP-Referer`, `X-Title`) are polite and cost nothing.
- Catalog churn is highest here — this is the provider that most justifies the 15-minute sync.

## OpenCode Zen

- OpenAI-compatible, bearer auth with an OpenCode API key; model list from the same host.
- Free models are **promotional**, not a tier. They appear and disappear; a model that is free today can start returning `402` tomorrow.
- Treat `402` as an eviction signal, not a retry signal: mark the model paid, drop it from the pool, force a catalog refresh.
- No published quota. Model with a conservative default and let `429` teach the ledger.

## OpenCode Go

- Subscription path via the OpenCode account; same console, separate allowance.
- Quotas are window-based and plan-dependent. Verify whether the endpoint shares a host/path with Zen or is separate — that decision affects nothing above the adapter, which is the point of the boundary.
- Least stable of the four remote sources. Weight its reliability lower initially so the EWMA converges before it gets real traffic.

## GitHub Copilot

The awkward one, and the most valuable when it works, because the free tier includes genuinely strong models.

- Base `https://api.githubcopilot.com`, OpenAI-compatible chat + `/models`.
- GitHub's OAuth token is not the API credential. It is exchanged for a short-lived Copilot token (~30 min) which must be refreshed in the background; a stale token shows up as a `401` mid-stream, i.e. the worst possible moment.
- Requests need Copilot-specific identity headers (integration id, editor version). Without them the endpoint rejects or behaves oddly.
- Free tier is a monthly chat allowance, not a rate limit: it runs out and stays out until reset. That is a `monthly` ledger window with a known-ish reset date, and a long breaker cooldown on exhaustion.
- **Licensing:** Copilot Free is for individual interactive use in a supported client. Serving other apps from it is a judgement call the user makes; the project keeps one account, exposes the quota, and never retries into a `403`.

## Apple Intelligence (on-device)

Not an HTTP provider, so it needs a bridge: a small Swift executable using `FoundationModels` that exposes `/v1/chat/completions` on a local port or over stdio. `freelane` starts and supervises it.

Constraints that must be modelled in the router, not discovered at runtime:

| Constraint | Value | Consequence |
| --- | --- | --- |
| context window | ~4,096 tokens | excluded from anything real; only short tasks |
| vision | none | never `auto-vision` |
| tools | verify — assume unsupported until probed | never `auto`, never mid-loop |
| concurrency | effectively serialized | semaphore of 1, queue with a short timeout |
| streaming | token stream, but coarse | treat TTFT as high in scoring |

Availability is checked with `SystemLanguageModel.availability` (Apple Intelligence can be off, downloading, or unsupported for the device/locale) and surfaced in `/health`. A bridge that is installed but unavailable must look *down*, not *erroring*.

This is the floor of the degradation ladder, and it is a real floor: a short daily-task prompt still succeeds when every account is exhausted on the 28th of the month.

## M0 verification checklist

Run each of these against the real APIs before writing the adapter. Each answer goes into a comment in the adapter and into `docs/PROVIDERS.md`.

- [ ] **OpenRouter** — confirm `/models` unauthenticated; confirm free-detection rule on 3 known-free models; capture a real `429` and its headers; confirm `tools` + `response_format` on a free model.
- [ ] **OpenRouter** — measure TTFT for the top 3 free models over 10 requests; this calibrates `hedge_after_ms`.
- [ ] **Zen** — list models, identify current free set; confirm the error code when a promo model becomes paid (`402`?).
- [ ] **Go** — confirm base URL and whether it needs different headers than Zen; identify the window reset semantics.
- [ ] **Copilot** — complete the token exchange, capture required headers, and confirm `/models`; time the token lifetime; capture the exhaustion error and its reset header.
- [ ] **Copilot** — confirm whether free-tier models are in `/models` or filtered by entitlement.
- [ ] **Apple** — build a 30-line Swift harness: availability, one completion, one stream, token limit behaviour at 3.5k/4k/4.5k input, and whether the tool-calling API exists in this SDK.
- [ ] **All** — record the exact error body shape for 429/402/401/5xx so `mapError()` has one table instead of five.

## Adapter contract

```ts
interface Adapter {
  id: string
  listModels(): Promise<UpstreamModel[]>          // may be cached by the catalog
  chat(req: ChatRequest, signal: AbortSignal): Promise<ChatResponse | ReadableStream>
  mapError(err: unknown): { kind: 'rate_limit' | 'auth' | 'quota' | 'not_found' | 'server' | 'network', retryAfter?: number }
}
```

`mapError` is the whole point of the boundary: the router reasons about six kinds of failure, never about five vendors' JSON.
