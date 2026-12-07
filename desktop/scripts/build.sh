#!/usr/bin/env bash
# Build the release dev-team binary, stage it as an extraResource, and package the app.
# Usage: scripts/build.sh [electron-builder args, e.g. --dir]
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
root="$(cd "$here/.." && pwd)"
(cd "$root" && cargo build --release)
mkdir -p "$here/resources/bin"
ext=""; case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) ext=".exe";; esac
cp "$root/target/release/dev-team$ext" "$here/resources/bin/dev-team$ext"
chmod +x "$here/resources/bin/dev-team$ext"
cd "$here"
[ -d node_modules ] || npm install --no-audit --no-fund
npm run dist -- "$@"
