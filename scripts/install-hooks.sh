#!/bin/bash
# Install the repo's git hooks for this clone: commit messages and CHANGELOG.md
# additions are checked against the wording list (scripts/check-wording.py).
# It only sets core.hooksPath for this clone; undo with
#   git config --unset core.hooksPath
# Usage: bash scripts/install-hooks.sh
set -euo pipefail
cd "$(dirname "$0")/.."
chmod +x scripts/hooks/commit-msg scripts/hooks/pre-commit scripts/check-wording.py
git config core.hooksPath scripts/hooks
echo "hooks installed: core.hooksPath = $(git config core.hooksPath)"
