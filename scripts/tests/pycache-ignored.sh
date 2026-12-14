#!/bin/bash
# Running the script tests must not leave files in the repository that git
# reports as new. rules_test.py loads scripts/check-wording.py with importlib,
# which writes scripts/__pycache__/*.pyc, and the review tools test in
# src-tauri/src/mcp.rs reads git's list of changed files from the repository it
# runs in, so a stray cache file there changed what that test saw. The cache
# folders and files have to be ignored by git.
# Run: bash scripts/tests/pycache-ignored.sh
set -euo pipefail
ROOT="${PYCACHE_IGNORED_ROOT:-$(cd "$(dirname "$0")/../.." && pwd)}"
bad=0
for p in scripts/__pycache__/a.cpython-313.pyc scripts/tests/__pycache__/b.cpython-313.pyc src-tauri/__pycache__/c.pyc; do
    if ! git -C "$ROOT" check-ignore -q --no-index "$p"; then
        echo "FAIL $p is not ignored by git"
        bad=1
    fi
done
if [ "$bad" -ne 0 ]; then
    exit 1
fi
echo "ok: Python cache files are ignored"
