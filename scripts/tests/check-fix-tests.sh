#!/bin/bash
# Tests for scripts/check-fix-tests.py: commit classification, Rust test
# discovery, the parent overlay, and end-to-end runs on small git repositories,
# then the linear-time check of the patterns the script uses.
# Run: bash scripts/tests/check-fix-tests.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
python3 scripts/tests/check_fix_tests_test.py "$@"
exec python3 scripts/tests/check_fix_tests_linear_test.py
