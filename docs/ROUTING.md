# Routing

## The question being answered

Not "which model is best" — that is unanswerable in general and meaningless here. The real question is:

> Given this exact request, which endpoint can serve it *right now*, for free, with the least risk of failing or producing garbage?

Three facts shape the whole design:

1. **"Best" is per-request.** A 400k-token document and a one-line classification do not want the same model. A tool loop wants strict schema adherence, not prose quality.
2. **Capability and health are different things.** Quality is a property of the *model family* (stable, curated, in git). Reliability, latency and quota are properties of the *endpoint* (volatile, learned). Mixing them into one number makes routing impossible to reason about.
3. **Agent loops are stateful.** Switching models between steps of a tool loop breaks more than it fixes. Stickiness beats per-request optimality.

## 1. Eligibility (hard filter)

```ts
eligible = endpoints.filter(e =>
  e.pricing.in === 0 && e.pricing.out === 0          // free, by construction
  && breaker(e).state !== 'open'
  && ledger(e).remaining > 0
  && caps(e) ⊇ req.required                          // tools, vision, json_schema
  && e.context >= req.estTokens + req.maxTokens
  && e.output_modalities.contains(Text)              // never route chat to an audio model
  && req.input_modalities ⊆ e.input_modalities
)
```

The modality line is not theoretical. Of the 15 zero-priced models in OpenRouter's catalog on 2026-12-07, two are text-to-audio generators with `pricing: 0`. A free filter alone would happily send a chat completion to one of them and get a truncated audio payload back.

Note what is *not* here: price ranking, "cheapest wins", any notion of credits. Free is binary. If `eligible` is empty the request does not proceed to scoring — it proceeds to the degradation ladder.

Token estimation without per-model tokenizers: `estTokens = chars / 3.6` clamped by a 10% safety margin, calibrated per provider family from reported `usage.prompt_tokens` once enough samples exist. Cheap, and errs upward.

## 2. Scoring

```
score = 0.40 · quality[tier]
      + 0.20 · reliability          // 1 − EWMA(error)
      + 0.15 · latency              // exp(−EWMA(ttft_ms) / 2000)
      + 0.15 · headroom             // min(1, remaining / soft_cap)
      + 0.10 · affinity             // same endpoint as the session, or last success
```

Tie-break, in order: sooner quota reset (spend the window that refills first), then fewer recent switches, then alphabetical (deterministic output is a debugging feature).

Two deliberate choices:

- **Quality is weighted highest but cannot win alone.** At 0.40, a tier-5 model with a broken breaker or no quota still loses to a tier-3 model with headroom. Availability is a large part of what "best" means here.
- **Headroom is capped at `soft_cap`, not the real limit.** You do not want the router to burn the last 10% of a daily window on a trivial task at 09:00 and then have nothing left for the hard request at 17:00.

Quality tiers are a small curated table, versioned in git, one row per model family:

| tier | score | character |
| --- | --- | --- |
| flagship | 0.90–1.00 | frontier-class reasoning and tool use |
| strong | 0.75–0.89 | solid general/coding, occasional slips |
| mid | 0.55–0.74 | fine for extraction, chat, simple loops |
| small | 0.30–0.54 | classification, short rewrites |
| tiny | 0.00–0.29 | last resort for short completions |

A family is scored once by hand when it appears; admission tests then validate that the *endpoint* behaves like its family. This is boring on purpose — a learned quality model would flip-flop with catalog churn and be impossible to debug at 2 a.m.

## 3. Session stickiness

Before scoring, the router looks for an existing pin:

| Priority | Session key |
| --- | --- |
| 1 | `X-Session-Id` request header, if the client sends one |
| 2 | `sha256(system prompt ‖ first user message)` — stable across turns of the same conversation |
| 3 | none → stateless routing |

A pin holds for `sticky_ttl_minutes` (default 30) and is refreshed on each successful turn. It survives model failure only if the failure happens before the first token; otherwise the loop keeps its model and the client decides.

Stickiness is also what makes tool loops safe: the assistant messages carrying `tool_calls` were produced by one model, and its schema expectations should not change mid-loop.

