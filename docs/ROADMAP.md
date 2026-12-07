# Roadmap

Built vertical-slice first: a working end-to-end proxy with dumb routing is worth more than five perfect adapters with no server. Intelligence is added on top of a system that already passes traffic.

Effort assumes part-time work; each milestone is independently demoable.

## M0 — Provider research (`0.5–1 day`)

No app code. Only `curl`, a Swift scratch file, and notes.

**Done means:** the checklist in [`PROVIDERS.md`](PROVIDERS.md) is complete; every adapter's quirks, error bodies and header names are recorded; a real `429` from each remote provider has been captured and pasted into the notes.

This milestone is where most of the project's risk disappears. Every subsequent day is cheaper because of it.

## M1 — Vertical slice (`2 days`)

Bun server, two adapters (OpenRouter, Zen), `/v1/models`, `/v1/chat/completions` with streaming and tool-call passthrough, in-memory "always pick the first model" routing, bearer auth.

**Done means:**
- `curl` streaming and non-streaming through the gateway matches the upstream byte-for-byte, minus nothing.
- A tool call round-trips: request with tools → `tool_calls` → tool result → final answer, through the proxy, against a real free model.
- Orca is configured against it with `freelane/auto` and completes a real session.
- Aborting the client cancels the upstream request (verified by the provider's dashboard showing no orphaned stream).

Orca integration at M1, not at the end. It is the client that will find the shape bugs.

## M2 — State and truth (`2 days`)

SQLite, breaker, quota ledger, EWMA latency, catalog sync, error mapping.

**Done means:**
- Killing a provider's key mid-run moves traffic away within 2 requests and the breaker opens with the right cooldown.
- A `429` with `Retry-After: 42` removes that endpoint for 42 s and the ledger records it.
- Restarting the process does not reset a spent daily window.
- A model added to OpenRouter's free list appears in `/_system/catalog` within one sync without a restart; a model that becomes paid disappears.
- 1,000 sequential requests leave memory flat (< 80 MB) and the DB under 5 MB.

## M3 — Routing (`2–3 days`)

Normalizer, eligibility, scoring, stickiness, hedging, degradation ladder, decision header.

**Done means:**
- Golden routing table: 20 request shapes (tiny, long, tools, vision, json, mid-loop) each assert a chosen endpoint or a documented degradation.
- A simulated slow provider (fake upstream: 5 s to first token) is hedged and loses; the client sees the winner's first token in < 1.5 s.
- A tool loop never changes model across turns (asserted by inspecting the decision log).
- Empty-pool request produces `503` with a body that names every excluded endpoint and why, not a stack trace.
- Routing adds < 1 ms p99 (bench in CI).

## M4 — Apple Intelligence bridge (`1–2 days`)

Swift `FoundationModels` executable, stdio transport, availability reporting, semaphore of 1, supervised by the gateway.

**Done means:**
- With every remote key revoked, a short daily-task prompt still succeeds via `X-FreeLane-Degraded: on-device`.
- An oversized prompt is rejected cleanly by the ladder, not by a model error.
- Apple Intelligence turned off in System Settings shows the bridge as `unavailable`, not as an error storm.

## M5 — Ops (`1–2 days`)

launchd `LaunchAgent` with `KeepAlive`, log rotation, `freelane init` (writes config + prints the Orca snippet), one-page dashboard, Prometheus metrics, macOS notification on catalog churn.

**Done means:**
- Survives `kill -9` and a reboot; comes back serving within 3 s.
- `freelane init` on a clean machine produces a working config in under a minute.
- The dashboard answers "what is being used and why" without opening a terminal.

## M6 — Hardening and release (`2 days`)

Fake-upstream test suite (429 / 500 / hang / truncate / malformed tool JSON), contract fixtures, CI, `docs/` polish, a 24-hour soak, tag `v0.1.0`.

**Done means:**
- CI runs the fake-upstream matrix on every push.
- 24-hour soak: no leaks, no stuck breakers, no unbounded ledger growth.
- A stranger can clone, run `freelane init`, and be routing within 10 minutes using only the README.

## Later, maybe

| Idea | Why it is not now |
| --- | --- |
| Anthropic `/v1/messages` shim | only needed if a client insists; OpenAI covers Orca and scripts |
| Multiple keys per provider | quota evasion, against the spirit and often the terms |
| Learned quality model | flips with churn, undebuggable |
| Cross-provider prompt cache | requires per-provider prompt rewriting |
| LAN exposure with mTLS | different product; local-first is the security story |

## Critical path

`M0 → M1 → M2 → M3` is the product. M4 is the "always up" promise. M5 and M6 are what make it usable by someone who is not its author.
