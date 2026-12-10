#!/bin/bash
# Tests for the release ledger scripts (append-only check and safe append).
# Run: bash scripts/tests/ledger.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
exec python3 scripts/tests/ledger_test.py "$@"
