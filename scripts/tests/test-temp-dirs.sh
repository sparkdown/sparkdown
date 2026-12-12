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
TEMP_JOIN = re.compile(
    r"(?:\b(?:std::)?env::temp_dir\(\)"
    r"|\b(?:std::path::)?Path(?:Buf)?::(?:new|from)\(\s*&?\s*(?:std::)?env::temp_dir\(\)\s*\))"
    r"\s*\.\s*join\("
)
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


def literal_value(expr):
    """The text of a fixed name expression, or None when it is not a fixed name.

    Fixed: a string literal, format! without a placeholder, concat! of fixed
    parts, String::from / .to_string() / .to_owned() of a fixed part.
    """
    e = expr.strip()
    while e.startswith("&"):
        e = e[1:].strip()
    m = re.fullmatch(r'"([^"]*)"(?:\s*\.\s*(?:to_string|to_owned|into)\s*\(\s*\))?', e)
    if m:
        return m.group(1)
    m = re.fullmatch(r'format!\s*\(\s*"([^"]*)"\s*(?:,\s*)?\)', e)
    if m:
        return None if "{" in m.group(1) else m.group(1)
    m = re.fullmatch(r"(?:String::from|PathBuf::from|Path::new)\s*\((.*)\)", e, re.S)
    if m:
        return literal_value(m.group(1))
    m = re.fullmatch(r"concat!\s*\((.*)\)", e, re.S)
    if m:
        parts = [x for x in split_args(m.group(1))]
        vals = [literal_value(x) for x in parts]
        if parts and all(v is not None for v in vals):
            return "".join(vals)
        return None
    return None


def split_args(text):
    out, depth, cur, q = [], 0, [], False
    i = 0
    while i < len(text):
        c = text[i]
        if q:
            cur.append(c)
            if c == "\\":
                if i + 1 < len(text):
                    cur.append(text[i + 1])
                i += 1
            elif c == '"':
                q = False
        elif c == '"':
            q = True
            cur.append(c)
        elif c in "([{":
            depth += 1
            cur.append(c)
        elif c in ")]}":
            depth -= 1
            cur.append(c)
        elif c == "," and depth == 0:
            out.append("".join(cur))
            cur = []
        else:
            cur.append(c)
        i += 1
    if "".join(cur).strip():
        out.append("".join(cur))
    return out


def call_arg(src, at):
    """The argument text that starts at src[at], up to the ) that closes the call."""
    depth, q, i = 0, False, at
    while i < len(src):
        c = src[i]
        if q:
            if c == "\\":
                i += 1
            elif c == '"':
                q = False
        elif c == '"':
            q = True
        elif c in "([{":
            depth += 1
        elif c in ")]}":
            if depth == 0:
                return src[at:i]
            depth -= 1
        elif c == "," and depth == 0:
            return src[at:i]
        i += 1
    return src[at:]


IDENT = re.compile(r"&?\s*(\w+)\s*(?:\.\s*(?:as_str|as_ref|as_os_str)\s*\(\s*\)|\.\s*clone\s*\(\s*\))*$")


def fixed_arg(path, src, at, fixed_vars=()):
    """True when the argument that starts at src[at] names a fixed folder."""
    arg = call_arg(src, at).strip()
    v = literal_value(arg)
    if v is None:
        m = IDENT.fullmatch(arg)
        if m and m.group(1) in fixed_vars:
            v = fixed_vars[m.group(1)]
    if v is None:
        return False
    return v not in ALLOWED_FIXED.get(path, ())


def fixed_bindings(src, masked, a, b):
    """Binding events (position of the let, name, fixed text or None) in a..b, in source order.

    None means the binding is not a fixed name, so it hides an earlier fixed
    binding of the same name from there on.
    """
    out = []
    for m in re.finditer(r"\blet\s+(?:mut\s+)?(\w+)\s*(?::[^=;]+)?=", masked[a:b]):
        start = a + m.end()
        # the statement end, found on the masked text
        depth, j = 0, start
        while j < b:
            c = masked[j]
            if c in "([{":
                depth += 1
            elif c in ")]}":
                depth -= 1
            elif c == ";" and depth <= 0:
                break
            j += 1
        out.append((a + m.start(), m.group(1), literal_value(src[start:j])))
    for m in re.finditer(r"\bconst\s+(\w+)\s*:[^=;]+=", masked[a:b]):
        start = a + m.end()
        j = masked.find(";", start)
        j = b if j < 0 else j
        out.append((a + m.start(), m.group(1), literal_value(src[start:j])))
    # Plain assignment: name = ...; (not ==, =>, and not part of a let).
    for m in re.finditer(r"(?:^|[;{}\s])(\w+)\s*=(?![=>])\s*", masked[a:b]):
        before = masked[:a + m.start(1)].rstrip()
        if before.endswith("let") or before.endswith("const") or before.endswith("mut"):
            continue
        start = a + m.end()
        depth, j = 0, start
        while j < b:
            c = masked[j]
            if c in "([{":
                depth += 1
            elif c in ")]}":
                depth -= 1
            elif c == ";" and depth <= 0:
                break
            j += 1
        out.append((a + m.start(1), m.group(1), literal_value(src[start:j])))
    out.sort(key=lambda e: e[0])
    return out


