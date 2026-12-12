#!/bin/bash
# Tests under src-tauri that take the shared session lock do it through
# lock_session_for_test(). A test that panics while it holds TEST_SESSION_LOCK
# leaves the lock marked as poisoned, and a bare .lock().unwrap() in every later
# test then fails too, so one failing test shows up as a long list of failures
# and the first panic scrolls out of the log. This check fails when any code under
# src-tauri takes TEST_SESSION_LOCK (or its TEST_LOCK alias) with .lock() and
# does not ignore the poison flag right away with
# .unwrap_or_else(|e| e.into_inner()). The one place that does it is
# lock_session_for_test() in src-tauri/src/remote/mod.rs.
#
# Checks the copy of each file in the index (git show :<file>), not the working
# tree: when scripts/check-fix-tests.py runs the changed tests on the parent
# commit, it first writes the new test code into the working tree, so the
# working tree there no longer shows the parent's code.
# TEST_LOCK_POISON_ROOT points the check at another copy of the repo.
# Run: bash scripts/tests/test-lock-poison.sh
set -euo pipefail
ROOT="${TEST_LOCK_POISON_ROOT:-$(cd "$(dirname "$0")/../.." && pwd)}"
export ROOT
python3 - <<'PY'
import os, re, subprocess, sys

root = os.environ["ROOT"]

LOCK_CALL = re.compile(r"\bTEST_(?:SESSION_)?LOCK\s*\.\s*lock\s*\(\s*\)")
TOLERANT = re.compile(r"\s*\.\s*unwrap_or_else\s*\(\s*\|\s*(\w+)\s*\|\s*\1\s*\.\s*into_inner\s*\(\s*\)\s*\)")


def read_index(path):
    p = subprocess.run(["git", "-C", root, "show", ":" + path], capture_output=True, text=True)
    if p.returncode == 0:
        return p.stdout
    try:
        with open(os.path.join(root, path), encoding="utf-8") as f:
            return f.read()
    except OSError:
        return None


def list_files():
    p = subprocess.run(["git", "-C", root, "ls-files", "-z", "--", "src-tauri"], capture_output=True, text=True)
    if p.returncode == 0 and p.stdout:
        names = [n for n in p.stdout.split("\0") if n]
    else:
        names = []
        for d, _, fs in os.walk(os.path.join(root, "src-tauri")):
            if os.sep + "target" in d:
                continue
            names += [os.path.relpath(os.path.join(d, f), root) for f in fs]
    return sorted(n for n in names if n.endswith(".rs"))


def mask(s):
    """The source with comments and string contents blanked (same length, same newlines)."""
    out = list(s)
    i, n = 0, len(s)

    def blank(a, b):
        for k in range(a, b):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        if s.startswith("//", i):
            j = s.find("\n", i)
            j = n if j < 0 else j
            blank(i, j)
            i = j
        elif s.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if s.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif s.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif s[i] == '"':
            j = i + 1
            while j < n and s[j] != '"':
                j += 2 if s[j] == "\\" else 1
            blank(i + 1, j)
            i = j + 1
        else:
            i += 1
    return "".join(out)


failures = []
files = list_files()
for path in files:
    src = read_index(path)
    if src is None:
        continue
    masked = mask(src)
    for m in LOCK_CALL.finditer(masked):
        if TOLERANT.match(masked, m.end()):
            continue
        line = src.count("\n", 0, m.start()) + 1
        failures.append(f"FAIL {path}:{line}: the session lock is taken without ignoring poison; use lock_session_for_test()")

if not files:
    print("FAIL no Rust files found under src-tauri")
    sys.exit(1)
for f in failures:
    print(f)
if failures:
    sys.exit(1)
print(f"ok: {len(files)} Rust files under src-tauri, every session lock call ignores poison")
PY
