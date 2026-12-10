#!/bin/bash
# One release, no piecemeal: refuse while any open issue or pull request has the
# "pending-release" label (the release work queue).
#
# Usage: bash scripts/check-pending-release.sh
# Env:   SPARKDOWN_REPO   owner/name (default sparkdown/sparkdown)
#        needs gh with read access to issues and pull requests
# Exit:  0 nothing open with the label; 1 something open (numbers are listed);
#        2 the lookup failed (a failed lookup refuses too).
set -uo pipefail

REPO="${SPARKDOWN_REPO:-sparkdown/sparkdown}"
LABEL="pending-release"

issues=$(gh issue list --repo "$REPO" --label "$LABEL" --state open --limit 200 --json number --jq '.[].number') || {
  echo "error: could not list open issues with the $LABEL label; refusing to release" >&2
  exit 2
}
prs=$(gh pr list --repo "$REPO" --label "$LABEL" --state open --limit 200 --json number --jq '.[].number') || {
  echo "error: could not list open pull requests with the $LABEL label; refusing to release" >&2
  exit 2
}

open=""
for n in $issues; do open="$open #$n"; done
for n in $prs; do open="$open #$n"; done
if [ -n "$open" ]; then
  echo "error: a release is cut once, with everything in it. Open items with the $LABEL label:$open" >&2
  echo "       Finish or close them (or take the label off) and run again." >&2
  exit 1
fi
echo "ok: no open issue or pull request has the $LABEL label"