## 4. Hedging

Only the **pre-first-token** window is hedged, because that is the only window where a duplicate is invisible.

| Condition | Value |
| --- | --- |
| top-2 eligible | both score ≥ 0.8 × best |
| arm 2 starts | no first token after `hedge_after_ms` (900 ms default) |
| arms | max 2 |
| headroom gate | both > 50% of `soft_cap` — do not race when quota is scarce |
| on settle | first byte wins, loser aborted via `AbortController` |
| accounting | both dispatches count against the ledger |

Hedging is the single biggest perceived-latency win, and the single easiest way to waste quota. Hence the headroom gate: it degrades gracefully to plain retry-on-failure when quota is tight.

## 5. Degradation ladder

When nothing is eligible, relax in this order, annotating the response each time:

| Step | Relaxation | Header |
| --- | --- | --- |
| 1 | full match | — |
| 2 | drop `vision` (text-only answer, explain) | `X-FreeLane-Degraded: vision` |
| 3 | drop `tools` — **only if** no `tool_calls`/`tool` messages in history | `X-FreeLane-Degraded: tools` |
| 4 | Apple Intelligence, if text-only and `estTokens + max < 3800` | `X-FreeLane-Degraded: on-device` |
| 5 | `503` with `Retry-After` = soonest quota reset, and a body listing every excluded endpoint and why | — |

Step 3 is deliberately conditional. Dropping tools in the middle of a tool loop produces a model that talks about calling a function instead of calling it — the worst possible failure mode, because it looks like success.

Step 4 is the promised "always up" floor, and it is honest about its limits: ~4k context, no images, tools only if the on-device model is verified to support them. For a coding agent it will almost never qualify; for a short daily task at the end of the month it is exactly right.

## 6. Circuit breaker

Per endpoint, sliding window of the last 20 outcomes.

| Trigger | Cooldown |
| --- | --- |
| error rate > 50% with ≥ 5 samples | open 30 s |
| `429` | `Retry-After`, minimum 30 s |
| `401 / 402 / 403` | open 10 min — credential or entitlement, do not retry-loop |
| repeated malformed tool arguments | open 5 min for `tools` requests only |
| half-open trial succeeds | close, reset window |

`401/402/403` are treated as long outages because they are never transient: a revoked key or exhausted monthly allowance will not fix itself in 30 seconds, and hammering it is both useless and rude to the provider.

## Worked example

Request: agent turn, 3 tools, 42k estimated tokens, `auto`.

```
eligible (free, closed breaker, quota left, tools, ctx ≥ 42k+4k)
  openrouter/glm-4.6:free     tier .88  rel .97  lat .71  hd .80  aff .10 → .352+.194+.107+.120+.010 = .783
  zen/kimi-k2:free            tier .84  rel .99  lat .64  hd .55  aff .00 → .336+.198+.096+.083+.000 = .713
  go/qwen3-coder:free         tier .80  rel .90  lat .86  hd .30  aff .00 → .320+.180+.129+.045+.000 = .674
  copilot/gpt-4.1 (free tier) tier .82  rel .95  lat .55  hd .95  aff .00 → .328+.190+.083+.143+.000 = .744

rank: glm .783 · copilot .744 · kimi .713 · qwen .674
hedge? top-2 within 0.8×best (.626) → yes, and both have headroom
dispatch glm; no token by 900 ms → start copilot; copilot emits first → abort glm
response header: endpoint=copilot/gpt-4.1 score=.744 why=hedge-win,quality,headroom
```

Both dispatches are charged to their ledgers. The next identical session pins Copilot, so the hedge cost is paid once per conversation, not once per turn.

## What routing deliberately does not do

- **No learned quality ranking.** Reliability is learned; taste is curated.
- **No cross-provider prompt caching.** It would require rewriting prompts per provider and would break stickiness.
- **No mid-stream migration.** Never. See DESIGN § Failure semantics.
- **No paid escape hatch.** Not even under `FREELANE_ALLOW_PAID`. That switch is the whole product failing.
