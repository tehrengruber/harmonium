#!/bin/bash
# Write the licenses and notices of everything third-party compiled into the
# binaries, for the packages to ship beside them:
#   packaging/third-party-licenses.sh [out-file]
# Defaults to packaging/THIRD-PARTY-LICENSES, where the .deb picks it up.
# Needs cargo-about (`cargo install cargo-about --locked`); the crates come
# from Cargo.lock, their licenses from the crates' own files.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
out="${1:-$root/packaging/THIRD-PARTY-LICENSES}"
crates="$(mktemp)"
trap 'rm -f "$crates"' EXIT

cargo about generate --locked --fail \
  --manifest-path "$root/Cargo.toml" \
  -c "$root/packaging/about.toml" \
  -o "$crates" \
  "$root/packaging/about.hbs"

mkdir -p "$(dirname "$out")"
{
  # cargo-about names a license without its exception, and GPL-2.0 alone
  # would misstate libgit2's: deny.toml admits GPL code only with the
  # linking exception, so every GPL-2.0-only notice here has it.
  grep -v '^@@crate ' "$crates" |
    sed 's/^\(.*\)GNU General Public License v2\.0 only$/\1GNU General Public License v2.0 only, with linking exception/'
  # What a crate bundles from elsewhere -- typst-assets' fonts, say -- is
  # under licenses its own does not name, which it lists in a NOTICE file
  # that cargo-about does not read. The template ends with every crate
  # compiled in, `@@crate <name> <version> <manifest>`, to look for one.
  grep '^@@crate ' "$crates" | while read -r _ name version manifest; do
    for notice in "$(dirname "$manifest")"/NOTICE*; do
      [[ -f $notice ]] || continue
      printf '%s\n' \
        '================================================================================' \
        "Notices of $name $version ($(basename "$notice"))" \
        '================================================================================' \
        ''
      cat "$notice"
      printf '\n'
    done
  done
  # Not a crate, so cargo-about does not see them: the SVGs compiled in by
  # src/assets.rs, from Lucide and, by way of it, Feather.
  printf '%s\n' \
    '================================================================================' \
    'Icons (assets/icons), from Lucide (https://lucide.dev)' \
    '================================================================================' \
    ''
  cat "$root/assets/icons/LICENSE-lucide"
} >"$out"
echo "$out"
