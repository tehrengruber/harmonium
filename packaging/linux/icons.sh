#!/bin/bash
# Regenerate the PNG icons from harmonium.svg: packaging/linux/icons.sh
#
# Needs rsvg-convert (librsvg). The PNGs are checked in, so packaging needs
# neither; desktops that draw SVG use harmonium.svg itself.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
for size in 16 24 32 48 64 128 256 512; do
  mkdir -p "$here/icons/${size}x${size}"
  rsvg-convert -w "$size" -h "$size" "$here/harmonium.svg" -o "$here/icons/${size}x${size}/harmonium.png"
done
