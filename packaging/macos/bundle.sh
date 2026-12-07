#!/bin/bash
# Build Harmonium.app from a release build: packaging/macos/bundle.sh [out-dir]
#
# The three binaries sit side by side in Contents/MacOS, where the app finds
# harmonium-mcp and harmonium-pdf beside its own executable. Signed ad hoc
# only, which Apple silicon requires before it runs anything at all; a copy
# downloaded from elsewhere still needs Gatekeeper's quarantine lifted.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
out="${1:-$root/target/release}"
target="${CARGO_TARGET_DIR:-$root/target}/release"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)"

cargo build --release --manifest-path "$root/Cargo.toml"

app="$out/Harmonium.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
sed "s/@VERSION@/$version/g" "$root/packaging/macos/Info.plist" > "$app/Contents/Info.plist"
for bin in harmonium harmonium-mcp harmonium-pdf; do
  cp "$target/$bin" "$app/Contents/MacOS/"
done
codesign --force --sign - --deep "$app" 2>/dev/null || true
echo "$app"
