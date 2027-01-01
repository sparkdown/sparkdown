#!/bin/bash
# The release gate installs the worker/ packages before it runs fix-tests, so
# a worker vitest file that a checked commit changed finds worker/node_modules.
# Run: bash scripts/tests/release-gate-worker-deps.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
python3 - <<'PY'
import re
import sys

with open("scripts/release-gate.sh") as f:
    lines = f.read().splitlines()

# Drop comments (whole-line and trailing), so a mention in a comment does not count.
code = []
for i, line in enumerate(lines):
    if line.lstrip().startswith("#"):
        continue
    code.append((i, re.sub(r"\s#.*$", "", line)))

fix = [i for i, l in code if re.match(r"\s*step\s+fix-tests\b", l)]
if not fix:
    print("FAIL: scripts/release-gate.sh has no fix-tests step")
    sys.exit(1)
fix = fix[0]

# Functions defined in the script: name -> body lines.
funcs = {}
name = None
for i, l in code:
    m = re.match(r"\s*([A-Za-z_]\w*)\(\)\s*\{", l)
    if m:
        name = m.group(1)
        funcs[name] = []
        continue
    if name is not None:
        if re.match(r"\s*}\s*$", l):
            name = None
        else:
            funcs[name].append(l)


def in_worker(text):
    return re.search(r"""cd\s+["']?\$\{?REPO\}?/worker/?["']?|cd\s+worker(/|\s|$)""", text) is not None


def installs_worker(text):
    if re.search(r"\bnpm\s+ci\b", text) and in_worker(text):
        return True
    for fn, body in funcs.items():
        if re.search(r"(^|[\s;&|(])" + re.escape(fn) + r"(\s|$)", text):
            joined = "\n".join(body)
            if re.search(r"\bnpm\s+ci\b", joined) and (in_worker(text) or in_worker(joined)):
                return True
    return False


steps = [(i, l) for i, l in code if re.match(r"\s*step\s+\S+", l)]
before = [(i, l) for i, l in steps if i < fix and installs_worker(l)]
if not before:
    print("FAIL: scripts/release-gate.sh does not run npm ci in worker/ before the fix-tests step")
    sys.exit(1)
print("ok: the release gate runs npm ci in worker/ before fix-tests (%s)" % before[0][1].strip())
PY
