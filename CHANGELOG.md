# Changelog

## Unreleased

- Scoring truth: quality now has `[quality.models]` overrides, snapshot
  recency and `search`/`reasoning` role tags, so five variants of one family no
  longer collapse to one score. The cost objective carries a small quality
  tiebreak, `[router] scarcity` weights a monthly pool below a daily one and
  penalises anything under 20% remaining, and every decision records its full
  term breakdown. A conservative numeric heuristic keeps search-tuned models
  away from arithmetic when a reasoning-capable or top-band model is eligible.
- Response normalisation: `<final_answer>`, `<answer>` and `<response>` wrapper
  artefacts are stripped from non-streamed and SSE replies, keeping only the
  last block verbatim and never touching code fences.
- `init` boots the LaunchAgent out and back in after writing the plist, so a
  rotated `LANEMUX_KEY` is the key the service actually serves.
- Install truth: generated services carry a `PATH` that starts with the
  Homebrew prefix, and credential helpers (`gh`, `security`, `secret-tool`)
  are found without relying on launchd's minimal `PATH`. `init` now provisions
  the local client key once (Keychain plus a `0600` env file, and the service
  definition), `lanemux key` prints it, `doctor` proves the gateway with an
  authenticated `/_system/health` request instead of trusting launchd, and
  smoke tries three eligible endpoints before declaring setup unfinished.
- Apple Intelligence: an HTTP `FoundationModels` bridge (`lanemux-apple`) on
  loopback, dispatched as the on-device degradation floor, with its own
  LaunchAgent and macOS-only packaging.
- GitHub Copilot: token exchange with a five-minute proactive refresh, a
  `401` retry before the first byte, entitlement-filtered `/models`, and a
  monthly allowance window. The direct-credential fallback is opt-in via
  `direct_token_fallback = true` and off by default.
- Packaging: four-target release automation, Homebrew tap formula, root
  `install.sh`, crates.io publish, and `docs/RELEASING.md`.

## 0.1.0

- Initial working gateway: OpenAI-compatible `/v1` proxy, modes and routing,
  SQLite state/store, spend and quota ledgers, setup/admission/doctor, and
  adaptive provider sync.
- macOS and Linux binaries are published on the `v0.1.0` GitHub Release.
