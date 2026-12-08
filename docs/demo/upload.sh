#!/usr/bin/env bash
# Upload the demo video to GitHub and point the README at it.
#
#   docs/demo/upload.sh [video]     # default: docs/demo/demo.webm
#
# GitHub plays a video inline in a README only when GitHub hosts it as a
# user attachment; a file in the repository shows as a link. There is no API
# for uploading one directly, but `gh … comment --attach` uploads attachments
# to a comment. So the video is attached to a comment on one closed issue,
# "README demo video" (created on first use), the asset's URL is read back
# from that comment, and the README's line between the demo-video markers is
# set to it. Each upload is a new comment; older ones keep earlier versions
# playable for anything still linking them.
#
# This publishes: the issue and comments are public on a public repository.
# Needs gh 2.106+ (for --attach), logged in with write access to the repo.
# Video uploads are capped at 10 MB on free plans.
set -euo pipefail

src=$(cd "$(dirname "$0")" && pwd)
root=$(git -C "$src" rev-parse --show-toplevel)
video=${1:-$src/demo.webm}
title="README demo video"
readme=$root/README.md

[[ -f $video ]] || { echo "no video at $video (run docs/demo/record.sh)" >&2; exit 1; }
grep -q '<!-- demo-video -->' "$readme" ||
  { echo "README.md has no <!-- demo-video --> marker" >&2; exit 1; }

cd "$root"
issue=$(gh issue list --state all --search "\"$title\" in:title" \
  --json number,title --jq "map(select(.title == \"$title\"))[0].number // empty")
if [[ -z $issue ]]; then
  url=$(gh issue create --title "$title" --body \
    "Holds the uploads of the README's demo video, made by docs/demo/upload.sh: \
one comment per upload, the README links the newest. Closed on purpose.")
  issue=${url##*/}
  gh issue close "$issue" --reason "not planned" > /dev/null
  echo "created issue #$issue to hold the uploads"
fi

commit=$(git rev-parse --short HEAD)
comment=$(gh issue comment "$issue" \
  --body "Demo video, recorded from $commit with docs/demo/record.sh." \
  --attach "$video")
id=${comment##*issuecomment-}
asset=$(gh api "repos/{owner}/{repo}/issues/comments/$id" --jq .body |
  grep -o 'https://github.com/user-attachments/assets/[0-9a-fA-F-]*' | head -n 1)
[[ -n $asset ]] || { echo "no attachment URL in $comment" >&2; exit 1; }

# The video URL alone on its line, between the markers, is what GitHub
# renders as a player.
python3 - "$readme" "$asset" <<'EOF'
import re, sys
path, asset = sys.argv[1], sys.argv[2]
text = open(path).read()
text = re.sub(r"(<!-- demo-video -->\n).*?(\n<!-- /demo-video -->)",
              lambda m: m.group(1) + asset + m.group(2), text, count=1, flags=re.S)
open(path, "w").write(text)
EOF
echo "uploaded: $comment"
echo "README.md now plays $asset; commit it."
