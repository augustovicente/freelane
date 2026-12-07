# Roadmap

Vertical slice first: a working end-to-end proxy with dumb routing is worth more than fifteen perfect presets with no server. Everything from M1 onward runs; later milestones make it good rather than make it work.

Effort assumes part-time work. Each milestone is independently demoable.

## M0 — Provider research (`0.5–1 day`)

No app code. `curl`, a Swift scratch file, and notes.

**Done means:** the checklist in [`PROVIDERS.md`](PROVIDERS.md) is complete for the five providers in use; every quirk, error body and header name is recorded; a real `429` from each remote has been captured.

This is where the project's risk disappears. Every later day is cheaper because of it.

## M1 — Rust skeleton and the agnostic core (`3 days`)

Cargo project, `axum` server, declarative `ProviderSpec` + presets, `reqwest` streaming, `/v1/models`, `/v1/chat/completions` with streaming and tool-call passthrough, deterministic "first eligible model" routing, bearer auth, config loading with `keychain:`/`env:` refs.

**Done means:**
- `lanemux serve` proxies streaming, non-streaming and tool calls against a live provider, and a fake upstream.
- Adding a provider requires only a config block — no rebuild, no code change. Demonstrated by adding a fake provider in a test.
- A literal key in config is rejected with a message that says what to do instead.
- A tool call round-trips end to end.
- Orca is configured against `lanemux/auto` and completes a real session.
- Aborting the client cancels the upstream request (verified on the provider's dashboard).

Orca integration lands in M1, not at the end. It is the client that finds the shape bugs.

## M2 — State and truth (`2–3 days`)

`rusqlite` store, breaker, quota ledger, **spend ledger**, latency EWMA, catalog sync, **price resolution (provider → models.dev → override)**, adaptive sync interval, error mapping.

**Done means:**
- Revoking a key moves traffic away within 2 requests, with the correct cooldown.
- A `429` with `Retry-After: 42` removes that endpoint for 42 s and the ledger records it.
- A `402` opens a 15-minute breaker and is not retried.
- Restarting the process does not reset a spent daily window or a spent cent.
- A model whose price changes is repriced on the next sync; a model whose price becomes unknown leaves every capped mode.
- Spend is charged at dispatch-time prices and reconciled from `usage` within one request.
- A model added upstream appears in `/_system/catalog` within one sync, with no restart; one removed disappears.
- 1,000 sequential requests: flat memory (< 40 MB), DB under 5 MB.

## M3 — Modes and routing (`3–4 days`)

Mode config and resolution, normalizer, eligibility, the three objectives, stickiness, cost-gated hedging, degradation ladder, decision header, admission probes.

**Done means:**
- Mode resolution: `low`, `free-smart`, `auto`, `X-Lanemux-Mode`, and `<provider>/<model>` pinning all resolve correctly, with `auto` honouring `default_mode`.
- Golden routing table: 20 request shapes × 3 modes (`free`, `low`, `best`), each asserting a chosen endpoint or a documented degradation.
- **`free` mode never selects a model with a non-zero price**, including when a paid model scores higher on every other axis.
- `low` mode never selects a model above `max_request_cost` worst case, and never below `min_quality`, even when it is the cheapest option.
- Exhausting a mode's budget mid-month degrades to the next cheaper mode with `degraded=budget`, rather than failing.
- A model with unknown price is absent from `free` and `low`, and present in `best`.
- A simulated slow provider (5 s to first token) is hedged and loses; the client sees a first token in < 1.5 s.
- Two paid arms never race when the duplicate would exceed 20% of the remaining budget.
- A tool loop never changes model across turns (asserted from the decision log).
- An empty pool produces `503` with a body naming every excluded endpoint and why.
- Routing decision p99 stays under 5 ms in debug builds; the release number is recorded in the PR.

## M4 — Apple Intelligence bridge (`1–2 days`)

Swift `FoundationModels` executable, OpenAI HTTP on loopback, availability reporting, serialized sessions, installed as its own LaunchAgent.

**Done means:**
- With every remote key revoked, a short daily-task prompt still succeeds via `X-Lanemux-Degraded: on-device`.
- An oversized prompt is rejected by the ladder, not by a model error.
- Apple Intelligence turned off in System Settings shows the bridge as `unavailable`, not as an error storm.
- The bridge is optional: a machine without Xcode still installs and runs the gateway.

## M5 — Setup and service (`2 days`)

`lanemux init` (detect → propose → verify → admit → write → wire → install → smoke), `lanemux doctor`, `providers` subcommands, launchd and systemd units, `--yes` for scripted installs.

**Done means:**
- On a clean machine with only `OPENROUTER_API_KEY` set, `lanemux init --yes` ends with a working gateway and a passing smoke request, unattended.
- On this machine, `init` reuses the OpenCode auth store and finds Ollama without being told.
- Running `init` twice changes nothing the second time.
- A dead key is reported as dead during setup, with the provider's own error text.
- `lanemux doctor` explains any broken state in one page and exits non-zero.

## M6 — Packaging (`1–2 days`)

Release CI on tag: cross-compiled binaries for macOS arm64/x86_64 and Linux x86_64/arm64, `cargo publish`, Homebrew tap formula with sha256, `install.sh`, `cargo-binstall` metadata, signed release artifacts.

**Done means:**
- `brew install augustovicente/tap/lanemux` works on a clean macOS machine.
- `cargo install lanemux` works.
- `curl … | sh` installs the right binary for the architecture and refuses on an unknown one.
- A tagged release produces all artifacts with no manual step.
- Version and commit are reported by `lanemux --version`.

## M7 — Hardening and v0.1.0 (`2 days`)

Fake-upstream test matrix (429 / 500 / hang / truncate / malformed tool JSON), contract fixtures, CI, docs polish, 24-hour soak.

**Done means:**
- CI runs the failure matrix on every push.
- 24-hour soak: no leaks, no stuck breakers, no unbounded growth.
- A stranger clones, runs `lanemux init`, and is routing within 10 minutes using only the README.

## Later, maybe

| Idea | Why not now |
| --- | --- |
| Anthropic `/v1/messages` shim | only if a client insists; OpenAI covers Orca and scripts |
| Multiple keys per provider | quota evasion, against the terms and the spirit |
| Learned quality model | flips with churn, undebuggable |
| Cross-provider prompt cache | requires per-provider prompt rewriting |
| LAN exposure with mTLS | different product; local-first is the security story |
| GUI | the dashboard page is enough |

## Critical path

`M1 → M2 → M3` is the product. `M5` is what makes it adoptable by someone who is not its author, which was an explicit requirement. `M6` is what makes it installable, which was the other one.
