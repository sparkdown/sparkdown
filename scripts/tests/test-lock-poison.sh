#!/bin/bash
# The shared lock that serializes tests which use the process-global remote
# session (TEST_SESSION_LOCK) must not be a plain std Mutex. A test that
# panics while it holds a plain Mutex leaves it marked as poisoned, every later
# test that calls .lock().unwrap() then fails on the unwrap, and one failing test
# shows up as 20 or more failures with the first panic far above the end of the
# log. SessionLock (src-tauri/src/remote/mod.rs) hands the lock out even when the
# mark is set. This check fails when a static named TEST_..._LOCK under
# src-tauri is declared as a Mutex.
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

MUTEX = r"(?:std\s*::\s*sync\s*::\s*)?Mutex\b"
STATIC = re.compile(r"\bstatic\s+(TEST_\w*LOCK)\s*:\s*([^;=]+?)\s*=")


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


PREFIX = re.compile(r"(?:br|rb|r|b)(?P<h>#*)\"")


def mask(s):
    """The source with comments and the contents of strings, byte strings, raw
    strings and char literals blanked (same length, same newlines). Lifetimes
    are kept."""
    out = list(s)
    i, n = 0, len(s)

    def blank(a, b):
        for k in range(a, min(b, n)):
            if out[k] != "\n":
                out[k] = " "

    def ident(c):
        return c.isalnum() or c == "_"

    while i < n:
        c = s[i]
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
        elif c in "rb" and not (i > 0 and ident(s[i - 1])) and (m := PREFIX.match(s, i)):
            p = m.group(0)
            if "r" in p[:-1 - len(m.group("h"))]:
                close = '"' + m.group("h")
                j = s.find(close, m.end())
                if j < 0:
                    blank(m.end(), n)
                    i = n
                else:
                    blank(m.end(), j)
                    i = j + len(close)
            else:
                # byte string b"..."
                j = m.end()
                while j < n and s[j] != '"':
                    j += 2 if s[j] == "\\" else 1
                blank(m.end(), j)
                i = min(j + 1, n)
        elif c == "b" and s.startswith("b'", i) and not (i > 0 and ident(s[i - 1])):
            j = _char_end(s, i + 1)
            if j is not None:
                blank(i + 2, j)
                i = j + 1
            else:
                i += 1
        elif c == '"':
            j = i + 1
            while j < n and s[j] != '"':
                j += 2 if s[j] == "\\" else 1
            blank(i + 1, j)
            i = min(j + 1, n)
        elif c == "'":
            j = _char_end(s, i)
            if j is not None:
                blank(i + 1, j)
                i = j + 1
            else:
                i += 1
        else:
            i += 1
    return "".join(out)


def _char_end(s, q):
    """q is the index of the opening quote of a char literal. Returns the index
    of the closing quote, or None if this is a lifetime or label."""
    n = len(s)
    if q + 1 < n and s[q + 1] == "\\":
        j = q + 2
        while j < n and s[j] != "'" and s[j] != "\n":
            j += 1
        return j if j < n and s[j] == "'" else None
    if q + 2 < n and s[q + 2] == "'" and s[q + 1] != "'":
        return q + 2
    return None


failures = []
files = list_files()
for path in files:
    src = read_index(path)
    if src is None:
        continue
    masked = mask(src)
    # Type aliases that stand for a plain Mutex, e.g. type TestLock = Mutex<()>;
    aliases = set()
    for t in re.finditer(r"\btype\s+(\w+)\s*(?:<[^>]*>)?\s*=\s*([^;]+);", masked):
        if re.search(r"\b" + MUTEX, t.group(2)):
            aliases.add(t.group(1))
    for m in STATIC.finditer(masked):
        ty = m.group(2)
        lazy = re.match(r"(?:std\s*::\s*sync\s*::\s*)?LazyLock\s*<\s*(.*)>\s*$", ty, re.S)
        inner = lazy.group(1).strip() if lazy else ty
        plain = re.match(MUTEX, inner) is not None
        alias = any(re.fullmatch(r"(?:\w+\s*::\s*)*" + re.escape(a) + r"(?:\s*<.*>)?", inner, re.S) for a in aliases)
        if plain or alias:
            line = src.count("\n", 0, m.start()) + 1
            failures.append(f"FAIL {path}:{line}: {m.group(1)} is a plain Mutex; use SessionLock so a failed test does not fail every later test that takes the lock")

if not files:
    print("FAIL no Rust files found under src-tauri")
    sys.exit(1)
for f in failures:
    print(f)
if failures:
    sys.exit(1)
print(f"ok: {len(files)} Rust files under src-tauri, no test lock is a plain Mutex")
PY
