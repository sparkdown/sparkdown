#!/bin/bash
# Tests for sharded verify-ui execution in release-gate.yml, scripts/release-gate.sh,
# and scripts/release-gate-shards.py.
# Run: bash scripts/tests/release-gate-shards.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
exec python3 scripts/tests/release_gate_shards_test.py -v "$@"
