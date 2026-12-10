#!/bin/bash
# Tests for scripts/verify-release.py (post-release verifier) on a local
# fixture release: one passing release, then one broken thing per test.
# Run: bash scripts/tests/verify-release.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
exec python3 scripts/tests/verify_release_test.py "$@"
