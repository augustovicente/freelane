# Releasing

`lanemux` releases are cut by a tag, not by a laptop. The local tool is cargo-dist 0.34: `cargo install cargo-dist --version 0.34.0 --locked` installs the `dist` binary. The tag runs
`.github/workflows/release.yml`, which builds the four supported targets,
uploads archives and sha256 files to the GitHub Release, publishes the
Homebrew formula and runs `cargo publish --locked`.

## Supported targets

| Target | Use |
| --- | --- |
| `aarch64-apple-darwin` | Apple Silicon |
| `x86_64-apple-darwin` | Intel Macs |
| `aarch64-unknown-linux-gnu` | ARM Linux servers |
| `x86_64-unknown-linux-gnu` | x86_64 Linux |

No OpenSSL and no system SQLite: `reqwest` uses rustls and `rusqlite` is
built with the bundled SQLite. The release workflow builds with the `dist`
profile (`inherits = "release"`, thin LTO).

The macOS archives also carry `lanemux-apple`, the Swift
`FoundationModels` bridge. Each `*-apple-darwin` matrix job builds it itself
with `swift build -c release` on the `macos-26` runner (the macOS 26 SDK
provides FoundationModels), then stages it before `dist build` with
`apple/ci/stage_helper.sh`: the script copies the bridge to `lanemux-apple`
and writes a temporary `dist.toml` whose `include` list makes cargo-dist place
it next to `lanemux` in the archive staging directory. The tarball and its
checksum are therefore created with the helper already inside. There is no
separate bridge job, so a slow macOS queue delays the darwin archives instead
of holding the whole release hostage. Linux archives are unchanged and do not
contain the helper.

## Secrets

Set these in the repository settings; the workflow never asks for them:

| Secret | Used by |
| --- | --- |
| `CARGO_REGISTRY_TOKEN` | `publish-crates` job (`cargo publish --locked`) |
| `HOMEBREW_TAP_TOKEN` | `publish-homebrew-formula` job; pushes `Formula/lanemux.rb` to `augustovicente/homebrew-tap` |

The `check-secrets` job turns each secret into a boolean. A missing secret
prints a GitHub warning and skips that publisher; the GitHub Release still
builds and uploads. This makes the workflow safe to run before the owner has
configured the repository.

## Cut `v0.1.0`

```sh
# from a clean main
git pull --ff-only
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo publish --dry-run --locked
dist plan --output-format=json          # must list the four targets
dist build --tag=v0.1.0 --artifacts=lies # local formula/installer preview

git tag -a v0.1.0 -m "lanemux 0.1.0"
git push origin v0.1.0
```

The tag triggers the release workflow. Watch the `Release` run; when it is
green, `brew install augustovicente/tap/lanemux`,
`cargo install lanemux`, and the `install.sh` URL are all live.

Do **not** run `dist generate` after checking in the release workflow without
preserving the `check-secrets`, `publish-crates`, and `publish-homebrew-formula`
gate jobs. `dist-workspace.toml` sets `allow-dirty = ["ci"]` so `dist build` and
`dist host` accept the checked-in workflow; `dist generate` is only a template
refresh.

## Dry run without publishing

```sh
cargo publish --dry-run --locked
dist plan --output-format=json
dist build --tag=v0.1.0 --artifacts=lies
```

`dist build --artifacts=lies` writes fake target archives, `sha256.sum`, the
shell installer and `target/distrib/lanemux.rb` without building four
cross-compiled binaries. Confirm the formula URLs point at
`releases/download/v0.1.0/lanemux-<target>.tar.xz` and that each sha256 matches
the fake archive.

Test the installer against a local fake release:

```sh
mkdir -p /tmp/lanemux-release /tmp/lanemux-bin /tmp/lanemux
cp target/release/lanemux /tmp/lanemux/lanemux
swift build -c release --package-path apple
cp apple/.build/out/Products/Release/lanemux-apple /tmp/lanemux/lanemux-apple
tar -cJf /tmp/lanemux-release/lanemux-aarch64-apple-darwin.tar.xz -C /tmp/lanemux lanemux lanemux-apple
(cd /tmp/lanemux-release && shasum -a 256 lanemux-*.tar.xz > lanemux-aarch64-apple-darwin.tar.xz.sha256)
LANEMUX_RELEASE_BASE=/tmp/lanemux-release \
LANEMUX_VERSION=v0.1.0 \
LANEMUX_INSTALL_DIR=/tmp/lanemux-bin \
sh install.sh
```

Use the target triple for the machine you are on. `tests/install_sh.rs` does
this automatically for the host and also checks the unknown-platform refusal.

## If a release is bad

1. Delete the GitHub Release (or mark it prerelease) and delete the tag:
   `git push origin :refs/tags/v0.1.0`.
2. Yank the crate: `cargo yank --vers 0.1.0 lanemux`. A yank is not a delete;
   existing lockfiles keep working, new resolutions do not.
3. Revert the formula commit in `augustovicente/homebrew-tap`.
4. Fix the issue, bump the patch version, and tag again. Never reuse a
   published crates.io version.
