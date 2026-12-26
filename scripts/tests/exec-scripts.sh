#!/bin/bash
# Scripts that the Rust tests write for git, tmux, a shell or another program
# to start are written with write_exec_script (src-tauri/src/exec_script.rs),
# which returns only when the script can be started. A test that sets an
# execute mode by hand can meet "Text file busy": a child that another test
# thread is starting may still hold the script open for writing.
#
# Scans every .rs file under src-tauri/src and src-tauri/tests (code only:
# comments and the text inside string literals are ignored):
#   1. test code must not set an execute mode by hand: from_mode / set_mode /
#      .mode with a literal that has an execute bit (0o755, 0o700, 0o555,
#      0o5xx, 0o7xx, 0o775, decimal 493, hex ...), '.mode() | 0o111', or a
#      chmod through Command or a "+x" argument. A mode that is not for a
#      script (a directory) goes in ALLOWED below, with the reason.
#   2. each file that was converted still has real calls to write_exec_script
#      (a call in code, not a mention in a comment), and the helper is defined.
# EXEC_SCRIPTS_ROOT points the scan at another copy of the repo (the probe).
# Run: bash scripts/tests/exec-scripts.sh
set -euo pipefail
ROOT="${EXEC_SCRIPTS_ROOT:-$(cd "$(dirname "$0")/../.." && pwd)}"
export ROOT
python3 - <<'PY'
import os, re, sys

root = os.environ["ROOT"]

# File -> minimum number of write_exec_script calls in its code.
CALLS = {
    "src-tauri/src/git.rs": 6,
    "src-tauri/src/git_write.rs": 2,
    "src-tauri/src/terminal.rs": 3,
    "src-tauri/src/mcp.rs": 1,
    "src-tauri/src/updates.rs": 1,
    "src-tauri/src/remote/ssh.rs": 1,
    "src-tauri/src/remote/mod.rs": 5,
    "src-tauri/tests/mac_launcher.rs": 1,
}
DEFINITION = "src-tauri/src/exec_script.rs"

# Execute modes that are not for a script that something else starts. Keyed by
# file; each entry is the code line with its white space collapsed.
ALLOWED = {
    "src-tauri/src/askpass.rs": [
        # a directory mode
        "std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;",
    ],
    "src-tauri/src/commands.rs": [
        # a directory mode
        "fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();",
    ],
    "src-tauri/src/context.rs": [
        # an executable-bit lookup; the file is never started
        "std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();",
        # a directory mode
        'std::fs::set_permissions(dir.join("buffers"), std::fs::Permissions::from_mode(0o555))',
        # a directory mode
        "std::fs::Permissions::from_mode(0o555),",
        # a directory mode
        "std::fs::Permissions::from_mode(0o755),",
    ],
    "src-tauri/src/fsio.rs": [
        # a file mode the test reads back; never started
        "fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();",
        # a directory mode
        "fs::set_permissions(file.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();",
        # a directory mode
        "fs::set_permissions(&dir, fs::Permissions::from_mode(0o1777)).unwrap();",
        # a directory mode
        "fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();",
    ],
    "src-tauri/src/remote/mod.rs": [
        # a directory mode
        "std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();",
        # a directory mode
        "std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();",
    ],
    "src-tauri/src/updates.rs": [
        # a directory mode
        "fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();",
        # a directory mode
        "let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));",
        # an installed file the test replaces; never started
        "fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();",
    ],
    "src-tauri/src/user_run.rs": [
        # started by the test itself through spawn_retrying_busy
        "fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();",
        # started by the test itself through spawn_retrying_busy
        "fs::set_permissions(&sleeper, fs::Permissions::from_mode(0o755)).unwrap();",
        # started by the test itself through spawn_retrying_busy
        "fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();",
    ],
}


def scan(src):
    """(code with comments blanked, the same with string contents blanked too)."""
    a, b, i, n = list(src), list(src), 0, len(src)

    def blank(arr, lo, hi):
        for k in range(lo, hi):
            if arr[k] != "\n":
                arr[k] = " "

    while i < n:
        if src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            blank(a, i, j); blank(b, i, j); i = j
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j): depth, j = depth + 1, j + 2
                elif src.startswith("*/", j): depth, j = depth - 1, j + 2
                else: j += 1
            blank(a, i, j); blank(b, i, j); i = j
        else:
            m = None
            if i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"):
                m = re.compile(r'b?r(#*)"').match(src, i)
            if m:
                end = src.find('"' + m.group(1), m.end())
                j = n if end < 0 else end + 1 + len(m.group(1))
                blank(b, m.end(), max(m.end(), j - 1 - len(m.group(1)))); i = j
            elif src[i] == '"':
                j = i + 1
                while j < n and src[j] != '"':
                    j += 2 if src[j] == "\\" else 1
                blank(b, i + 1, min(j, n)); i = j + 1
            elif src[i] == "'":
                c = re.compile(r"'(\\.[^']*|[^\\'])'").match(src, i)
                if c:
                    blank(b, i + 1, c.end() - 1); i = c.end()
                else:
                    i += 1
            else:
                i += 1
    return "".join(a), "".join(b)


