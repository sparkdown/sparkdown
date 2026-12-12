#!/bin/bash
# The tests in remote::image_tests and remote::mkdir_tests (src-tauri/src/remote/mod.rs)
# each work in their own temporary folder. A folder name built from a fixed string
# under the system temp folder is shared by every test process, so two test
# processes running at the same time write into and remove each other's folder.
# tempfile::tempdir() gives each call a new folder.
#
# Checks the copy of the file in the index (git show :<file>), not the working
# tree: when scripts/check-fix-tests.py runs the changed tests on the parent
# commit, it first writes the new test code into the working tree, so the
# working tree there no longer shows the parent's code.
#
# Inside the two modules, every std::env::temp_dir() path must be a format!
# string that includes the process id, and the tests that use folders must
# call tempfile::tempdir(). Comments and string contents are ignored.
# REMOTE_TEST_TEMP_DIRS_ROOT points the check at another copy of the repo.
# Run: bash scripts/tests/remote-test-temp-dirs.sh
set -euo pipefail
ROOT="${REMOTE_TEST_TEMP_DIRS_ROOT:-$(cd "$(dirname "$0")/../.." && pwd)}"
export ROOT
python3 - <<'PY'
import os, re, subprocess, sys

root = os.environ["ROOT"]
path = "src-tauri/src/remote/mod.rs"
MODULES = ("image_tests", "mkdir_tests")
FOLDER_TESTS = (
    "remote_image_script_runs_under_sh",
    "remote_read_file_script_stays_inside_the_folder",
    "image_and_file_scripts_without_readlink_f",
    "remote_mkdir_script_runs_under_sh",
)

p = subprocess.run(["git", "-C", root, "show", ":" + path], capture_output=True, text=True)
if p.returncode != 0:
    # Not a git checkout: read the file itself.
    with open(os.path.join(root, path), encoding="utf-8") as f:
        src = f.read()
else:
    src = p.stdout


def mask(s):
    """The source with comments and string/char literal contents blanked."""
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


def block(masked, start):
    depth = 0
    for k in range(start, len(masked)):
        if masked[k] == "{":
            depth += 1
        elif masked[k] == "}":
            depth -= 1
            if depth == 0:
                return k
    return len(masked)


masked = mask(src)
problems = []
found = set()
for name in MODULES:
    m = re.search(r"\bmod\s+" + name + r"\s*\{", masked)
    if not m:
        problems.append(f"mod {name} not found in {path}")
        continue
    end = block(masked, m.end() - 1)
    body_mask = masked[m.end():end]
    body_src = src[m.end():end]
    line0 = src.count("\n", 0, m.end()) + 1
    for t in re.finditer(r"\b(?:std::)?env::temp_dir\(\)", body_mask):
        line = line0 + body_mask.count("\n", 0, t.start())
        rest = body_src[t.end():t.end() + 200]
        fm = re.match(r"\s*\.join\(\s*format!\(\s*\"([^\"]*)\"", rest)
        if fm and "process::id()" in rest[:rest.find(")", fm.end()) + 80]:
            continue
        problems.append(f"{path}:{line}: mod {name} builds a temp folder path that is not unique per test process")
    for fn in FOLDER_TESTS:
        fm = re.search(r"\bfn\s+" + fn + r"\s*\(", body_mask)
        if not fm:
            continue
        found.add(fn)
        brace = body_mask.find("{", fm.end())
        fend = block(body_mask, brace)
        if "tempfile::tempdir()" not in body_mask[brace:fend]:
            line = line0 + body_mask.count("\n", 0, fm.start())
            problems.append(f"{path}:{line}: {fn} does not use tempfile::tempdir()")

for fn in FOLDER_TESTS:
    if fn not in found:
        problems.append(f"{fn} not found in mod image_tests or mod mkdir_tests of {path}")

if problems:
    for x in problems:
        print("FAIL " + x)
    sys.exit(1)
print("ok: remote::image_tests and remote::mkdir_tests use a unique temp folder per run")
PY
