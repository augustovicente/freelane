# Routing

## The question being answered

Not "which model is best" — that is unanswerable in general. The real question is:

> Given this request, this mode, and the state of every provider right now, what should serve it?

Four facts shape the design:

1. **"Best" is relative to a mode.** `free` wants the best that is free. `low` wants the cheapest that is still good enough. `best` wants the best, full stop. Same request, three different correct answers.
2. **Capability and health are different things.** Quality is a property of the *model family* (stable, curated, in git). Reliability, latency, quota and spend are properties of the *endpoint* (volatile, learned).
3. **Agent loops are stateful.** Switching models between steps of a tool loop breaks more than it fixes. Stickiness beats per-request optimality.
4. **Cost is a dimension, not a filter bolted on.** It enters eligibility (ceiling, budget) *and* the objective (ranking). Conflating the two produces either silent overspend or needless cheapness.

## 1. Mode resolution

```
model "low"            → mode=low,  class=auto
model "free-smart"     → mode=free, class=smart
model "auto"           → mode=<default>, class=auto
model "groq/llama-3.3" → pin: no mode, no routing
header X-Lanemux-Mode  → overrides the mode, keeps the class
```

A mode is a policy:

```toml
[modes.low]
label            = "Low cost"
max_price        = { input = 0.50, output = 1.50 }   # USD per Mtok
max_request_cost = 0.02                              # worst case, USD
monthly_budget   = 10.0
min_quality      = 0.55
objective        = "cost"                            # quality | cost | value
on_budget_end    = "degrade"                          # degrade | fail
```

`min_quality` is what separates "cheap" from "false economy". A $0.10/Mtok model that cannot emit a valid tool call costs more than a $0.30 one that can.

## 2. Eligibility (hard filter)

```rust
eligible = endpoints.filter(|e|
    e.up
    && e.output_modalities.contains(Text)
    && req.input_modalities ⊆ e.input_modalities
    && e.caps ⊇ req.required                       // tools, vision, json_schema
    && e.context >= req.est_tokens + req.max_tokens
    && e.price_known                               // no price, no ceiling
    && e.price <= mode.max_price                   // per-direction
    && worst_case_cost(e, req) <= mode.max_request_cost
    && mode.budget_remaining >= worst_case_cost(e, req)
)
```

Admission evidence adds one more rule: a model that is **unproven** (never probed, or the probe was inconclusive with a 429/402/5xx/network error) is still eligible, but carries a confidence penalty and always ranks below a proven model. Only a definitive failure removes a capability or the model.

Three of those lines are the whole cost story:

- **`price_known`.** A model with no price from the provider, models.dev, or config is excluded from any capped mode. You cannot promise a ceiling on an unknown number. It stays eligible in `best`.
- **`worst_case_cost`.** `est_in × price_in + max_tokens × price_out`. Ranking on the *expected* cost is fine, but admission must use the worst case, or one long completion blows the monthly budget.
- **`budget_remaining`.** Checked before dispatch, not after. The ledger is optimistic, so concurrent requests cannot all take the last cent.

Note the modality line — it is not theoretical. Two of the fifteen zero-priced models on OpenRouter are text-to-audio generators. Price alone would route a chat completion into one.

## 3. Objectives

Eligibility leaves a set. The mode decides how to rank it:

```
health    = 0.40·reliability + 0.30·latency + 0.30·headroom          (0..1)
cost_score = 1 − min(1, expected_cost / mode.max_request_cost)      (0..1)

quality : score = 0.55·quality    + 0.35·health + 0.10·affinity
cost    : score = 0.55·cost_score + 0.35·health + 0.10·affinity
value   : score = 0.55·√(quality·cost_score) + 0.35·health + 0.10·affinity
```

- `free` mode has `max_request_cost = 0`, so every candidate scores `cost_score = 1` and the objective collapses to `quality` — "best free model", expressed as a special case rather than a separate code path.
- `cost` never trades below the floor: candidates under `min_quality` were already removed by eligibility. Among what remains, cheapest wins unless it is visibly unreliable.
- `value` is the interesting one: it prefers a $0.30 model at quality 0.85 over a $0.05 model at 0.56, which is usually what people mean by "low cost".

The three health terms are measured, never curated:

```
reliability = 1 − error rate over the breaker's last 20 outcomes
latency     = 1 / (1 + EWMA first-token ms / 1000)      // 1 s TTFT scores 0.5
headroom    = min remaining/limit across the provider's quota windows, or 1 when nothing is metered
```

Ties break on: cheaper, then more headroom, then fewer recent switches (last 5 minutes), then id. Scores within 1e-12 count as tied, so deterministic output is a debugging feature rather than a float accident.

### Quality table

Quality is a property of the model **family**, shipped with the code and overridable in `[quality]`:

| Family | Score | | Family | Score |
| --- | --- | --- | --- | --- |
| claude | 0.93 | | deepseek | 0.84 |
| gpt | 0.92 | | qwen | 0.80 |
| gemini | 0.91 | | llama | 0.78 |
| glm | 0.88 | | nemotron | 0.76 |
| kimi | 0.87 | | mistral | 0.75 |
| grok | 0.86 | | gemma | 0.72 |

An unknown family scores `quality.default` (0.55) and logs one warning per family. Quality never moves with traffic; reliability, latency and headroom do. `mistral` also covers `mixtral`/`codestral`, and `gpt` covers the `o1`/`o3`/`o4` families.

## 4. Session stickiness

| Priority | Session key |
| --- | --- |
| 1 | `X-Session-Id` header, if the client sends one |
| 2 | `sha256(system prompt ‖ first user message)` |
| 3 | none → stateless routing |

