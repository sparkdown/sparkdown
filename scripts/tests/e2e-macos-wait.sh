#!/bin/bash
# Tests for the macOS E2E driver's window waits, its System Events refusal count and the
# mcp-isolation note: scripts/tests/e2e_macos_wait_test.py (no macOS needed).
# Run: bash scripts/tests/e2e-macos-wait.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
exec python3 scripts/tests/e2e_macos_wait_test.py "$@"
