#!/bin/bash
# The release gate core job allows at least 240 minutes, and every job in
# release-gate.yml declares an explicit positive timeout-minutes.
# Run: bash scripts/tests/release-gate-timeout.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
python3 - <<'PY'
import re
import sys

with open(".github/workflows/release-gate.yml", encoding="utf-8") as f:
    text = f.read()

jobs_text = text.split("\njobs:\n", 1)[1]
matches = list(re.finditer(r"^  ([A-Za-z0-9_-]+):\n(.*?)(?=^  \S|\Z)", jobs_text, re.M | re.S))
jobs = {m.group(1): m.group(2) for m in matches}

required_jobs = ("gate-core", "verify-ui", "gate-finalize", "ledger")
for name in required_jobs:
    if name not in jobs:
        sys.exit(f"FAIL: release-gate.yml has no {name} job")

for name, body in jobs.items():
    timeout = re.search(r"^    timeout-minutes:[ \t]*(\d+)[ \t]*(?:#.*)?$", body, re.M)
    if not timeout:
        sys.exit(f"FAIL: release-gate.yml job {name} has no timeout-minutes")
    minutes = int(timeout.group(1))
    if minutes <= 0:
        sys.exit(f"FAIL: release-gate.yml job {name} timeout is {minutes} minutes; expected > 0")
    if name == "gate-core" and minutes < 240:
        sys.exit(f"FAIL: release-gate.yml gate-core timeout is {minutes} minutes; expected at least 240")

print("ok: release-gate.yml timeouts verified (" + ", ".join(
    f"{n}={re.search(r'^    timeout-minutes:[ \t]*(\d+)', jobs[n], re.M).group(1)}m"
    for n in jobs
) + ")")
PY
