# freelane

**Point every app at one local endpoint. It always answers with the best free model that is actually working.**

A local router in a single Rust binary. It speaks OpenAI, understands any OpenAI-compatible provider you add, and answers every request with the strongest *free* model that can serve it right now — with automatic failover, rate-limit awareness, and Apple Intelligence on-device as the floor.

Three things it optimises for, in this order:

1. **No cost.** Free is a filter, not a preference. A request runs on a zero-price model or fails loudly.
2. **No outage.** Breakers, hedged first-token races, and on-device as a last resort.
3. **No config when the world changes.** The free-model catalog is re-synced every few minutes; models are admitted or evicted without touching your config or restarting.

## Install

```bash
brew install augustovicente/tap/freelane
# or
cargo install freelane
# or a release binary
curl -fsSL https://raw.githubusercontent.com/augustovicente/freelane/main/install.sh | sh
```

## Setup

```bash
freelane init
```

That is the whole setup. `freelane init` looks for credentials you already have, verifies them against the live APIs, probes which free models actually work, writes the config, and prints the client snippet. It reuses what it finds rather than asking you to paste keys you already installed:

| It looks at | For |
| --- | --- |
| `OPENROUTER_API_KEY`, `GROQ_API_KEY`, and friends in your environment | any provider you already export a key for |
| your OpenCode / Orca auth store | the OpenCode, Go and Copilot logins you already have |
| `gh auth token` | GitHub Copilot, via token exchange |
| `127.0.0.1:{11434,1234,8000,8080}/v1` | Ollama, LM Studio, vLLM, llama.cpp already running |
| the `freelane-apple` helper | Apple Intelligence on-device |

Then it starts as a background service (launchd on macOS, systemd on Linux) and answers `http://127.0.0.1:8787/v1`. Nothing else to run.

If you would rather drive it by hand:

```bash
freelane doctor              # what is detected, configured, healthy
freelane providers list       # current pool, observed capabilities, quotas
freelane providers add groq   # add a preset interactively
freelane serve                # run in the foreground
```

## Provider-agnostic by design

There is no provider list compiled into the router. A provider is a small block of configuration — a base URL, an auth strategy, and how to recognise a free model. Presets are just those blocks, pre-filled.

```toml
# anything OpenAI-compatible, including your own
[providers.myllm]
base_url = "http://localhost:8081/v1"
auth = { type = "none" }
free = { kind = "all" }
```

```toml
# a provider not in the preset list
[providers.acme]
base_url = "https://llm.acme.example/v1"
auth = { type = "bearer", key = "keychain:freelane/acme" }
free = { kind = "pricing_zero" }
limits = { rpm = 20, rpd = 50 }
```

Presets cover OpenRouter, OpenCode Zen, OpenCode Go, GitHub Copilot, Apple Intelligence, Groq, Cerebras, Together, Mistral, DeepSeek, Gemini (OpenAI-compatible endpoint), Ollama, LM Studio, vLLM and llama.cpp. Anything else is four lines.

Free detection is declarative too, because every provider defines it differently: `pricing_zero` (OpenRouter's `/models` reports zero), `id_suffix:free`, `all` (a local runtime), or an explicit allowlist.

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
| `<provider>/<model>` | pin one upstream model for debugging | — |

Every response says what it was and why:

```
X-FreeLane-Decision: openrouter/glm-4.6:free tier=3 score=0.87 hd=0.71 why=tools,quality,headroom
```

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

`freelane init` writes this for you if it finds an OpenCode config. Any other app that speaks OpenAI points at the same URL with `FREELANE_KEY`.

## How it routes

```
eligible  = free ∧ breaker closed ∧ quota left ∧ capabilities ⊇ required ∧ context ≥ needed
score     = .40·quality + .20·reliability + .15·latency + .15·headroom + .10·affinity
hedge     = if top 2 are close and both have quota, race them to the first token
```

Capabilities are *observed*, not trusted: a model that advertises tool calling but emits malformed arguments never reaches `auto`. Details in [`docs/ROUTING.md`](docs/ROUTING.md).

## Non-goals

- Not a proxy for paid models. Free by default, and spending requires an explicit `--allow-paid` at init.
- Not multi-user and not a hosted service. It binds `127.0.0.1`.
- Not a leaderboard. Quality tiers are a small curated table in git.
- Not a quota multiplier. One account per provider.

## Fair use

Bring your own accounts. Free tiers — especially Copilot Free and the OpenCode plans — are licensed for individual, interactive use, and routing other apps through them is your responsibility. `freelane` keeps one account per provider, surfaces quotas, and treats `401/402/403` as "stop, do not hammer". It ships no credentials.

## Docs

- [`docs/DESIGN.md`](docs/DESIGN.md) — components, request lifecycle, failure semantics, storage
- [`docs/ROUTING.md`](docs/ROUTING.md) — eligibility, scoring, stickiness, hedging, degradation
- [`docs/PROVIDERS.md`](docs/PROVIDERS.md) — the declarative provider model and every preset
- [`docs/SETUP.md`](docs/SETUP.md) — what `init` does, exactly
- [`docs/ROADMAP.md`](docs/ROADMAP.md) — milestones and acceptance criteria
- [`docs/DECISIONS.md`](docs/DECISIONS.md) — why Rust, why agnostic, why a gateway

## License

MIT © Augusto Vicente