def visible_bindings(events, fns, pos):
    """name -> fixed text for the bindings in view at pos.

    Only bindings of the innermost function around pos count, and only those
    written before pos; of several bindings of one name, the last one before
    pos wins.
    """
    lo, hi = None, None
    for _, fa, fb in fns:
        if fa <= pos < fb and (lo is None or fa > lo):
            lo, hi = fa, fb
    out = {}
    for at, name, v in events:
        if at >= pos:
            break
        # The binding counts only when it is in the same innermost function as
        # pos: a nested function's binding does not reach the outer function.
        blo, bhi = None, None
        for _, fa, fb in fns:
            if fa <= at < fb and (blo is None or fa > blo):
                blo, bhi = fa, fb
        if (blo, bhi) != (lo, hi):
            continue
        if v is None:
            out.pop(name, None)
        else:
            out[name] = v
    return out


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
        # A bare #[test] or #[cfg(test)] fn at file level: the span is its body,
        # so the fn itself is not found by searching inside the span.
        head = masked[max(0, a - 400):a - 1]
        own = re.search(r"\bfn\s+(\w+)\s*(?:<[^>{};]*>)?\s*\([^{};]*\)\s*(?:->[^{};]*)?$", head)
        if own and masked[a - 1] == "{":
            fns.append((own.group(1), a, b))
        fns += functions(masked, a, b)
        events = fixed_bindings(src, masked, a, b)
        span_fns = functions(masked, a, b)
        for t in re.finditer(TEMP_JOIN, masked[a:b]):
            at = a + t.end()
            if fixed_arg(path, src, at, visible_bindings(events, span_fns, a + t.start())):
                report(a + t.start(), "a test builds a temp folder from a fixed name; use tempfile::tempdir()")
    for name, a, b in fns:
        body = masked[a:b]
        blocks, opens = [], []
        for k, ch in enumerate(body):
            if ch == "{":
                opens.append(k)
            elif ch == "}" and opens:
                blocks.append((opens.pop(), k))
        blocks += [(o, len(body)) for o in opens]

        def block_end(pos):
            """End of the innermost block around pos (the end of the function body at its own level)."""
            best, end = -1, len(body)
            for o, c in blocks:
                if o < pos < c and o > best:
                    best, end = o, c
            return end

        for v in re.finditer(r"(?:\blet\s+(?:mut\s+)?|(?:^|[;{}])\s*)(\w+)\s*=\s*(?:std::)?env::temp_dir\(\)\s*;", body):
            vn = re.escape(v.group(1))
            join_re = re.compile(r"(?:\b" + vn + r"|\b(?:std::path::)?Path(?:Buf)?::(?:new|from)\(\s*&?\s*" + vn + r"\s*\))\s*\.\s*join\(")
            again_re = re.compile(r"(?:^|[;{}\s])(?:let\s+(?:mut\s+)?)?(?P<n>" + vn + r")\s*=(?![=>])\s*")
            # A let binding ends with its block; a plain assignment t = temp_dir()
            # changes the outer variable, so joins after that block still count.
            if re.search(r"\blet\s+(?:mut\s+)?$", body[:v.start(1)]):
                scope_end = block_end(v.start(1))
            else:
                scope_end = len(body)
            for j in join_re.finditer(body, v.end()):
                if j.start() >= scope_end:
                    break
                at = a + j.end()
                # Between the binding and this join, an assignment or a new let of
                # the same name ends the temp_dir() binding when it sits in a block
                # that is still open at the join, unless it assigns temp_dir() again.
                # Walk the assignments and lets of the same name in source order;
                # the last one that still applies at the join decides. A let is
                # block-scoped and stops applying when its block ends. A plain
                # assignment changes the variable itself and keeps applying after
                # its block ends.
                tainted = True
                for r_ in again_re.finditer(body, v.end(), j.start()):
                    is_let = re.search(r"\blet\s+(?:mut\s+)?$", body[:r_.start("n")]) is not None
                    if is_let and block_end(r_.start("n")) <= j.start():
                        continue
                    tainted = re.match(r"\s*(?:std::)?env::temp_dir\(\)", body[r_.end():r_.end() + 80]) is not None
                if not tainted:
                    continue
                if fixed_arg(path, src, at, visible_bindings(fixed_bindings(src, masked, a, b), fns, at)):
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
        # A guard moved to another binding, or into an inner block, is dropped
        # where that binding ends. Track such moves inside the same function.
        def depth_at(pos):
            return body.count("{", 0, pos) - body.count("}", 0, pos)

        def close_of_block(pos):
            """End of the innermost block around pos, or len(body) at function level."""
            depth = 0
            for k in range(pos, len(body)):
                if body[k] == "{":
                    depth += 1
                elif body[k] == "}":
                    if depth == 0:
                        return k
                    depth -= 1
            return len(body)

        owners = {}  # binding -> (position of its let, depth)
        for g in guards:
            if g != "_":
                owners[g] = None
        moved = True
        while moved:
            moved = False
            for m in re.finditer(r"\blet\s+(?:mut\s+)?(\w+)\s*(?::[^=;]+)?=\s*(\w+)\s*;", body):
                new, old = m.group(1), m.group(2)
                if old in owners and new not in owners and new != "_":
                    owners[new] = m.start()
                    moved = True
            for m in re.finditer(r"(?:^|[;{}]\s*)(\w+)\s*=\s*(\w+)\s*;", body):
                new, old = m.group(1), m.group(2)
                if old in owners and new not in owners and new != "_":
                    owners[new] = m.start()
                    moved = True
        for m in re.finditer(r"\blet\s+_\s*(?::[^=;]+)?=\s*(\w+)\s*;", body):
            if m.group(1) in owners:
                report(a + m.start(), f"{name} moves the temp folder guard {m.group(1)} into _ and drops it at once")
        # A guard moved into a Vec is dropped where the Vec is dropped.
        vecs = {}
        for g in list(owners):
            for m in re.finditer(r"\b(\w+)\s*\.\s*push\s*\(\s*" + re.escape(g) + r"\s*\)", body):
                if depth_at(m.start()) == 0:
                    vecs.setdefault(m.group(1), m.start())
            for m in re.finditer(r"\blet\s+(?:mut\s+)?(\w+)\s*(?::[^=;]+)?=\s*vec!\s*\[\s*" + re.escape(g) + r"\s*\]", body):
                if depth_at(m.start()) == 0:
                    vecs.setdefault(m.group(1), m.start())
        for v, at in vecs.items():
            end = close_of_block(at) if depth_at(at) > 0 else len(body)
            if depth_at(at) > 0 and body[end + 1:].strip():
                report(a + at, f"{name} moves a temp folder guard into {v}, which ends before the end of the function")
            for d in re.finditer(r"\bdrop\s*\(\s*" + re.escape(v) + r"\s*\)\s*;|\b" + re.escape(v) + r"\s*\.\s*(?:clear\s*\(\s*\)|drain\s*\([^)]*\)(?:\s*\.\s*\w+\s*\([^)]*\))*)\s*;?", body):
                if body[d.end():].strip():
                    report(a + d.start(), f"{name} drops the temp folder guards in {v} before the end of the function")
        for g, at in owners.items():
            if at is None:
                continue
            # The binding lives until the end of its block. Inside an inner
            # block that is the block's closing brace.
            end = close_of_block(at) if depth_at(at) > 0 else len(body)
            if body[end + 1:].strip():
                report(a + at, f"{name} moves the temp folder guard {g} into a binding that ends before the end of the function")
        for g in owners:
            for d in re.finditer(r"\bdrop\s*\(\s*" + re.escape(g) + r"\s*\)\s*;|\b" + re.escape(g) + r"\s*\.\s*close\s*\(\s*\)", body):
                if g in guards:
                    continue
                tail = re.sub(
                    r"^\s*(?:\.\s*unwrap\(\s*\)|\.\s*expect\([^)]*\)|\?)?\s*;?",
                    "",
                    body[d.end():],
                )
                if tail.strip():
                    report(a + d.start(), f"{name} drops the moved temp folder guard {g} before the end of the function")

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
