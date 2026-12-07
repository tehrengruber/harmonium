#!/bin/bash
# Regenerate Harmonium.icns from icon.svg: packaging/macos/icon.sh
#
# On macOS, for `iconutil`; the SVG is rasterized with rsvg-convert
# (`brew install librsvg`). The .icns is checked in, so bundling needs neither.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
set_dir="$(mktemp -d)/Harmonium.iconset"
mkdir -p "$set_dir"
for size in 16 32 128 256 512; do
  rsvg-convert -w "$size" -h "$size" "$here/icon.svg" -o "$set_dir/icon_${size}x${size}.png"
  rsvg-convert -w $((size * 2)) -h $((size * 2)) "$here/icon.svg" -o "$set_dir/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$set_dir" -o "$here/Harmonium.icns"
rm -rf "$(dirname "$set_dir")"
echo "$here/Harmonium.icns"
