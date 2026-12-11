#!/bin/sh
# Stage the Swift bridge so cargo-dist bundles it into this darwin archive.
# Runs before `dist build` on the macOS build-local-artifacts runners only.
set -eu

helper="${LANEMUX_APPLE_HELPER:-}"
if [ -z "$helper" ]; then
  echo "LANEMUX_APPLE_HELPER is required" >&2
  exit 1
fi
if [ ! -f "$helper" ]; then
  echo "lanemux-apple helper is missing: $helper" >&2
  exit 1
fi
if [ -e dist.toml ]; then
  echo "dist.toml already exists; refusing to overwrite it" >&2
  exit 1
fi

# A plain copy is enough: the ad-hoc signature lives in the Mach-O, and the
# executable bit is what the archive and installers need. cargo-dist copies
# `include` entries into the archive staging directory next to `lanemux`
# before it creates the tarball.
cp "$helper" lanemux-apple
chmod 0755 lanemux-apple

cat > dist.toml <<'EOF'
[dist]
include = ["lanemux-apple"]
EOF
