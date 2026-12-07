# Changelog

## Unreleased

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
