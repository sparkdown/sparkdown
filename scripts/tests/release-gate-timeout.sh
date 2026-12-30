#!/bin/bash
# The release gate job allows at least 240 minutes.
# Run: bash scripts/tests/release-gate-timeout.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
python3 - <<'PY'
import re
import sys

with open(".github/workflows/release-gate.yml") as f:
    text = f.read()

jobs = text.split("\njobs:\n", 1)[1]
job = re.search(r"^  gate:\n(.*?)(?=^  \S|\Z)", jobs, re.M | re.S)
if not job:
    sys.exit("FAIL: release-gate.yml has no gate job")
timeout = re.search(r"^    timeout-minutes:[ \t]*(\d+)[ \t]*(?:#.*)?$", job.group(1), re.M)
if not timeout:
    sys.exit("FAIL: release gate job has no timeout-minutes")
minutes = int(timeout.group(1))
if minutes < 240:
    sys.exit(f"FAIL: release gate timeout is {minutes} minutes; expected at least 240")
print(f"ok: release gate timeout is {minutes} minutes")
PY
