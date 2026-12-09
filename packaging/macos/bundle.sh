#!/bin/bash
# Build a universal (Apple silicon + Intel) Harmonium.app and its zip:
#   packaging/macos/bundle.sh [out-dir]
# Needs both targets: rustup target add aarch64-apple-darwin x86_64-apple-darwin
# and cargo-about, for the licenses of what is compiled in.
#
# The app finds harmonium-mcp, harmonium-pdf and harmonium-math beside its
# own executable.
# Signed ad hoc, which Apple silicon requires before it runs anything; a
# downloaded copy still needs Gatekeeper's quarantine lifted.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
targets="${CARGO_TARGET_DIR:-$root/target}"
mkdir -p "${1:-$targets}"
out="$(cd "${1:-$targets}" && pwd)"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)"
arches=(aarch64-apple-darwin x86_64-apple-darwin)

# Before building: build.rs embeds it for the About page.
notices="$out/THIRD-PARTY-LICENSES"
"$root/packaging/third-party-licenses.sh" "$notices"
export HARMONIUM_THIRD_PARTY_LICENSES="$notices"

for arch in "${arches[@]}"; do
  cargo build --locked --release --target "$arch" --manifest-path "$root/Cargo.toml"
done

app="$out/Harmonium.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
sed "s/@VERSION@/$version/g" "$root/packaging/macos/Info.plist" > "$app/Contents/Info.plist"
cp "$root/packaging/macos/Harmonium.icns" "$app/Contents/Resources/"
cp "$root/LICENSE" "$app/Contents/Resources/"
# opencode's plugins, which its preset names (src/agents/opencode).
cp -R "$root/src/agents/opencode/plugins" "$app/Contents/Resources/opencode"
# pi's extensions, which its preset names (src/agents/pi).
cp -R "$root/src/agents/pi/extensions" "$app/Contents/Resources/pi"
cp "$notices" "$app/Contents/Resources/THIRD-PARTY-LICENSES"
for bin in harmonium harmonium-mcp harmonium-pdf harmonium-math; do
  builds=()
  for arch in "${arches[@]}"; do builds+=("$targets/$arch/release/$bin"); done
  lipo -create "${builds[@]}" -output "$app/Contents/MacOS/$bin"
done
codesign --force --sign - --deep "$app"
# harmonium-mcp is left writable here: lifting the quarantine writes to it.
# The app makes it read-only on its first start (`seal_shipped_binary` in
# src/platform/macos.rs).
zip="harmonium-$version-macos-universal.zip"
(cd "$out" && rm -f "$zip" && ditto -c -k --keepParent Harmonium.app "$zip")
echo "$app"
