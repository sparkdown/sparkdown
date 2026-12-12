#!/bin/bash
# Tests under src-tauri that use folders in the system temp folder each work in
# their own folder. A folder name built from a fixed string under the system temp
# folder is shared by every test process, so two test processes running at the
# same time write into and remove each other's folder. tempfile::tempdir() gives
# each call a new folder, and the folder is removed when its guard goes out of
# scope, so the guard has to stay alive for as long as the test uses the path.
#
# Checks the copy of each file in the index (git show :<file>), not the working
# tree: when scripts/check-fix-tests.py runs the changed tests on the parent
# commit, it first writes the new test code into the working tree, so the
# working tree there no longer shows the parent's code.
#
# Looks at test code only: modules and functions marked #[cfg(test)], functions
# marked #[test], and the files under src-tauri/tests/. Comments and string
# contents are ignored. It reports:
#   - std::env::temp_dir().join(...) with a fixed name (a string, or a format!
#     string with no placeholder), also through a variable that holds the temp folder;
#   - the tests in FOLDER_TESTS that do not use a unique folder;
#   - a folder guard that is dropped at once (let _ = ..., a guard that is not
#     bound, .path() on the temporary) or dropped with drop(...) / .close() before
#     the end of the function.
# TEST_TEMP_DIRS_ROOT points the check at another copy of the repo.
# Run: bash scripts/tests/test-temp-dirs.sh
set -euo pipefail
ROOT="${TEST_TEMP_DIRS_ROOT:-$(cd "$(dirname "$0")/../.." && pwd)}"
export ROOT
python3 - <<'PY'
import os, re, subprocess, sys

root = os.environ["ROOT"]

# file -> test functions (or helpers) that must create their folder with tempfile.
FOLDER_TESTS = {
    "src-tauri/src/remote/mod.rs": (
        "remote_image_script_runs_under_sh",
        "remote_read_file_script_stays_inside_the_folder",
        "image_and_file_scripts_without_readlink_f",
        "remote_mkdir_script_runs_under_sh",
    ),
    "src-tauri/src/commands.rs": (
        "check_preview_image_requires_absolute_existing_image_file",
        "check_preview_image_refuses_image_named_symlink_to_non_image",
        "validate_path_accepts_existing_file",
        "validate_path_resolves_dotdot",
        "validate_write_path_allows_new_file",
        "read_file_reads_normal_small_file",
        "read_file_respects_size_limit",
        "list_directory_rejects_file_path",
        "list_directory_excludes_hidden_by_default",
        "list_directory_sorts_dirs_first",
    ),
    "src-tauri/src/watcher.rs": (
        "test_tree",
        "collect_watch_dirs_still_watches_an_ignored_name_used_as_root",
        "is_real_dir_rejects_symlink",
    ),
}
# Fixed names that are not a test's own folder: on macOS the app puts its socket in
# <temp folder>/sparkdown, and the test only compares against that path.
ALLOWED_FIXED = {"src-tauri/src/mcp.rs": ("sparkdown",)}
UNIQUE = re.compile(r"\btempfile::(?:tempdir|Builder)\b|\btest_tree\s*\(")


def read_index(path):
    p = subprocess.run(["git", "-C", root, "show", ":" + path], capture_output=True, text=True)
    if p.returncode == 0:
        return p.stdout
    # Not a git checkout, or not staged: read the file itself.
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
        elif re.match(r"b?r#*\"", s[i:i + 12]) and (i == 0 or not (s[i - 1].isalnum() or s[i - 1] == "_")):
            m = re.match(r"b?r(#*)\"", s[i:i + 12])
            close = '"' + m.group(1)
            j = s.find(close, i + m.end())
            j = n if j < 0 else j
            blank(i + m.end(), j)
            i = j + len(close)
        elif s[i] == '"':
            j = i + 1
            while j < n and s[j] != '"':
                j += 2 if s[j] == "\\" else 1
            blank(i + 1, j)
            i = j + 1
        elif s[i] == "'":
            m = re.match(r"'(?:\\.[^']*|[^\\'])'", s[i:i + 12])
            if m:
                blank(i + 1, i + m.end() - 1)
                i += m.end()
            else:
                i += 1
        else:
            i += 1
    return "".join(out)


def block(masked, start):
    """Index of the } that closes the { at start."""
    depth = 0
    for k in range(start, len(masked)):
        if masked[k] == "{":
            depth += 1
        elif masked[k] == "}":
            depth -= 1
            if depth == 0:
                return k
    return len(masked)


ATTRS = r"(?:\s*#\[[^\]]*\])*\s*"


def regions(path, masked):
    """(start, end) spans of test code in the masked source."""
    if "/tests/" in "/" + path[len("src-tauri/"):] or path.endswith("/tests.rs"):
        return [(0, len(masked))]
    spans = []
    for m in re.finditer(r"#\[cfg\([^\]]*\btest\b[^\]]*\)\]" + ATTRS + r"(?:pub(?:\([^)]*\))?\s+)?(mod|fn)\b[^;{]*\{", masked):
        spans.append((m.end(), block(masked, m.end() - 1)))
    for m in re.finditer(r"#\[test\]" + ATTRS + r"(?:pub\s+)?(?:async\s+)?fn\b[^;{]*\{", masked):
        spans.append((m.end(), block(masked, m.end() - 1)))
    return spans


