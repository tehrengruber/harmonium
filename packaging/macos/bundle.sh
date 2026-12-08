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
cp "$notices" "$app/Contents/Resources/THIRD-PARTY-LICENSES"
for bin in harmonium harmonium-mcp harmonium-pdf harmonium-math; do
  builds=()
  for arch in "${arches[@]}"; do builds+=("$targets/$arch/release/$bin"); done
  lipo -create "${builds[@]}" -output "$app/Contents/MacOS/$bin"
done
codesign --force --sign - --deep "$app"
# harmonium-mcp must always be not writable: sandboxed agents run it (see
# `install_binary` in src/mcp/mod.rs). A dragged-in app belongs to whoever
# installed it, so read-only is what a zip can ship. After codesign, which
# writes the signature into it.
chmod 555 "$app/Contents/MacOS/harmonium-mcp"
zip="harmonium-$version-macos-universal.zip"
(cd "$out" && rm -f "$zip" && ditto -c -k --keepParent Harmonium.app "$zip")
echo "$app"
