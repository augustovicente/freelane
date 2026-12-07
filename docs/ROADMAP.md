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
- `freelane serve` proxies streaming, non-streaming and tool calls against a live provider, and a fake upstream.
- Adding a provider requires only a config block — no rebuild, no code change. Demonstrated by adding a fake provider in a test.
- A literal key in config is rejected with a message that says what to do instead.
- A tool call round-trips end to end.
- Orca is configured against `freelane/auto` and completes a real session.
- Aborting the client cancels the upstream request (verified on the provider's dashboard).

Orca integration lands in M1, not at the end. It is the client that finds the shape bugs.

## M2 — State and truth (`2 days`)

`rusqlite` store, breaker, quota ledger, latency EWMA, catalog sync, error mapping.

**Done means:**
- Revoking a key moves traffic away within 2 requests, with the correct cooldown.
- A `429` with `Retry-After: 42` removes that endpoint for 42 s and the ledger records it.
- Restarting the process does not reset a spent daily window.
- A model added to a provider's free list appears in `/_system/catalog` within one sync, with no restart; one that becomes paid disappears.
- 1,000 sequential requests: flat memory (< 40 MB), DB under 5 MB.

## M3 — Routing (`2–3 days`)

Normalizer, eligibility, scoring, stickiness, hedging, degradation ladder, decision header, admission probes.

**Done means:**
- Golden routing table: 20 request shapes (tiny, long, tools, vision, json, mid-loop) each assert a chosen endpoint or a documented degradation.
- A simulated slow provider (5 s to first token) is hedged and loses; the client sees a first token in < 1.5 s.
- A tool loop never changes model across turns (asserted from the decision log).
- An empty pool produces `503` with a body naming every excluded endpoint and why.
- Routing adds < 1 ms p99 (bench in CI).

## M4 — Apple Intelligence bridge (`1–2 days`)

Swift `FoundationModels` executable, stdio transport, availability reporting, semaphore of 1, supervised by the Rust process.

**Done means:**
- With every remote key revoked, a short daily-task prompt still succeeds via `X-FreeLane-Degraded: on-device`.
- An oversized prompt is rejected by the ladder, not by a model error.
- Apple Intelligence turned off in System Settings shows the bridge as `unavailable`, not as an error storm.
- The bridge is optional: a machine without Xcode still installs and runs the gateway.

## M5 — Setup and service (`2 days`)

`freelane init` (detect → propose → verify → admit → write → wire → install → smoke), `freelane doctor`, `providers` subcommands, launchd and systemd units, `--yes` for scripted installs.

**Done means:**
- On a clean machine with only `OPENROUTER_API_KEY` set, `freelane init --yes` ends with a working gateway and a passing smoke request, unattended.
- On this machine, `init` reuses the OpenCode auth store and finds Ollama without being told.
- Running `init` twice changes nothing the second time.
- A dead key is reported as dead during setup, with the provider's own error text.
- `freelane doctor` explains any broken state in one page and exits non-zero.

## M6 — Packaging (`1–2 days`)

Release CI on tag: cross-compiled binaries for macOS arm64/x86_64 and Linux x86_64/arm64, `cargo publish`, Homebrew tap formula with sha256, `install.sh`, `cargo-binstall` metadata, signed release artifacts.

**Done means:**
- `brew install augustovicente/tap/freelane` works on a clean macOS machine.
- `cargo install freelane` works.
- `curl … | sh` installs the right binary for the architecture and refuses on an unknown one.
- A tagged release produces all artifacts with no manual step.
- Version and commit are reported by `freelane --version`.

## M7 — Hardening and v0.1.0 (`2 days`)

Fake-upstream test matrix (429 / 500 / hang / truncate / malformed tool JSON), contract fixtures, CI, docs polish, 24-hour soak.

**Done means:**
- CI runs the failure matrix on every push.
- 24-hour soak: no leaks, no stuck breakers, no unbounded growth.
- A stranger clones, runs `freelane init`, and is routing within 10 minutes using only the README.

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