def functions(masked, a, b):
    """(name, body start, body end) of every function whose body lies in a..b."""
    out = []
    for m in re.finditer(r"\bfn\s+(\w+)\s*(?:<[^>{;]*>)?\s*\([^{;]*\{", masked[a:b]):
        s = a + m.end() - 1
        out.append((m.group(1), s + 1, block(masked, s)))
    return out


def fixed_arg(path, src, at):
    """True when the argument that starts at src[at] names a fixed folder."""
    rest = src[at:at + 400].lstrip()
    rest = rest.lstrip("&").lstrip()
    m = re.match(r"\"([^\"]*)\"", rest) or re.match(r"format!\(\s*\"([^\"]*)\"", rest)
    if not m or (m.group(0).startswith("format!") and "{" in m.group(1)):
        return False
    return m.group(1) not in ALLOWED_FIXED.get(path, ())


problems = []
files = list_files()
seen = set()
for path in files:
    src = read_index(path)
    if src is None:
        continue
    masked = mask(src)
    spans = regions(path, masked)
    if not spans and path not in FOLDER_TESTS:
        continue

    def line_of(pos):
        return src.count("\n", 0, pos) + 1

    def report(pos, text):
        key = (path, line_of(pos), text)
        if key not in seen:
            seen.add(key)
            problems.append(f"{path}:{line_of(pos)}: {text}")

    fns = []
    for a, b in spans:
        fns += functions(masked, a, b)
        for t in re.finditer(r"\b(?:std::)?env::temp_dir\(\)\s*\.\s*join\(", masked[a:b]):
            at = a + t.end()
            if fixed_arg(path, src, at):
                report(a + t.start(), "a test builds a temp folder from a fixed name; use tempfile::tempdir()")
    for name, a, b in fns:
        body = masked[a:b]
        for v in re.finditer(r"\blet\s+(?:mut\s+)?(\w+)\s*(?::[^=;]+)?=\s*(?:std::)?env::temp_dir\(\)\s*;", body):
            for j in re.finditer(r"\b" + re.escape(v.group(1)) + r"\s*\.\s*join\(", body[v.end():]):
                at = a + v.end() + j.end()
                if fixed_arg(path, src, at):
                    report(at, f"{name} joins a fixed name onto the system temp folder; use tempfile::tempdir()")
        for d in re.finditer(r"\blet\s+_\s*(?::[^=;]+)?=[^;]*\b(?:tempdir|test_tree)\s*\(", body):
            report(a + d.start(), f"{name} drops its temp folder guard at once (let _ = ...)")
        for d in re.finditer(r"\blet\s*\(\s*_\s*,[^)]*\)\s*=\s*test_tree\s*\(", body):
            report(a + d.start(), f"{name} drops its temp folder guard at once (let (_, ..) = ...)")
        for d in re.finditer(r"\btempdir\s*\(\s*\)\s*(?:\.\s*unwrap\(\)|\.\s*expect\([^)]*\)|\?)?\s*\.\s*path\s*\(", body):
            report(a + d.start(), f"{name} takes .path() of a temp folder guard that is dropped at the end of the statement")
        for d in re.finditer(r"\btest_tree\s*\([^)]*\)\s*\.\s*1\b", body):
            report(a + d.start(), f"{name} keeps the path of test_tree() and drops its guard at the end of the statement")
        guards = []
        for g in re.finditer(r"\blet\s+(?:mut\s+)?(\w+)\s*(?::[^=;]+)?=\s*(?:tempfile::)?(?:tempdir\s*\(|Builder\b)[^;]*;", body):
            if not re.search(r"\.\s*path\s*\(", g.group(0)):
                guards.append(g.group(1))
        for g in re.finditer(r"\blet\s*\(\s*(?:mut\s+)?(\w+)\s*,[^)]*\)\s*=\s*test_tree\s*\(", body):
            guards.append(g.group(1))
        for g in guards:
            if g == "_":
                continue
            for d in re.finditer(r"\bdrop\s*\(\s*" + re.escape(g) + r"\s*\)\s*;|\b" + re.escape(g) + r"\s*\.\s*close\s*\(\s*\)", body):
                # A close() may handle its result: .unwrap(), .expect(..) or ?.
                tail = re.sub(
                    r"^\s*(?:\.\s*unwrap\(\s*\)|\.\s*expect\([^)]*\)|\?)?\s*;?",
                    "",
                    body[d.end():],
                )
                if tail.strip():
                    report(a + d.start(), f"{name} drops the temp folder guard {g} before the end of the function")
    for want in FOLDER_TESTS.get(path, ()):
        hits = [f for f in fns if f[0] == want]
        if not hits:
            problems.append(f"{path}: {want} not found in the test code")
            continue
        for _, a, b in hits:
            if not UNIQUE.search(masked[a:b]):
                report(a, f"{want} does not use tempfile::tempdir()")
    if path in FOLDER_TESTS and "test_tree" in FOLDER_TESTS[path]:
        for name, a, b in fns:
            if name == "test_tree" and not re.search(r"\btempfile::Builder\b|\btempfile::tempdir\b", masked[a:b]):
                report(a, "test_tree does not create its folder with tempfile")

for path in FOLDER_TESTS:
    if path not in files:
        problems.append(f"{path} not found")

if problems:
    for x in problems:
        print("FAIL " + x)
    sys.exit(1)
print("ok: the tests under src-tauri use a unique temp folder per run")
PY