def match_brace(text, open_idx):
    depth = 0
    for k in range(open_idx, len(text)):
        if text[k] == "{": depth += 1
        elif text[k] == "}":
            depth -= 1
            if depth == 0: return k
    return len(text) - 1


def test_regions(code, whole):
    if whole:
        return [(0, len(code))]
    out = []
    for m in re.finditer(r"#\[\s*(?:cfg\(\s*(?:all\(\s*)?test\b[^\]]*|test)\]", code):
        brace = code.find("{", m.end())
        if brace >= 0:
            out.append((m.start(), match_brace(code, brace)))
    return out


LIT = r"(0[oO][0-7_]+|0[xX][0-9a-fA-F_]+|0[bB][01_]+|[0-9][0-9_]*)(?:u32|u16|i32)?"
MODE_CALL = re.compile(r"(?:from_mode|set_mode|\.mode)\s*\(\s*" + LIT + r"\s*\)")
MODE_OR = re.compile(r"mode\s*\(\s*\)\s*\|\s*" + LIT + r"|(?<!\|)\|=?(?!\|)\s*(0[oO][0-7_]+)")
CHMOD = re.compile(r'(?:Command::new|command)\s*\(\s*"chmod"|"[ugoa]*\+[rwXst]*x[rwXst]*"')


def value(lit):
    t = lit.replace("_", "").lower()
    t = re.sub(r"(u32|u16|i32)$", "", t)
    if t.startswith("0o"): return int(t[2:], 8)
    if t.startswith("0x"): return int(t[2:], 16)
    if t.startswith("0b"): return int(t[2:], 2)
    return int(t, 10)


def rs_files():
    for top in ("src-tauri/src", "src-tauri/tests"):
        for d, _, names in os.walk(os.path.join(root, top)):
            for n in sorted(names):
                if n.endswith(".rs"):
                    yield os.path.relpath(os.path.join(d, n), root)


problems, calls = [], {}
for rel in sorted(rs_files()):
    src = open(os.path.join(root, rel), encoding="utf-8").read()
    code, nostr = scan(src)
    regions = test_regions(nostr, rel.startswith("src-tauri/tests/"))
    lines = src.splitlines()
    allowed = set(ALLOWED.get(rel, ()))

    def line_of(pos):
        return src.count("\n", 0, pos) + 1

    def in_test(pos):
        return any(a <= pos <= b for a, b in regions)

    hits = []
    for m in MODE_CALL.finditer(nostr):
        lit = re.search(LIT, m.group(0)).group(1)
        if in_test(m.start()) and value(lit) & 0o111:
            hits.append(m.start())
    for m in MODE_OR.finditer(nostr):
        lits = [g for g in m.groups() if g]
        if in_test(m.start()) and (not lits or any(value(g) & 0o111 for g in lits)):
            hits.append(m.start())
    for m in CHMOD.finditer(code):
        if in_test(m.start()):
            hits.append(m.start())
    for pos in sorted(set(hits)):
        ln = line_of(pos)
        norm = " ".join(lines[ln - 1].split())
        if norm not in allowed:
            problems.append(f"{rel}:{ln}: execute mode set by hand: {norm}\n    use crate::user_run::write_exec_script, or list a directory mode in ALLOWED")

    calls[rel] = len(re.findall(r"\bwrite_exec_script\s*\(", nostr)) - len(re.findall(r"\bfn\s+write_exec_script\b", nostr))
    if rel == DEFINITION and not re.search(r"\bfn\s+write_exec_script\b", nostr):
        problems.append(f"{rel}: write_exec_script is not defined")
    if rel == DEFINITION and re.search(r"\bCommand::new\b", nostr):
        problems.append(f"{rel}: starts the script with Command::new; use crate::proc::command (proc::tests::no_raw_command_new_outside_proc rejects the raw call in src)")

for rel, want in CALLS.items():
    if calls.get(rel, 0) < want:
        problems.append(f"{rel}: {calls.get(rel, 0)} call(s) to write_exec_script in code, expected at least {want}")
if DEFINITION not in calls:
    problems.append(f"{DEFINITION} is missing")

if problems:
    print("\n".join("FAIL " + p for p in problems))
    sys.exit(1)
print(f"ok: no execute mode set by hand in test code; write_exec_script called {sum(calls.values())} time(s) in {len([v for v in calls.values() if v])} file(s)")
PY