A pin holds for `sticky_ttl_minutes` (default 30) and refreshes on success. It survives failure only if the failure happened before the first token; otherwise the loop keeps its model and the client decides. The in-memory cache is bounded at 4,096 sessions (LRU), and the derived key is `sha256(system prompt ‖ first user message)` so it is stable across processes without storing either string.

Stickiness also bounds cost: without it, every turn of a conversation could land on a different model at a different price, and no budget forecast survives that.

## 5. Hedging

Only the **pre-first-token** window is hedged, because that is the only window where a duplicate is invisible.

| Condition | Value |
| --- | --- |
| arms | max 2 |
| arm 2 starts | no first token after `hedge_after_ms` (900 ms) |
| closeness | both scores ≥ 0.8 × best |
| headroom gate | both > 50% of their quota window |
| **cost gate** | both free, **or** duplicate worst-case ≤ 20% of remaining mode budget |
| on settle | first byte wins, loser aborted via `AbortController` |

The cost gate is what keeps hedging from becoming a money leak. Racing two paid models on every slow request could triple a bill without a single visible symptom — so paid arms race only when the budget can absorb the duplicate, and `free` arms race freely because the duplicate costs nothing.

Hedging applies to streamed requests. A non-streaming upstream has no observable pre-first-token window — `provider.chat` settles only when the whole body is available — so racing there would duplicate work with nothing to win. Both dispatched arms take quota at dispatch; the loser is aborted and its request is logged as `hedge_lost`.

## 6. Degradation

When the ideal is unavailable, relax in order, and say so:

| Step | Relaxation | Header |
| --- | --- | --- |
| 1 | exact mode and class | — |
| 2 | drop `vision`, answer in text | `degraded=vision` |
| 3 | drop `tools` — **only if** the request did not ask for them and no `tool_calls`/`tool` messages are in history | `degraded=tools` |
| 4 | mode budget exhausted → next cheaper mode | `mode=low->free degraded=budget` |
| 5 | on-device, if text-only and it fits ~3.8k | `degraded=on-device` |
| 6 | `503` + `Retry-After` = soonest quota reset, body listing every excluded endpoint and why | — |

Step 3 is conditional on purpose. Dropping tools mid-loop produces a model that *talks about* calling a function instead of calling it — the worst failure mode, because it looks like success. The same rule applies to step 5: an on-device model is skipped when the history contains tool calls or tool results.

An already-exhausted mode budget is detected before scoring and jumps to step 4. Otherwise `low` would happily serve a zero-priced endpoint under the exhausted `low` policy and never emit `degraded=budget`, hiding the fact that the budget is gone. On-device is skipped entirely when no `apple` provider is configured or its bridge `/health` is unavailable; it is never faked. Step 5 now dispatches to the HTTP bridge at `http://127.0.0.1:8790/v1`, not a `503`.

Step 4 is the reason modes are worth having: a script on `low` in the last week of the month gets slower and cheaper instead of failing, and the header tells it why.

## 7. Circuit breaker

Per endpoint, sliding window of the last 20 outcomes.

| Trigger | Cooldown |
| --- | --- |
| error rate > 50% with ≥ 5 samples | open 30 s |
| `429` | `Retry-After`, min 30 s |
| `402` | 15 min — out of credit, and retrying spends nothing but annoys everyone |
| `401 / 403` | 10 min — credential or entitlement, never transient |
| monthly allowance (`quota_snapshots.chat`) | until `quota_reset_date`, learned as a `monthly` window — Copilot Free is not a rate limit |
| repeated malformed tool arguments | open 5 min for `tools` requests only (M3b: detection needs the admission tool probes) |
| half-open trial succeeds | close, reset window |

`401/402/403` get long cooldowns because they never fix themselves in 30 seconds, and hammering a dead key is both useless and rude to the provider.

## Worked example — `low`

Request: agent turn, 3 tools, 42k estimated input, `max_tokens` 4096, budget has $6.40 left.

```
mode low: max_price {in 0.50, out 1.50}/Mtok, max_request_cost 0.02, floor 0.55

worst_case = 42k·p_in + 4096·p_out
  groq/llama-3.3-70b      p .59/1.79  worst .0103  q .78  → admitted
  cerebras/qwen-3-32b     p .40/0.80  worst .0069  q .80  → admitted
  openrouter/mistral-small p .20/0.60 worst .0045  q .75  → admitted
  openrouter/llama-4-scout p .08/0.30 worst .0033  q .49  → REJECTED, under floor

health: groq .93 · cerebras .88 · openrouter .71
cost_score vs 0.02: .485 · .655 · .775

score (objective=cost):
  cerebras  .55·.655 + .35·.88 + .10·0 = .668
  openrouter .55·.775 + .35·.71 + .10·0 = .675
  groq      .55·.485 + .35·.93 + .10·0 = .592

rank: openrouter .675 · cerebras .668 · groq .592
hedge? top two within .8×best and duplicate cost .0113 < 20% of 6.40 → yes
dispatch openrouter; first token in 700ms → settle
header: X-Lanemux-Decision: openrouter/mistral-small mode=low score=0.675 why=cost,headroom
```

Note what happened: the cheapest model was rejected for being below the quality floor, and the winner was *not* the cheapest survivor. That is the whole design in one example.

## What routing deliberately does not do

- **No learned quality ranking.** Reliability and latency are learned; taste is curated.
- **No cross-provider prompt caching.** It requires rewriting prompts per provider and breaks stickiness.
- **No mid-stream migration.** Never. See DESIGN § Failure semantics.
- **No silent mode escalation.** A request never moves from `free` to a paid mode because a free model was slow. Cost changes only downward, and only with a header saying so.
