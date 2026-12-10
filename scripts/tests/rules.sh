#!/bin/bash
# Tests for the standing-rule checks: wording (hooks and range), AUR, signing
# secret scan, pending-release. See scripts/tests/rules_test.py and docs/rules.md.
# Run: bash scripts/tests/rules.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
python3 scripts/tests/rules_test.py -v
