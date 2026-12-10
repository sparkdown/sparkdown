#!/bin/bash
# Tag the gated release commit and push only the tag. Called by
# scripts/release.sh; nothing on main is committed or pushed here, so a branch
# that moved on (or a local main that is behind origin) cannot stop the tag.
# Usage: scripts/release-tag.sh <version> <40-char sha>
# Refuses (exit 1, nothing tagged or pushed) when tracked files changed, when HEAD
# is not <sha>, or when scripts/check-gate-pass.py finds no strict gate PASS.
set -euo pipefail
VERSION="${1:?usage: release-tag.sh <version> <sha>}"
SHA="${2:?usage: release-tag.sh <version> <sha>}"
if ! [[ "$SHA" =~ ^[0-9a-f]{40}$ ]]; then
  echo "error: expected a full 40-character commit sha, got '$SHA'" >&2
  exit 2
fi
# git diff --quiet exits 1 on a change and 128 on any error (index lock, not a
# repository): both refuse.
if ! git diff --quiet || ! git diff --cached --quiet; then
  echo "error: tracked files are changed or staged after the gate ran (or git could not tell); nothing was tagged or pushed" >&2
  git status --short --untracked-files=no >&2 || true
  exit 1
fi
if [ "$(git rev-parse HEAD)" != "$SHA" ]; then
  echo "error: HEAD is not $SHA; nothing was tagged or pushed" >&2
  exit 1
fi
if ! python3 "$(dirname "$0")/check-gate-pass.py" "$SHA"; then
  echo "error: no strict release-gate PASS for $SHA; nothing was tagged or pushed" >&2
  exit 1
fi
git tag "v$VERSION" "$SHA"
git push origin "refs/tags/v$VERSION"
