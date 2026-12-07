# freelane

**One local endpoint. Every free model you already have. Always the best one that is actually up.**

`freelane` is a local, OpenAI-compatible gateway that routes each request to the best *currently working, currently free* model across several providers — OpenRouter, OpenCode Zen, OpenCode Go, GitHub Copilot and Apple Intelligence on-device — with automatic failover, rate-limit awareness and a hard guarantee that it never spends money.

> **Status:** design phase. The plan, routing rules and provider research live in [`docs/`](docs/). No implementation yet.

## Why

You already pay for several things that each include free models. Individually they are all unreliable: each has undocumented rate limits, models get promoted to free and demoted again without notice, and any one of them can start returning `429` or `402` mid-task. Today every app that wants a free model has to be configured by hand, and when a model dies you fix it by hand.

`freelane` turns that pile of free tiers into a single stable endpoint:

- **Always free** — a hard filter, not a preference. A request either runs on a zero-price model or fails loudly. It never silently bills you.
- **Always up** — circuit breakers, hedged first-token races, and Apple Intelligence on-device as the last resort.
- **Always the best available** — per-task capability tiers, not one global "best", plus observed (not advertised) tool support.
- **Self-updating** — the free catalog is re-synced every few minutes; new free models are admitted, dead ones are evicted, with no config edit and no restart.
- **Fast** — the routing decision is made in memory in well under a millisecond. It never adds a network hop or a disk read to the hot path.

## How it works

```
  Orca / OpenCode        your daily-task scripts        anything OpenAI-shaped
        │                          │                            │
        └──────────────────────────┼────────────────────────────┘
                                   │   http://127.0.0.1:8787/v1
                        ┌──────────▼───────────┐
                        │       freelane       │
                        │ ┌──────────────────┐ │
                        │ │    front door    │ │  /v1/chat/completions · /v1/models · /v1/responses
                        │ ├──────────────────┤ │
                        │ │   normalizer     │ │  tools · reasoning · token estimate · capability requirements
                        │ ├──────────────────┤ │
                        │ │     router       │ │  eligibility → score → stickiness → hedge
                        │ ├──────────────────┤ │
                        │ │   state store    │ │  breakers · quota ledger · EWMA latency  (SQLite, async)
                        │ └──────────────────┘ │
                        └───┬────────┬─────────┘
              ┌─────────────┘        └──────────────┐
     ┌────────▼────────┐   ┌───────────────┐  ┌────▼─────────────┐
     │   OpenRouter    │   │ OpenCode Zen  │  │  GitHub Copilot  │
     │   (:free only)  │   │  / Go (free)  │  │    (free tier)   │
     └─────────────────┘   └───────────────┘  └──────────────────┘
                        ┌──────────────────────┐
                        │  Apple Intelligence  │  on-device, last resort
                        │  (Foundation Models) │
                        └──────────────────────┘

  background: catalog sync every 15 min · admission tests for new models ·
              health sweep every 60 s · quota ledger reconciliation
```

## What your apps see

The model IDs are **stable forever**. Routing changes underneath them, so nothing you configure ever needs to change again.

| Model ID | Use for | Requires |
| --- | --- | --- |
| `auto` | the default for agents and general chat | tool calling, ≥64k context |
| `auto-fast` | short tasks, classification, extraction | — |
| `auto-smart` | hard reasoning, coding, long tool loops | tool calling |
| `auto-long` | big documents, whole-repo context | ≥400k context |
| `auto-vision` | images in the prompt | image input |
| `apple` | pinned to the on-device model | text only, ~4k context |
| `or/<id>` · `zen/<id>` · `go/<id>` · `gh/<id>` | pin one specific upstream model for debugging | — |

Every response carries the decision that produced it:

```
X-FreeLane-Decision: openrouter/glm-4.6:free tier=3 score=0.87 hd=0.71 why=tools,quality,headroom
```

Pinning (`or/<id>`) is explicit-only: it is how you debug, never how you fall back.

## Using it from Orca

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "model": "freelane/auto",
  "providers": {
    "freelane": {
      "name": "FreeLane",
      "env": ["FREELANE_KEY"],
      "package": "@opencode/ai/providers/openai-compatible",
      "settings": { "baseURL": "http://127.0.0.1:8787/v1" },
      "models": {
        "auto":        { "name": "Free · Auto" },
        "auto-fast":   { "name": "Free · Fast" },
        "auto-smart":  { "name": "Free · Smart" },
        "auto-long":   { "name": "Free · Long context" },
        "auto-vision": { "name": "Free · Vision" }
      }
    }
  }
}
```

The same gateway serves any other app that speaks OpenAI, so your daily-task scripts point at `http://127.0.0.1:8787/v1` with `FREELANE_KEY` and get the same routing.

## Non-goals

- Not a proxy for paid models. There is no "allow paid" switch — that is the point.
- Not multi-user and not a hosted service. It binds `127.0.0.1`.
- Not a leaderboard. Quality tiers are a small curated table, deliberately boring and versioned in git.
- Not a way to multiply quotas by adding accounts. One account per provider.

## Fair use

Bring your own accounts. Free tiers — especially Copilot Free and the OpenCode plans — are licensed for individual, interactive use, and routing other apps through them is your responsibility, not something this project can grant. `freelane` keeps one account per provider, keeps quotas visible, and treats `401/402/403` as "stop, do not hammer". It ships no credentials and no account-sharing.

## Docs

- [`docs/DESIGN.md`](docs/DESIGN.md) — components, request lifecycle, failure semantics, storage, config
- [`docs/ROUTING.md`](docs/ROUTING.md) — eligibility, scoring, stickiness, hedging, degradation ladder
- [`docs/PROVIDERS.md`](docs/PROVIDERS.md) — per-provider quirks and the verification checklist
- [`docs/ROADMAP.md`](docs/ROADMAP.md) — milestones and acceptance criteria
- [`docs/DECISIONS.md`](docs/DECISIONS.md) — why a gateway, why Bun, why static tiers

## License

MIT © Augusto Vicente
