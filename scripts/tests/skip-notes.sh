#!/bin/bash
# Tests that need file permissions to be enforced (they wait on a read-only
# dir) return early when the dir turns out to be removable, as it is for root.
# libtest hides the output of a passing test, so the SKIP line they print only
# shows with --nocapture or in a failure. The guard that counts is that the
# runner is not root, and this script checks that it is still in place:
#   1. each of the three tests in context.rs has, in code (not in a comment),
#      one SKIP print with its own name that comes before its early return;
#   2. each unix job in .github/workflows/ci.yml that runs "cargo test" has a
#      step 'test "$(id -u)" != 0' before it;
#   3. scripts/release-gate.sh runs a not-root step before its cargo-test step.
# SKIP_NOTES_ROOT points the check at another copy of the repo (a probe).
# Run: bash scripts/tests/skip-notes.sh
set -euo pipefail
ROOT="$(printenv SKIP_NOTES_ROOT || (cd "$(dirname "$0")/../.." && pwd))"
export ROOT
python3 - <<'PY'
import os, re, sys

root = os.environ["ROOT"]
problems = []


def blank_comments(src):
    out, i, n = list(src), 0, len(src)
    while i < n:
        if src.startswith("//", i):
            j = src.find("\n", i); j = n if j < 0 else j
            for k in range(i, j): out[k] = " "
            i = j
        elif src.startswith("/*", i):
            j = src.find("*/", i + 2); j = n if j < 0 else j + 2
            for k in range(i, j):
                if out[k] != "\n": out[k] = " "
            i = j
        elif src[i] == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            i = j + 1
        else:
            i += 1
    return "".join(out)


TESTS = [
    "purge_of_stuck_dirs_costs_about_one_budget",
    "release_window_of_stuck_dirs_costs_about_one_budget",
    "purge_still_removes_free_dirs_after_the_budget_is_spent",
]
src = open(os.path.join(root, "src-tauri/src/context.rs"), encoding="utf-8").read()
code = blank_comments(src)
for name in TESTS:
    m = re.search(r"\bfn\s+" + name + r"\s*\(", code)
    if not m:
        problems.append(f"context.rs: test {name} not found")
        continue
    brace = code.find("{", m.end())
    depth, end = 0, brace
    for k in range(brace, len(code)):
        depth += code[k] == "{"
        depth -= code[k] == "}"
        if depth == 0:
            end = k
            break
    body = code[brace:end]
    prints = [p.start() for p in re.finditer(r'eprintln!\(\s*"SKIP ' + name + r"\b", body)]
    returns = [r.start() for r in re.finditer(r"\breturn\b", body)]
    if len(prints) != 1:
        problems.append(f"context.rs: {name} has {len(prints)} SKIP print(s) with its name in code, expected 1")
    elif not returns:
        problems.append(f"context.rs: {name} has no early return after its SKIP print")
    elif min(returns) < prints[0]:
        problems.append(f"context.rs: {name} returns before it prints SKIP")

ROOT_STEP = re.compile(r'^\s*(?:- )?run:\s*test "\$\(id -u\)" != 0\s*$')
ci = open(os.path.join(root, ".github/workflows/ci.yml"), encoding="utf-8").read().splitlines()
jobs, cur = {}, None
in_jobs = False
for line in ci:
    if re.match(r"^jobs:\s*$", line):
        in_jobs = True
        continue
    m = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line)
    if in_jobs and m:
        cur = m.group(1)
        jobs[cur] = []
    elif cur is not None:
        jobs[cur].append(line)
checked = 0
for job, lines in jobs.items():
    runs_on = " ".join(l for l in lines if re.match(r"^\s+runs-on:", l))
    if "windows" in runs_on:
        continue
    plain = [i for i, l in enumerate(lines) if re.match(r"^\s+run:\s*cargo test\s*$", l)]
    if not plain:
        continue
    checked += 1
    root_step = [i for i, l in enumerate(lines) if ROOT_STEP.match(l)]
    if not root_step or min(root_step) > plain[0]:
        problems.append(f".github/workflows/ci.yml: job {job} runs cargo test with no 'test \"$(id -u)\" != 0' step before it")
if checked < 2:
    problems.append(f".github/workflows/ci.yml: found {checked} unix job(s) that run cargo test, expected at least 2")

gate = open(os.path.join(root, "scripts/release-gate.sh"), encoding="utf-8").read().splitlines()
code_lines = [(i, l) for i, l in enumerate(gate) if not l.lstrip().startswith("#")]
not_root = [i for i, l in code_lines if re.match(r"^step\s+cargo-not-root\b", l)]
test_step = [i for i, l in code_lines if re.match(r"^step\s+cargo-test\b", l)]
if not test_step:
    problems.append("scripts/release-gate.sh: no cargo-test step")
elif not not_root or min(not_root) > test_step[0]:
    problems.append("scripts/release-gate.sh: no cargo-not-root step before the cargo-test step")

if problems:
    print("\n".join("FAIL " + p for p in problems))
    sys.exit(1)
print("ok: SKIP prints precede the early returns; CI jobs and the release gate check that the runner is not root")
PY
