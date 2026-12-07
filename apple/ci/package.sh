#!/bin/sh
# Add the Swift bridge to the darwin archives cargo-dist just built.
# Runs on the macOS build-local-artifacts runners only.
set -eu

if [ "$(uname -s)" != "Darwin" ]; then
  exit 0
fi

helper="${LANEMUX_APPLE_HELPER:-}"
if [ -z "$helper" ]; then
  for candidate in \
    apple/.build/out/Products/Release/lanemux-apple \
    apple/.build/release/lanemux-apple
  do
    if [ -x "$candidate" ]; then
      helper="$candidate"
      break
    fi
  done
fi
if [ -z "$helper" ] || [ ! -x "$helper" ]; then
  swift build -c release --package-path apple
  helper="apple/.build/out/Products/Release/lanemux-apple"
  if [ ! -x "$helper" ]; then
    helper="apple/.build/release/lanemux-apple"
  fi
fi
if [ ! -x "$helper" ]; then
  echo "lanemux-apple was not built" >&2
  exit 1
fi

find_archives() {
  for archive in target/distrib/lanemux-*-apple-darwin.tar.xz; do
    [ -e "$archive" ] || continue
    printf '%s\n' "$archive"
  done
}

archives="$(find_archives)"
if [ -z "$archives" ]; then
  echo "no darwin archives to extend" >&2
  exit 1
fi

printf '%s\n' "$archives" | while IFS= read -r archive; do
  work="$(mktemp -d)"
  tar -xJf "$archive" -C "$work"
  dest="$work"
  set -- "$work"/*
  if [ "$#" -eq 1 ] && [ -d "$1" ]; then
    dest="$1"
  fi
  cp "$helper" "$dest/lanemux-apple"
  chmod +x "$dest/lanemux-apple"

  dir="$(cd "$(dirname "$archive")" && pwd)"
  name="$(basename "$archive")"
  (
    cd "$work"
    files="$(find . -mindepth 1 -maxdepth 1 -print | sed 's|^\./||')"
    # shellcheck disable=SC2086
    tar -cJf "$dir/$name" $files
  )
  (cd "$dir" && shasum -a 256 "$name" > "$name.sha256")
  rm -rf "$work"
done
