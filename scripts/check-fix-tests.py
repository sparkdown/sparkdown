#!/usr/bin/env python3
"""Root-cause check: a bug-fix commit must come with a test that fails without the fix.

    check-fix-tests.py [--range BASE..HEAD | --since-last-tag | --base-ref REF]
                       [--head REV] [--commit SHA ...] [--pr-title TEXT]
                       [--pr-body-file FILE] [--plan] [--workdir DIR]
                       [--timeout SECONDS] [--suite-cmd COMMAND]

What is checked, how the check works and the opt-out are in docs/fix-tests.md.
In short, a non-merge commit is checked when it changes a code path
(src-tauri/src/, frontend/src/, scripts/, .github/workflows/; a symlink or a
path with a control character anywhere counts too), whatever its subject says,
or when its subject starts with "fix:" / "fix(scope):", or it carries a
"Fixes-Test: <test>" trailer, or it is named with --commit. A "refactor:"
commit that changes no test file is exempt when the full suite passes on its
parent and on the commit (--suite-cmd names the suite; the default runs the
script tests, the vitest tests and the Rust tests). For each checked commit the check:

  1. finds the tests the commit added or changed: vitest files (*.test.ts and
     friends), Rust #[test] fns, and shell or Python tests under scripts/tests;
  2. runs just those tests on the parent commit with the new tests applied:
     at least one must fail (a Rust test that does not compile there counts);
  3. runs them on the fix commit: all must pass.

It fails when a fix commit has no test change, when its tests already pass on
the parent, or when they fail on the fix. A "No-Test-Reason: <text>" trailer
skips the check for that commit and is logged loudly.

Exit status: 0 pass, 1 a fix commit failed the check, 2 the check could not
run (missing tool, bad arguments, a run that gave no verdict).

The work happens in a temporary git worktree; the repository checkout is not
touched. Cargo uses CARGO_TARGET_DIR if set, CARGO_BUILD_JOBS defaults to 2,
vitest runs with --maxWorkers=2, and every test run is started with nice -n 19.
"""
import argparse
import atexit
import bisect
import collections
import contextlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True

FIX_SUBJECT_RE = re.compile(r"^fix(\([^)]*\))?!?:\s*\S", re.I)
TS_TEST_RE = re.compile(r"\.(test|spec)\.[cm]?[jt]sx?$")
SCRIPT_TEST_RE = re.compile(r"^scripts/tests/[^/]+\.(sh|py)$")


def trailer(message, name):
    """Value of a "Name: value" trailer line (a leading bullet or quote mark is fine), or None."""
    m = re.search(r"^(?:[^\S\n]|[*>-])*" + re.escape(name) + r":[ \t]*(.*?)[ \t]*$", message, re.I | re.M)
    return m.group(1) if m else None


# Every path is code (and its change needs a test, whatever the commit says) except Markdown files and
# website/whats-new/ (NO_CODE_PREFIXES and NO_CODE_SUFFIXES below, the same list that No-Test-Reason accepts).
REFACTOR_SUBJECT_RE = re.compile(r"^refactor(\([^)]*\))?!?:\s*\S", re.I)

# A dependency bump: every changed path is a lockfile, or a manifest whose only change is a version (of a dependency
# or of the package itself). It goes through the refactor exemption whatever its subject says.
DEP_LOCKFILES = ("Cargo.lock", "package-lock.json")
DEP_MANIFESTS = ("Cargo.toml", "package.json")
CARGO_DEP_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")
NPM_DEP_TABLES = ("dependencies", "devDependencies", "peerDependencies", "optionalDependencies")
# One version or a range: comparators (^ ~ >= <= > < =), a version, and more of them separated by spaces, commas or
# " - " (1.2.3 - 2.0.0). "||" is not allowed: "1.3.0 || >=0" would widen a range to everything.
# The pattern is written so that no two neighbouring parts can match the same text (one way to match each value), which
# keeps matching linear in the length of the value; a pre-release or build part comes only after a full x.y.z, and a
# value longer than SEMVER_MAX_LEN is not a range (LimitedRe).
SEMVER_MAX_LEN = 256
_PART = r"[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*"
_NUM = r"(?:\d+|[xX*])"
_SEMVER_ONE = (rf"(?:(?:\^|~|>=|<=|>|<|=)\s*)?v?(?:\d+(?:\.{_NUM}(?:\.(?:\d+(?:-{_PART})?(?:\+{_PART})?|[xX*]))?)?|[xX*])")
_SEMVER_RANGE = rf"{_SEMVER_ONE}(?:(?:\s*,\s*|\s+-\s+|\s+){_SEMVER_ONE})*"


class LimitedRe:
    """A compiled pattern whose fullmatch refuses a value that is not a string or is longer than limit characters."""

    def __init__(self, pattern, limit=SEMVER_MAX_LEN):
        self.rx, self.limit = re.compile(pattern), limit

    def fullmatch(self, value):
        return self.rx.fullmatch(value) if isinstance(value, str) and len(value) <= self.limit else None


SEMVER_RE = LimitedRe(_SEMVER_RANGE)
NPM_REGISTRY = "https://registry.npmjs.org/"
CARGO_REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"

# The test-only exemption: a commit whose every changed path is one of these test files, and none of them is a
# fixture or helper the gate itself uses (see test_only_blockers). A test file counts only where the default suite
# runs it (scripts/tests/, vitest in frontend/, cargo test in src-tauri/); a *.test.ts under worker/ or e2e/ is not
# run by it. Anything else under scripts/tests/ (a data file, a helper module, a fixtures/ tree) is not a test file.
TEST_ONLY_FILE_RE = re.compile(r"scripts/tests/[^/]+(?:\.sh|_test\.py)|frontend/(?:.*/)?[^/]+\.(?:test|spec)\.ts"
                               r"|src-tauri/tests/(?:[^/]+/)*[^/]+\.rs")
# A directory or file name that marks a fixture or a helper, anywhere in the path.
HELPER_DIRS = {"fixtures", "fixture", "__fixtures__", "__mocks__", "helpers", "helper", "support", "common", "testdata"}
HELPER_FILES = {"conftest.py", "setup.ts", "setuptests.ts", "vitest.setup.ts", "vitest.config.ts", "mod.rs"}
# Tests of the release gate's own scripts. The gate runs the checks these cover (check-fix-tests.py, the ledger
# checks, check-gate-pass.py, release-gate.sh), so a test-only commit must not weaken them without a failing test.
GATE_TESTS = frozenset({
    "scripts/tests/check-fix-tests.sh", "scripts/tests/check_fix_tests_test.py",
    "scripts/tests/rules.sh", "scripts/tests/rules_test.py",
    "scripts/tests/ledger.sh", "scripts/tests/ledger_test.py",
    # Tests of the release pipeline: verify-release, the release checksums, the Linux installer's bundle check,
    # the CI rerun check, the release notes and the site's DMG size.
    "scripts/tests/verify-release.sh", "scripts/tests/verify_release_test.py",
    "scripts/tests/release-checksums.sh", "scripts/tests/install-linux-verify.sh",
    "scripts/tests/ci-rerun-capacity.sh", "scripts/tests/release-notes.sh", "scripts/tests/site-dmg-size.sh",
})


class Change:
    """One changed path. special: a symlink or a submodule, on either side (code even when named .md)."""

    def __init__(self, path, status="M", special=False):
        self.path, self.status, self.special = path, status, special

    def __repr__(self):
        return f"Change({self.path!r}, {self.status!r}, special={self.special})"


def has_control_chars(path):
    return any(ord(c) < 32 or ord(c) == 127 for c in path)


def mask_versions(name, text):
    """A manifest as data with every dependency version and the package version blanked ('*'), or None when it
    cannot be read. Two manifests that are equal after this differ only in versions. A source that is not a
    version (a git URL, a path) is kept as it is, so changing it is not a version change."""
    def blank(value):
        return "*" if isinstance(value, str) and SEMVER_RE.fullmatch(value) else value

    try:
        if name == "package.json":
            doc = json.loads(text)
            if not isinstance(doc, dict):
                return None
            for k in NPM_DEP_TABLES:
                if isinstance(doc.get(k), dict):
                    doc[k] = {n: blank(v) for n, v in doc[k].items()}
            doc["version"] = blank(doc["version"]) if "version" in doc else None
            return doc
        import tomllib
        doc = tomllib.loads(text)
    except (ValueError, ImportError):
        return None

    def tables(d):
        for k in CARGO_DEP_TABLES:
            if isinstance(d.get(k), dict):
                for n, v in list(d[k].items()):
                    if isinstance(v, dict) and "version" in v:
                        v["version"] = blank(v["version"])
                    else:
                        d[k][n] = blank(v)

    tables(doc)
    for t in (doc.get("target") or {}).values():
        if isinstance(t, dict):
            tables(t)
    ws = doc.get("workspace")
    for d in (ws, ws.get("package") if isinstance(ws, dict) else None, doc.get("package")):
        if isinstance(d, dict):
            if d is ws:
                tables(d)
            elif "version" in d:
                d["version"] = blank(d["version"])
    return doc


NPM_MOVING_FIELDS = ("version", "resolved", "integrity")
# A range in a lockfile table or in engines may join alternatives with "||" (SEMVER_RE, for a manifest, does not allow
# it); every alternative must be a semver range, so "^1 || git+https://..." is not one.
ALT_RANGE_RE = LimitedRe(rf"{_SEMVER_RANGE}(?:\s*\|\|\s*{_SEMVER_RANGE})*")


def npm_resolve(packages, key, name):
    """The lockfile path that name resolves to from the package at key: the nearest node_modules/<name> going up
    through the node_modules directories, ending at the top level. None when there is none."""
    base = key
    while True:
        path = (base + "/" if base else "") + "node_modules/" + name
        if path in packages:
            return path
        if not base:
            return None
        i = base.rfind("node_modules/")
        base = base[:i].rstrip("/") if i > 0 else ""


def npm_tables_ok(x, y, key, packages, moved):
    """The dependency tables of the lockfile entry at key before (x) and after (y); moved is the set of lockfile paths
    whose version changes. A value may change only when both sides are semver ranges (a git URL, a path, an alias, a
    dist-tag and the like must stay as they are), and only on the entry of a package that moves, or, on the root
    entry, for a name that resolves to a top-level package that moves. A name may be added or removed only on the
    entry of a package that moves, only when the name resolves to a package that moves, and never on the root entry."""
    root, own = not key, key in moved
    for table in NPM_DEP_TABLES:
        a, b = x.get(table, {}), y.get(table, {})
        if not isinstance(a, dict) or not isinstance(b, dict):
            return False
        for name in set(a) | set(b):
            if name in a and name in b:
                if a[name] == b[name]:
                    continue
                if not all(isinstance(v, str) and ALT_RANGE_RE.fullmatch(v) for v in (a[name], b[name])):
                    return False
                if not (npm_resolve(packages, "", name) in moved if root else own):
                    return False
            else:
                value = a[name] if name in a else b[name]
                if root or not own or npm_resolve(packages, key, name) not in moved \
                        or not (isinstance(value, str) and ALT_RANGE_RE.fullmatch(value)):
                    return False
    return True


def npm_engines_ok(x, y, own_bumped):
    """engines of a package that moves may change their semver ranges; anything else stays as it is."""
    a, b = x.get("engines"), y.get("engines")
    if a == b:
        return True
    if not own_bumped or not isinstance(a, dict) or not isinstance(b, dict) or set(a) != set(b):
        return False
    return all(a[k] == b[k] or all(isinstance(v, str) and ALT_RANGE_RE.fullmatch(v) for v in (a[k], b[k])) for k in a)


def npm_lock_bump_ok(old, new):
    """True when a package-lock.json change only moves existing packages to other versions: no package is added or
    removed, only version, resolved and integrity differ (and, on a package that moves, the semver ranges of its
    dependency tables and engines; on the root entry, the range of a top-level package that moves: npm_tables_ok), no package
    that changes has an install script (one that stays as it is may have one), and every resolved URL is on the
    registry host and names the package and its version."""
    try:
        a, b = json.loads(old), json.loads(new)
        pa, pb = a["packages"], b["packages"]
    except (ValueError, KeyError, TypeError):
        return False
    if not isinstance(pa, dict) or not isinstance(pb, dict) or set(pa) != set(pb):
        return False
    if {k: v for k, v in a.items() if k != "packages"} != {k: v for k, v in b.items() if k != "packages"}:
        return False
    if not all(isinstance(pa[k], dict) and isinstance(pb[k], dict) for k in pa):
        return False
    moved = {key for key in pa if key and pa[key].get("version") != pb[key].get("version")}
    skip = NPM_MOVING_FIELDS + NPM_DEP_TABLES + ("engines",)
    for key in pa:
        x, y = pa[key], pb[key]
        strip = lambda d: {k: v for k, v in d.items() if k not in skip}
        if strip(x) != strip(y):
            return False
        if not npm_tables_ok(x, y, key, pa, moved) or not npm_engines_ok(x, y, key in moved):
            return False
        if x != y and (y.get("hasInstallScript") or x.get("hasInstallScript")):
            return False
        if not key:
            continue
        name = key.split("node_modules/")[-1]
        version = y.get("version")
        if not isinstance(version, str):
            return False
        if "resolved" in y or "resolved" in x:
            if y.get("resolved") != f"{NPM_REGISTRY}{name}/-/{name.split('/')[-1]}-{version}.tgz":
                return False
        if ("integrity" in y) != ("resolved" in y):
            return False
    return True


def cargo_lock_bump_ok(old, new):
    """True when a Cargo.lock change only moves existing packages to other versions: the same package names, the
    same number of entries per name, and only version, checksum and dependency lists differ on a package from the
    crates.io registry. A package with no source (a workspace or path crate) or from another source counts as a
    dependency bump only when it does not change at all, apart from its dependency list."""
    try:
        import tomllib
        a, b = tomllib.loads(old), tomllib.loads(new)
    except (ValueError, ImportError):
        return False
    if {k: v for k, v in a.items() if k != "package"} != {k: v for k, v in b.items() if k != "package"}:
        return False

    def split(doc):
        """(registry packages by name, sorted fixed entries), or None for a list that cannot be read."""
        registry, fixed = collections.defaultdict(list), []
        for p in doc.get("package", []):
            if not isinstance(p, dict) or not isinstance(p.get("name"), str):
                return None
            if p.get("source") == CARGO_REGISTRY:
                registry[p["name"]].append(p)
            else:
                fixed.append(json.dumps({k: v for k, v in p.items() if k != "dependencies"}, sort_keys=True, default=str))
        return registry, sorted(fixed)

    sa, sb = split(a), split(b)
    if sa is None or sb is None or sa[1] != sb[1] or set(sa[0]) != set(sb[0]):
        return False
    for name in sa[0]:
        if len(sa[0][name]) != len(sb[0][name]):
            return False
        for p in sa[0][name] + sb[0][name]:
            if set(p) - {"name", "version", "source", "checksum", "dependencies"}:
                return False
    return True


def is_dependency_bump(repo, unit):
    """True when every changed path is a modified lockfile (Cargo.lock, package-lock.json) or a modified manifest
    (Cargo.toml, package.json) that differs from its parent only in versions."""
    if not unit.changes:
        return False
    for c in unit.changes:
        name = c.path.rsplit("/", 1)[-1]
        if c.special or has_control_chars(c.path) or c.status != "M":
            return False
        if name in DEP_LOCKFILES:
            old, new = show(repo, unit.parent, c.path), show(repo, unit.sha, c.path)
            if old is None or new is None:
                return False
            ok = npm_lock_bump_ok(old, new) if name == "package-lock.json" else cargo_lock_bump_ok(old, new)
            if not ok:
                return False
            continue
        if name not in DEP_MANIFESTS:
            return False
        old, new = show(repo, unit.parent, c.path), show(repo, unit.sha, c.path)
        if old is None or new is None:
            return False
        a, b = mask_versions(name, old), mask_versions(name, new)
        if a is None or b is None or a != b:
            return False
    return True


# A commit by dependabot[bot] that changes only dependency versions in a manifest and/or a lockfile (Cargo.toml,
# Cargo.lock, package.json, package-lock.json). Its lockfile change may be any change, so a bump that adds or drops a
# crate or a package is covered too. It still runs the full suite (refactor_exempt) and is listed as DEPENDABOT EXEMPT.
DEPENDABOT_EMAIL = "49699333+dependabot[bot]@users.noreply.github.com"
DEPENDABOT_KIND = "dependabot bump"
DEPENDABOT_LOCKFILES = DEP_LOCKFILES
DEPENDABOT_MANIFESTS = DEP_MANIFESTS


def dependabot_author(emails):
    """True when there is at least one author email and every one is exactly the dependabot[bot] address. The
    comparison is exact (no case folding, no trimming, no name): a lookalike address does not match."""
    return bool(emails) and all(e == DEPENDABOT_EMAIL for e in emails)


def blank_cargo_versions(doc):
    """doc with the version of every dependency in [dependencies], [dev-dependencies], [build-dependencies], their
    [target.<cfg>.*] forms and [workspace.dependencies] blanked ('*'). The package version is not blanked, and a
    value that is not a version requirement (a git URL, a path) is kept as it is."""
    def blank(value):
        return "*" if isinstance(value, str) and SEMVER_RE.fullmatch(value) else value

    def tables(d):
        for k in CARGO_DEP_TABLES:
            t = d.get(k)
            if isinstance(t, dict):
                for n, v in list(t.items()):
                    if isinstance(v, dict):
                        if "version" in v:
                            v["version"] = blank(v["version"])
                    else:
                        t[n] = blank(v)

    tables(doc)
    for t in (doc.get("target") or {}).values():
        if isinstance(t, dict):
            tables(t)
    ws = doc.get("workspace")
    if isinstance(ws, dict):
        tables(ws)
    return doc


def blank_npm_versions(doc):
    """doc with the range of every dependency in the dependency tables of a package.json blanked ('*'). The package
    version, scripts, engines and everything else are kept as they are."""
    for k in NPM_DEP_TABLES:
        t = doc.get(k)
        if isinstance(t, dict):
            doc[k] = {n: ("*" if isinstance(v, str) and SEMVER_RE.fullmatch(v) else v) for n, v in t.items()}
    return doc


def manifest_versions_only(name, old, new):
    """True when two manifests differ only in the version of dependencies that exist on both sides."""
    try:
        if name == "package.json":
            a, b = json.loads(old), json.loads(new)
            if not isinstance(a, dict) or not isinstance(b, dict):
                return False
            return blank_npm_versions(a) == blank_npm_versions(b)
        import tomllib
        return blank_cargo_versions(tomllib.loads(old)) == blank_cargo_versions(tomllib.loads(new))
    except (ValueError, ImportError):
        return False


def lockfile_readable(name, text):
    """True when a lockfile parses (any change inside it is accepted)."""
    try:
        if name == "package-lock.json":
            return isinstance(json.loads(text), dict)
        import tomllib
        tomllib.loads(text)
        return True
    except (ValueError, ImportError):
        return False


def manifest_lockfile_only(repo, unit):
    """True when every changed path is a modified Cargo.toml or package.json that differs from its parent only in
    dependency versions, or a modified Cargo.lock or package-lock.json that parses. The author is not considered.
    Any other path, a symlink, a new or deleted file, a trailer-marked fix or a commit named with --commit does
    not qualify."""
    if unit.forced or unit.old_rule or not unit.changes:
        return False
    for c in unit.changes:
        name = c.path.rsplit("/", 1)[-1]
        if c.special or has_control_chars(c.path) or c.status != "M":
            return False
        if name not in DEPENDABOT_LOCKFILES + DEPENDABOT_MANIFESTS:
            return False
        old, new = show(repo, unit.parent, c.path), show(repo, unit.sha, c.path)
        if old is None or new is None:
            return False
        if name in DEPENDABOT_LOCKFILES:
            if not (lockfile_readable(name, old) and lockfile_readable(name, new)):
                return False
        elif not manifest_versions_only(name, old, new):
            return False
    return True



def dependabot_bump(repo, unit):
    """True when the unit is by dependabot[bot] (unit.authors) and manifest_lockfile_only holds."""
    return dependabot_author(unit.authors) and manifest_lockfile_only(repo, unit)


# The pull request is checked as one change, because it is squash-merged. A pull request that changes only manifests
# (dependency versions only) and lockfiles is a dependency bump as a whole even when its commits are not all by
# dependabot[bot], for example when a later commit regenerates a lockfile. It gets the same full suite on both sides.
PR_BUMP_KIND = "pull request dependency bump"


def pull_request_bump(repo, unit):
    """True when the unit is the pull request as a whole and every changed path is a modified manifest or lockfile,
    as for a bump by dependabot[bot]."""
    return unit.label == "pull request" and manifest_lockfile_only(repo, unit)


# A squash merge lands a pull request as one commit whose subject is the pull request title. A commit by a person
# whose subject is a dependency bump (build(deps): or build(deps-dev):) and whose every changed path is a modified
# manifest (dependency versions only) or a modified lockfile gets the same full suite on both sides, so a squash
# merge of such a pull request passes on main as the pull request did. Any other subject keeps the normal rule.
DEPS_SUBJECT_RE = re.compile(r"^build\(deps(?:-dev)?\):\s*\S")
COMMIT_BUMP_KIND = "dependency bump commit"


def deps_subject_bump(repo, unit):
    """True when the unit is a single commit whose subject is build(deps): or build(deps-dev): and
    manifest_lockfile_only holds. The author is not considered."""
    subject = unit.message.splitlines()[0] if unit.message.strip() else ""
    return unit.label == "commit" and bool(DEPS_SUBJECT_RE.match(subject)) and manifest_lockfile_only(repo, unit)


# A workflow action pin update: every changed path is a modified workflow file directly under .github/workflows/
# (*.yml or *.yaml), both files have the same number of lines, and every line that differs is a "uses:" line on both
# sides that names the same action (owner/repo, or owner/repo/subpath) pinned to a full 40-hex commit SHA, where only
# the SHA and the optional trailing comment ("# v5.0.1") differ. The indentation, the "- " and the spacing stay as
# they are. The line must also be a real mapping entry jobs.<id>.steps[*].uses or jobs.<id>.uses in both versions
# (see workflow_uses_lines), not a "uses:" line inside a scalar, a comment or another key. Any other changed line (run:, env:, permissions:, name:, a trigger, a tag or branch ref, a quoted value,
# a local or docker action), a line added or removed, a file added, deleted or renamed, a mode change, or any other
# path makes it an ordinary change. It goes through the refactor exemption (the full suite on the parent and on the
# commit) whatever its subject says, so a squash commit on main is judged like the pull request was.
WORKFLOW_PIN_KIND = "workflow action pin update"
WORKFLOW_PATH_RE = re.compile(r"^\.github/workflows/[^/]+\.ya?ml$")
USES_PIN_RE = re.compile(
    r"(?P<head>[ ]*(?:-[ ]+)?)uses:(?P<gap>[ ]+)"
    r"(?P<action>[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)*/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)*)"
    r"@(?P<sha>[0-9a-f]{40})"
    r"(?P<comment>[ ]+#[^\r\n]*)?")


BLOCK_HEADER_RE = re.compile(r"^[|>](?:[1-9][+-]?|[+-][1-9]?)?(?:[ ]+#.*)?$")
KEY_RE = re.compile(r"(?P<key>[A-Za-z0-9_][A-Za-z0-9_.\-/]*)[ ]*:(?:[ ]+(?P<val>.*))?$")


class _YamlStop(Exception):
    pass


def _indent(line):
    n = 0
    while n < len(line) and line[n] == " ":
        n += 1
    if n < len(line) and line[n] == "\t":
        raise _YamlStop("tab")
    return n


def _blank_or_comment(s):
    t = s.strip()
    return t == "" or t.startswith("#")


def _value_kind(val):
    v = (val or "").strip()
    if v == "" or v.startswith("#"):
        return "empty"
    if BLOCK_HEADER_RE.match(v):
        return "block"
    if v[0] in "'\"":
        return "quote"
    if v[0] in "[{":
        return "flow"
    if v[0] in "&*!%@" or v[0] == "`":
        raise _YamlStop("unsupported node")
    return "plain"


def _quote_end(text, quote):
    i, n = 0, len(text)
    while i < n:
        c = text[i]
        if quote == "'":
            if c == "'":
                if i + 1 < n and text[i + 1] == "'":
                    i += 2
                    continue
                return i + 1
        else:
            if c == "\\":
                i += 2
                continue
            if c == '"':
                return i + 1
        i += 1
    return None


def _flow_step(text, state):
    i, n = 0, len(text)
    while i < n:
        c = text[i]
        q = state[1]
        if q:
            if q == "'":
                if c == "'":
                    if i + 1 < n and text[i + 1] == "'":
                        i += 2
                        continue
                    state[1] = None
            else:
                if c == "\\":
                    i += 2
                    continue
                if c == '"':
                    state[1] = None
            i += 1
            continue
        if c in "'\"":
            state[1] = c
        elif c in "[{":
            state[0] += 1
        elif c in "]}":
            state[0] -= 1
            if state[0] <= 0:
                rest = text[i + 1:].strip()
                if rest and not rest.startswith("#"):
                    raise _YamlStop("text after flow")
                return True
        elif c == "#" and (i == 0 or text[i - 1].isspace()):
            # A comment runs to the end of the line; nothing in it changes the flow collection.
            break
        i += 1
    return False


def _explicit(val, parent):
    m = re.match(r"^[|>](?:([1-9])[+-]?|[+-]([1-9]))?", val.strip())
    d = (m.group(1) or m.group(2)) if m else None
    return parent + int(d) if d else None


def _allowed(path):
    if len(path) == 3 and path[0] == "jobs" and isinstance(path[1], str) and path[2] == "uses":
        return True
    return (len(path) == 5 and path[0] == "jobs" and isinstance(path[1], str) and path[2] == "steps"
            and isinstance(path[3], int) and path[4] == "uses")


def _workflow_uses_lines(text):
    lines = text.split("\n")
    found = set()
    stack = []          # frames
    pending = None      # (path, key_indent) when the last entry had an empty value
    cont = None
    started = False

    def value_after(val, node_indent, path):
        nonlocal pending, cont
        kind = _value_kind(val)
        if kind == "empty":
            pending = (path, node_indent)
        elif kind == "block":
            cont = ["block", node_indent, _explicit(val, node_indent)]
        elif kind == "quote":
            v = val.strip()
            end = _quote_end(v[1:], v[0])
            if end is None:
                cont = ["quote", v[0]]
            else:
                rest = v[1 + end:].strip()
                if rest and not rest.startswith("#"):
                    raise _YamlStop("text after quote")
        elif kind == "flow":
            state = [0, None]
            if not _flow_step(val.strip(), state):
                cont = ["flow", state]
        else:
            cont = ["plain", node_indent]

    i = 0
    while i < len(lines):
        raw = lines[i].rstrip("\r")
        if cont is not None:
            k = cont[0]
            if k == "block":
                if raw.strip() == "":
                    i += 1
                    continue
                ind = _indent(raw)
                if ind > cont[1]:
                    if cont[2] is None:
                        cont[2] = ind
                    elif ind < cont[2]:
                        raise _YamlStop("block indent")
                    i += 1
                    continue
                cont = None
            elif k == "plain":
                if raw.strip() == "":
                    i += 1
                    continue
                ind = _indent(raw)
                if ind > cont[1]:
                    i += 1
                    continue
                cont = None
            elif k == "quote":
                end = _quote_end(raw, cont[1])
                if end is None:
                    i += 1
                    continue
                rest = raw[end:].strip()
                if rest and not rest.startswith("#"):
                    raise _YamlStop("text after quote")
                cont = None
                i += 1
                continue
            elif k == "flow":
                if _flow_step(raw, cont[1]):
                    cont = None
                i += 1
                continue

        if _blank_or_comment(raw):
            i += 1
            continue
        if raw.startswith("%"):
            raise _YamlStop("directive")
        if raw.strip() in ("---", "..."):
            if raw.strip() == "---" and not started:
                i += 1
                continue
            raise _YamlStop("marker")

        ind = _indent(raw)
        body = raw[ind:]
        is_seq = body == "-" or body.startswith("- ")

        if not started:
            stack.append({"kind": "seq" if is_seq else "map", "indent": ind, "path": (), "count": 0})
            started = True
        else:
            opened = False
            if pending is not None:
                p_path, p_indent = pending
                pending = None
                if ind > p_indent or (ind == p_indent and is_seq):
                    stack.append({"kind": "seq" if is_seq else "map", "indent": ind, "path": p_path, "count": 0})
                    opened = True
            if not opened:
                while stack:
                    top = stack[-1]
                    if ind > top["indent"]:
                        break
                    if ind == top["indent"] and ((top["kind"] == "seq") == is_seq or (top["kind"] == "map" and is_seq)):
                        if top["kind"] == "map" and is_seq:
                            break
                        break
                    stack.pop()
                if not stack:
                    raise _YamlStop("dedent")
                top = stack[-1]
                if ind != top["indent"]:
                    raise _YamlStop("indent mismatch %d" % i)
                if is_seq and top["kind"] == "map":
                    raise _YamlStop("seq without owner")
                if not is_seq and top["kind"] == "seq":
                    raise _YamlStop("key at seq indent")

        top = stack[-1]
        if is_seq:
            if top["kind"] != "seq" or top["indent"] != ind:
                raise _YamlStop("seq")
            idx = top["count"]
            top["count"] += 1
            item_path = top["path"] + (idx,)
            after = body[1:]
            if after.strip() == "" or after.strip().startswith("#"):
                pending = (item_path, ind)
                i += 1
                continue
            sp = len(after) - len(after.lstrip(" "))
            if sp == 0:
                raise _YamlStop("dash")
            col = ind + 1 + sp
            item = after[sp:]
            if item == "-" or item.startswith("- "):
                raise _YamlStop("nested dash")
            m = KEY_RE.match(item)
            if m:
                stack.append({"kind": "map", "indent": col, "path": item_path, "count": 0})
                key = m.group("key")
                path = item_path + (key,)
                if key == "uses" and _allowed(path):
                    found.add(i)
                value_after(m.group("val"), col, path)
            else:
                kind = _value_kind(item)
                if kind == "block":
                    cont = ["block", ind, None]
                elif kind == "quote":
                    end = _quote_end(item[1:], item[0])
                    if end is None:
                        cont = ["quote", item[0]]
                elif kind == "flow":
                    state = [0, None]
                    if not _flow_step(item, state):
                        cont = ["flow", state]
                else:
                    cont = ["plain", ind]
            i += 1
            continue

        if top["kind"] != "map" or top["indent"] != ind:
            raise _YamlStop("map entry %d" % i)
        m = KEY_RE.match(body)
        if not m:
            raise _YamlStop("not a key line %d: %r" % (i, body))
        key = m.group("key")
        path = top["path"] + (key,)
        if key == "uses" and _allowed(path):
            found.add(i)
        value_after(m.group("val"), ind, path)
        i += 1
    return found


def workflow_uses_lines(text):
    """Line numbers (0-based) of the block mapping entries "uses:" at jobs.<id>.uses or jobs.<id>.steps[<n>].uses.
    A "uses:" line inside a block scalar (|, |-, |+, >, >-, >+), a quoted scalar that spans lines, a flow collection,
    a plain scalar that continues on the next line, or under any other key is not included. A file that uses a
    construct this reader does not follow (an anchor, an alias, a tag, a quoted or complex key, a tab for
    indentation, a second document) gives an empty set."""
    try:
        return _workflow_uses_lines(text)
    except _YamlStop:
        return set()


def pin_lines_in_uses_entries(old, new):
    """True when every line that differs between old and new is a "uses:" entry of a step or of a job that calls a
    reusable workflow, in both versions (see workflow_uses_lines)."""
    old_ok, new_ok = workflow_uses_lines(old), workflow_uses_lines(new)
    for i, (x, y) in enumerate(zip(old.split("\n"), new.split("\n"))):
        if x != y and (i not in old_ok or i not in new_ok):
            return False
    return True


def uses_pin(line):
    """(head, gap, action, sha, comment) of a line that is a "uses:" step pinned to a 40-hex commit SHA, or None."""
    m = USES_PIN_RE.fullmatch(line)
    if not m:
        return None
    action = m.group("action")
    if any(part in ("", ".", "..") for part in action.split("/")):
        return None
    return m.group("head"), m.group("gap"), action, m.group("sha"), m.group("comment") or ""


def pin_lines_only(old, new):
    """True when old and new have the same lines except for "uses:" pin lines, and at least one pin (its SHA)
    changed. Lines are compared one by one, so a line added, removed or moved shows up as a changed line."""
    a, b = old.split("\n"), new.split("\n")
    if len(a) != len(b):
        return False
    moved = False
    for x, y in zip(a, b):
        if x == y:
            continue
        px, py = uses_pin(x), uses_pin(y)
        if px is None or py is None:
            return False
        if (px[0], px[1], px[2]) != (py[0], py[1], py[2]):
            return False
        if px[3] == py[3]:
            return False
        moved = True
    return moved


def regular_file_modes(repo, unit, path):
    """True when path is a regular file (mode 100644) on both sides of the unit."""
    for rev in (unit.parent, unit.sha):
        out = git(repo, "ls-tree", "-z", rev, "--", path)
        entry = out.split("\0")[0]
        if not entry.startswith("100644 blob "):
            return False
    return True


def workflow_pin_update(repo, unit):
    """True when every changed path of the unit is a modified workflow file under .github/workflows/ whose only
    changes are action pin updates (see pin_lines_only)."""
    if not unit.changes:
        return False
    for c in unit.changes:
        if c.special or has_control_chars(c.path) or c.status != "M" or not WORKFLOW_PATH_RE.match(c.path):
            return False
        if not regular_file_modes(repo, unit, c.path):
            return False
        old, new = show(repo, unit.parent, c.path), show(repo, unit.sha, c.path)
        if old is None or new is None or not pin_lines_only(old, new):
            return False
        if not pin_lines_in_uses_entries(old, new):
            return False
    return True


def gate_support_reason(path):
    """Why a path is not covered by the test-only exemption although it may sit among tests: a fixture or helper
    (scripts/tests/fixtures/gate-pass/ holds the recorded answers that check-gate-pass.py is tested against),
    a file under scripts/tests/ that is not a test script, or a test of the gate's own scripts. None otherwise."""
    parts = path.split("/")
    if any(d.lower() in HELPER_DIRS for d in parts[:-1]) or parts[-1].lower() in HELPER_FILES:
        return "a fixture or helper"
    if path.startswith("scripts/tests/") and not re.fullmatch(r"scripts/tests/[^/]+(\.sh|_test\.py)", path):
        return "a fixture or helper the gate uses (scripts/tests/ keeps only test scripts)"
    if path in GATE_TESTS:
        return "a test of the gate's own scripts"
    return None


def test_only_blockers(changes, rust_ok=None):
    """[(path, why)] for every changed path that keeps a commit from being test-only. Empty (and changes not
    empty) means every changed path is a test file that the gate does not itself depend on. rust_ok(path), when
    given, says whether a modified .rs file changes only lines inside test-only cfg modules (see
    rust_changes_only_in_test_mods); such a file counts as a test file."""
    out = []
    for c in changes:
        if c.special or has_control_chars(c.path):
            out.append((c.path, "a symlink, a submodule or a path with a control character"))
        else:
            why = gate_support_reason(c.path)
            if why:
                out.append((c.path, why))
            elif not TEST_ONLY_FILE_RE.fullmatch(c.path):
                if rust_ok is not None and c.status == "M" and c.path.endswith(".rs") and rust_ok(c.path):
                    continue
                out.append((c.path, "not a test file"))
    return out


def rust_test_mod_paths(changes, rust_ok):
    """The modified .rs files outside the test directories that test_only_blockers accepts for rust_ok."""
    return [c.path for c in changes if c.status == "M" and c.path.endswith(".rs") and not TEST_ONLY_FILE_RE.fullmatch(c.path)
            and not c.special and not has_control_chars(c.path) and not gate_support_reason(c.path) and rust_ok(c.path)]


# main's head before the path rule of this change (#284) came in. A commit at or before it is judged by the rule that
# was in force then: a commit was checked only when its subject starts with fix: or it has a Fixes-Test trailer, and it
# got none of the exemptions. Hardcoded like RUN_FAILURE_SINCE, with no override.
PATH_RULE_SINCE = "efc480d21cf6580895d0054fd65780fa9a0600d9"


def before_path_rule(repo, sha, since=PATH_RULE_SINCE):
    """True when sha is since or an ancestor of it: the commit is judged by the rule from before the path rule. A
    cutoff that is not in this clone counts nothing as old, so the new rule applies."""
    if not since:
        return False
    if subprocess.run(["git", "-C", repo, "cat-file", "-e", since + "^{commit}"], capture_output=True).returncode != 0:
        return False
    return subprocess.run(["git", "-C", repo, "merge-base", "--is-ancestor", sha, since], capture_output=True).returncode == 0


def classify(message, changes=(), forced=False, old_rule=False):
    """Return (is_checked, why, fixes_test, no_test_reason). A commit is checked because of what it changes
    (code_paths), not because of its subject; the subject fix: and a Fixes-Test trailer still check it."""
    subject = message.splitlines()[0] if message.strip() else ""
    fixes_test = trailer(message, "Fixes-Test")
    reason = trailer(message, "No-Test-Reason")
    guarded = code_paths(changes)
    if forced:
        why = "named with --commit"
    elif FIX_SUBJECT_RE.match(subject):
        why = "subject starts with fix:"
    elif fixes_test is not None:
        why = "has a Fixes-Test trailer"
    elif guarded and not old_rule:
        why = "changes " + ", ".join(guarded[:3]) + (" ..." if len(guarded) > 3 else "")
    else:
        return False, "not checked", fixes_test, reason
    return True, why, fixes_test, reason


# ------------------------------------------------------------------ git

class GitError(Exception):
    pass


def git(repo, *args, check=True):
    p = subprocess.run(["git", "-C", repo, *args], capture_output=True, text=True)
    if check and p.returncode != 0:
        raise GitError(f"git {' '.join(args)}: {p.stderr.strip() or p.stdout.strip()}")
    return p.stdout


def changed_files(repo, parent, sha):
    """The changes from parent to sha as Change objects. git diff -z gives NUL-separated, unquoted paths, so a
    path with a space, a quote or a newline stays one path."""
    out = git(repo, "diff", "--raw", "-z", "--no-renames", "--no-abbrev", parent, sha)
    parts = out.split("\0")
    changes, i = [], 0
    while i + 1 < len(parts) and parts[i].startswith(":"):
        meta = parts[i][1:].split()
        old_mode, new_mode, status = meta[0], meta[1], meta[4][0]
        changes.append(Change(parts[i + 1], status, bool({old_mode, new_mode} & {"120000", "160000"})))
        i += 2
    return changes


def show(repo, rev, path):
    p = subprocess.run(["git", "-C", repo, "show", f"{rev}:{path}"], capture_output=True, text=True)
    return p.stdout if p.returncode == 0 else None


# -------------------------------------------------- Rust test discovery

def rust_mask(src):
    """The source with comments and string/char literal contents blanked (same length, same newlines)."""
    out, i, n = list(src), 0, len(src)

    def blank(a, b):
        for k in range(a, b):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        if src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            blank(i, j)
            i = j
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            blank(i, j)
            i = j
        else:
            m = re.compile(r'b?r(#*)"').match(src, i) if (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")) else None
            if m:
                end = src.find('"' + m.group(1), m.end())
                j = n if end < 0 else end + 1 + len(m.group(1))
                blank(i, j)
                i = j
            elif src[i] == '"':
                j = i + 1
                while j < n and src[j] != '"':
                    j += 2 if src[j] == "\\" else 1
                blank(i, min(j + 1, n))
                i = j + 1
            elif src[i] == "'":
                m = re.compile(r"'(\\.[^']*|[^\\'])'").match(src, i)
                if m:
                    blank(i, m.end())
                    i = m.end()
                else:
                    i += 1  # a lifetime
            else:
                i += 1
    return "".join(out)


def match_brace(masked, open_idx):
    depth = 0
    for k in range(open_idx, len(masked)):
        if masked[k] == "{":
            depth += 1
        elif masked[k] == "}":
            depth -= 1
            if depth == 0:
                return k
    return -1


ATTRS = r"(?:\s*#\[[^\]]*\])*\s*"
TEST_FN_RE = re.compile(r"#\[\s*test\s*\]" + ATTRS + r"(?:pub\s+)?(?:async\s+)?fn\s+(\w+)")
# A module marked #[cfg(...)] whose condition mentions the word "test" (it is test code only if
# the condition needs it, see cfg_requires_test). The lookahead keeps
# every other #[cfg(...)] from starting a match (the scan stops at a #, so an unclosed one can't
# run on to the end of the file); cfg_requires_test() then reads the condition.
CFG_TEST_MOD_RE = re.compile(
    r"#\[\s*cfg\s*\((?=[^\]#]*\btest\b)([^\]#]*)\)\s*\]" + ATTRS + r"(?:pub\s+)?mod\s+\w+\s*\{")
CFG_TOKEN_RE = re.compile(r'[A-Za-z_][A-Za-z0-9_]*|[(),=]|"[^"]*"')


def cfg_requires_test(cond):
    """Whether a cfg condition (the text inside cfg( ... )) is true only in a test build: test
    itself, all(...) with a term that needs test, any(...) whose every term needs test. Code under
    any(test, unix) also builds outside tests, and not(...), other names (testing) and values
    (feature = "test") don't need test, so none of those count."""
    tokens = CFG_TOKEN_RE.findall(cond)
    stack = []      # [name, value, terms] for each open all( / any( / not( / other(
    result = False
    for i, tok in enumerate(tokens):
        nxt = tokens[i + 1] if i + 1 < len(tokens) else ""
        if tok == ")":
            if not stack:
                break
            name, value, terms = stack.pop()
            truth = value if name == "all" else (value and terms > 0 if name == "any" else False)
        elif tok[0].isalpha() or tok[0] == "_":
            if nxt == "(":
                stack.append([tok, tok == "any", 0])
                continue
            truth = tok == "test" and nxt != "="
        else:
            continue
        if stack:
            top = stack[-1]
            top[2] += 1
            if top[0] == "all":
                top[1] = top[1] or truth
            elif top[0] == "any":
                top[1] = top[1] and truth
        else:
            result = result or truth
    return result


def rust_tests(src):
    """Return (test_fns {name: text}, test_regions [(first_line, last_line)])."""
    masked = rust_mask(src)
    fns, regions = {}, []

    def lines(a, b):
        return src.count("\n", 0, a) + 1, src.count("\n", 0, b) + 1

    for m in CFG_TEST_MOD_RE.finditer(masked):
        if not cfg_requires_test(m.group(1)):
            continue
        end = match_brace(masked, m.end() - 1)
        if end > 0:
            regions.append(lines(m.start(), end))
    for m in TEST_FN_RE.finditer(masked):
        brace = masked.find("{", m.end())
        end = match_brace(masked, brace) if brace >= 0 else -1
        if end > 0:
            fns[m.group(1)] = fns.get(m.group(1), "") + src[m.start():end + 1]
            regions.append(lines(m.start(), end))
    return fns, regions


def in_regions(line, regions):
    return any(a <= line <= b for a, b in regions)


def brace_pairs(masked):
    """{open index: close index} for every matched { in the masked source, in one pass."""
    pairs, stack = {}, []
    for k, ch in enumerate(masked):
        if ch == "{":
            stack.append(k)
        elif ch == "}" and stack:
            pairs[stack.pop()] = k
    return pairs


def rust_test_mod_lines(src):
    """One bool per line (split on \\n): whether the line sits in a test-only cfg module (the attribute line
    through the closing brace), found by the rule of rust_tests: CFG_TEST_MOD_RE and cfg_requires_test. A module
    that shares a line with other code, or whose braces don't match, is left out. Linear in the source."""
    masked = rust_mask(src)
    pairs = brace_pairs(masked)
    starts = [0] + [i + 1 for i, ch in enumerate(masked) if ch == "\n"]
    flags = [0] * (len(starts) + 1)
    for m in CFG_TEST_MOD_RE.finditer(masked):
        end = pairs.get(m.end() - 1)
        if end is None or not cfg_requires_test(m.group(1)):
            continue
        first, last = bisect.bisect_right(starts, m.start()) - 1, bisect.bisect_right(starts, end) - 1
        before = masked[starts[first]:m.start()]
        after = masked[end + 1:starts[last + 1] - 1 if last + 1 < len(starts) else len(masked)]
        if before.strip() or after.strip():
            continue
        flags[first] += 1
        flags[last + 1] -= 1
    out, depth = [], 0
    for i in range(len(starts)):
        depth += flags[i]
        out.append(depth > 0)
    return out


def rust_changes_only_in_test_mods(old, new):
    """True when old and new differ only on lines inside test-only cfg modules: with those lines taken out, the two
    texts are the same. So every changed line (every hunk of a diff) is test code, and the code outside the test
    modules, including each module's place, is untouched. A hunk that moves a module boundary, or adds, removes or
    changes the cfg line so that a module starts or stops being test-only, changes the outside text and fails."""
    if old is None or new is None or old == new:
        return False

    def outside(src):
        return [line for line, inside in zip(src.split("\n"), rust_test_mod_lines(src)) if not inside]
    return outside(old) == outside(new)


def rust_file_changes_only_in_test_mods(repo, parent, sha, path):
    return rust_changes_only_in_test_mods(show(repo, parent, path), show(repo, sha, path))


HUNK_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@", re.M)


def rust_overlay(old, new, diff_text, all_test_code=False):
    """Return (old text with only the hunks that touch test code applied, changed test fn names)."""
    old_fns, old_regions = rust_tests(old) if old else ({}, [])
    new_fns, new_regions = rust_tests(new)
    names = sorted(n for n, t in new_fns.items() if old_fns.get(n) != t)
    if not old:
        return new, names
    lines = old.splitlines(keepends=True)
    new_lines = new.splitlines(keepends=True)
    hunks = []
    for m in HUNK_RE.finditer(diff_text):
        a, b = int(m.group(1)), int(m.group(2) if m.group(2) is not None else 1)
        c, d = int(m.group(3)), int(m.group(4) if m.group(4) is not None else 1)
        new_ok = all(all_test_code or in_regions(k, new_regions) for k in range(c, c + d))
        old_ok = all(all_test_code or in_regions(k, old_regions) for k in range(a, a + b))
        if new_ok and old_ok:
            hunks.append((a, b, c, d))
    for a, b, c, d in sorted(hunks, reverse=True):
        start = a if b == 0 else a - 1
        lines[start:start + b] = new_lines[c - 1:c - 1 + d] if d else []
    return "".join(lines), names


# ------------------------------------------------------ run evaluation

def eval_vitest(report, exit_code):
    """report: the parsed --reporter=json output or None. Return (status, failing names, detail)."""
    if not isinstance(report, dict):
        return "error", [], f"vitest wrote no report (exit {exit_code})"
    results = report.get("testResults") or []
    failing = []
    for r in results:
        bad = [a.get("fullName") or a.get("title") for a in r.get("assertionResults", []) if a.get("status") == "failed"]
        failing += bad
        if r.get("status") == "failed" and not bad:
            failing.append(f"{r.get('name', '?')} (file did not load or run)")
    failed = report.get("numFailedTests", 0) or report.get("numFailedTestSuites", 0) or failing
    if failed:
        return "failed", failing, f"{report.get('numFailedTests', 0)} test(s) failing"
    if exit_code == 0 and report.get("numTotalTests", 0) > 0:
        return "passed", [], f"{report['numPassedTests']} test(s) pass"
    return "error", [], f"no verdict (exit {exit_code}, {report.get('numTotalTests', 0)} tests)"


COMPILE_ERR_RE = re.compile(r"^error(?:\[E\d+\])?:[^\n]*\n\s*--> (?:\S*/)?(?:src|tests)/", re.M)
TEST_LINE_RE = re.compile(r"^test (\S+) \.\.\. (ok|FAILED|ignored)", re.M)

# Fix commits that are not ancestors of this commit (main when the rule came
# in) need at least one test that runs on the parent and fails on an assertion
# there, and may use No-Test-Reason only when they change no code. For them a
# Rust test that does not compile, a test file that does not load, an import
# error or a crash does not count by itself. Older commits keep the earlier
# rules and are not rechecked.
RUN_FAILURE_SINCE = "12a690156b1739b78bf522df6642f3c2ff97dd91"

# What needs no test: documentation only. No-Test-Reason is allowed when every
# changed path is a Markdown file anywhere (*.md, CHANGELOG.md and docs/**/*.md
# included) or website/whats-new/**. Every other path (packaging/, frontend/
# outside src/, website/ outside whats-new/, e2e/, .cursor/, .github/, and
# non-Markdown files under docs/ such as docs/release-ledger.tsv or images)
# counts as code and needs a test.
NO_CODE_PREFIXES = ("website/whats-new/",)
NO_CODE_SUFFIXES = (".md",)


def code_paths(paths):
    """The paths in the list that need a test: everything except documentation (see NO_CODE_PREFIXES).
    Items are path strings or Change objects. A symlink or submodule is code even when named .md, and so is a
    path with a control character."""
    out = []
    for item in paths:
        path, special = (item.path, item.special) if isinstance(item, Change) else (item, False)
        if special or has_control_chars(path) or not (path.startswith(NO_CODE_PREFIXES) or path.endswith(NO_CODE_SUFFIXES)):
            out.append(path)
    return out


# A failed assert!, assert_eq! or assert_ne! (also debug_assert*). A panic from unwrap, expect, an index,
# todo!() or panic!() is not an assertion failure. Older cargo prints the message on the panicked line
# ('assertion ...'), newer cargo on the next one. An assert! with its own message prints only that
# message, so it does not count either; put the comparison in assert_eq!.
PANIC_RE = re.compile(r"panicked at (?:'|[^\n]*\n)\s*assertion\b")


def cargo_ran_failures(output, names):
    """Named tests that cargo ran, reported FAILED and whose output shows a failed assertion (see PANIC_RE).
    A compile error runs nothing, so it gives none; neither does a test that panicked some other way."""
    output = ANSI_RE.sub("", output)
    failed = {p for p, res in TEST_LINE_RE.findall(output) if res == "FAILED"}
    sections = {}
    for m in re.finditer(r"^---- (\S+) stdout ----\n(.*?)(?=^---- \S+ stdout ----$|^failures:$|\Z)", output, re.M | re.S):
        sections[m.group(1)] = m.group(2)
    return sorted({p.rsplit("::", 1)[-1] for p in failed if PANIC_RE.search(sections.get(p, ""))} & set(names))


ASSERTION_RE = re.compile(r"\bAssertionError\b")


def vitest_ran_failures(report):
    """Tests vitest ran that failed on an assertion (AssertionError, what expect() throws).
    A file that did not load, or a test that threw some other error (TypeError, ReferenceError), gives none."""
    if not isinstance(report, dict):
        return []
    return [a.get("fullName") or a.get("title") for r in report.get("testResults") or []
            for a in r.get("assertionResults", []) if a.get("status") == "failed"
            and any(ASSERTION_RE.search(m or "") for m in a.get("failureMessages") or [])]


UNITTEST_FAILURES_RE = re.compile(r"^FAILED \((?:[^)]*, )?failures=\d+", re.M)
SCRIPT_CRASH_RE = re.compile(r"syntax error|command not found|unbound variable|No such file or directory|"
                             r"ModuleNotFoundError|ImportError|SyntaxError|NameError|Segmentation fault|core dumped")


def script_ran_failure(path, code, output):
    """True when a script test ran and failed on what it checks: exit status 1 and, for Python,
    unittest's "FAILED (failures=N" or an AssertionError. A crash (syntax error, missing
    command, import error, a signal) does not count."""
    if code != 1:
        return False
    if UNITTEST_FAILURES_RE.search(output):
        return True
    if path.endswith(".py"):
        return bool(re.search(r"^AssertionError", output, re.M)) and not SCRIPT_CRASH_RE.search(output)
    return not SCRIPT_CRASH_RE.search(output)


ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")


def eval_cargo(output, exit_code, names):
    output = ANSI_RE.sub("", output)
    seen = {}
    for path, res in TEST_LINE_RE.findall(output):
        seen.setdefault(path.rsplit("::", 1)[-1], []).append(res)
    failing = sorted(n for n in names if "FAILED" in seen.get(n, []))
    if failing:
        return "failed", failing, f"{len(failing)} test(s) failing"
    if exit_code != 0 and COMPILE_ERR_RE.search(output):
        return "failed", list(names), "does not compile"
    missing = [n for n in names if not seen.get(n)]
    ignored = [n for n in names if seen.get(n) and "ok" not in seen[n]]
    if exit_code == 0 and not missing and not ignored:
        return "passed", [], f"{len(names)} test(s) pass"
    if missing or ignored:
        return "error", [], "did not run: " + ", ".join(missing + ignored)
    return "error", [], f"no verdict (exit {exit_code})"


# ----------------------------------------------------------- the check

class Unit:
    def __init__(self, label, sha, parent, message, forced=False, changes=None, old_rule=False, authors=()):
        self.label, self.sha, self.parent, self.message, self.forced = label, sha, parent, message, forced
        self.changes = changes if changes is not None else []
        self.old_rule = old_rule
        self.authors = tuple(authors)  # author emails of the commit (of every commit of a pull request)


class Tests:
    """What a fix commit changed in tests, grouped by the runner that runs them."""

    def __init__(self):
        self.ts = {}      # package dir -> [test files]
        self.rust = {}    # crate dir -> {"names": [...], "files": {path: patched parent text}}
        self.scripts = []  # script test files

    def empty(self):
        return not (self.ts or self.rust or self.scripts)

    def describe(self):
        out = []
        for d, fs in sorted(self.ts.items()):
            out += [f"vitest {f}" for f in fs]
        for d, c in sorted(self.rust.items()):
            out += [f"rust {n}" for n in c["names"]]
        out += [f"script {f}" for f in self.scripts]
        return out


def package_dir(repo, rev, path):
    d = os.path.dirname(path)
    while True:
        if show(repo, rev, (d + "/" if d else "") + "package.json") is not None:
            return d
        if not d:
            return None
        d = os.path.dirname(d)


def crate_dir(repo, rev, path):
    d = os.path.dirname(path)
    while True:
        if show(repo, rev, (d + "/" if d else "") + "Cargo.toml") is not None:
            return d
        if not d:
            return None
        d = os.path.dirname(d)


def find_tests(repo, unit):
    t = Tests()
    for change in changed_files(repo, unit.parent, unit.sha):
        status, path = change.status, change.path
        if status not in ("A", "M") or change.special:
            continue
        if TS_TEST_RE.search(path):
            pkg = package_dir(repo, unit.sha, path)
            if pkg is not None:
                t.ts.setdefault(pkg, []).append(path)
        elif SCRIPT_TEST_RE.match(path):
            t.scripts.append(path)
        elif path.endswith(".rs"):
            crate = crate_dir(repo, unit.sha, path)
            if crate is None:
                continue
            new = show(repo, unit.sha, path) or ""
            old = show(repo, unit.parent, path) if status == "M" else None
            diff = git(repo, "diff", "-U0", "--no-color", "--no-renames", unit.parent, unit.sha, "--", path)
            in_tests_dir = "/tests/" in "/" + path[len(crate) + 1:] if crate else path.startswith("tests/")
            patched, names = rust_overlay(old, new, diff, all_test_code=in_tests_dir)
            if names:
                c = t.rust.setdefault(crate, {"names": [], "files": {}})
                c["names"] += names
                c["files"][path] = patched
    return t


class Runner:
    def __init__(self, repo, workdir, timeout, suite_cmd=None):
        self.repo, self.timeout, self.suite_cmd = repo, timeout, suite_cmd
        os.makedirs(workdir, exist_ok=True)
        self.dir = tempfile.mkdtemp(prefix="fixtest-", dir=workdir)
        self.wt = os.path.join(self.dir, "wt")
        self.logs = os.path.join(self.dir, "logs")
        os.makedirs(self.logs)
        git(repo, "worktree", "add", "--detach", "--quiet", self.wt, "HEAD")
        self.n = 0
        self.head = None          # the commit checked out in the worktree
        self.install_dirs = set()  # package dirs that get their own npm ci (see installing)
        self.installed = {}       # package dir -> commit its node_modules was installed for
        self.touched = set()      # package dirs where an npm ci was started (whatever came of it)
        atexit.register(self.close)

    def close(self):
        if os.path.isdir(self.dir):
            subprocess.run(["git", "-C", self.repo, "worktree", "remove", "--force", self.wt], capture_output=True)
            subprocess.run(["git", "-C", self.repo, "worktree", "prune"], capture_output=True)
            shutil.rmtree(self.dir, ignore_errors=True)

    def checkout(self, sha):
        git(self.wt, "checkout", "--quiet", "--force", "--detach", sha)
        git(self.wt, "clean", "-fdq")
        self.head = sha

    @contextlib.contextmanager
    def installing(self, dirs):
        """Within the block, install_all (and link_node_modules for these package dirs) runs npm ci for the commit that
        is checked out, instead of linking the checkout's node_modules."""
        self.install_dirs = set(dirs)
        try:
            yield
        finally:
            self.install_dirs = set()

    def install_all(self):
        """npm ci in every package dir of installing() that has a lockfile in the commit that is checked out. A dir
        with no lockfile on this side (one the commit adds is not there on the parent, one it deletes is not there on
        the commit) loses the node_modules of the other side, so that side links the checkout's node_modules again."""
        for pkg in sorted(self.install_dirs):
            if self.has_lockfile(pkg):
                self.install_node_modules(pkg)
            else:
                self.remove_modules(os.path.join(self.wt, pkg, "node_modules"))
                self.touched.discard(pkg)
                self.installed.pop(pkg, None)

    def has_lockfile(self, pkg):
        return os.path.isfile(os.path.join(self.wt, pkg, "package-lock.json"))

    @staticmethod
    def remove_modules(dst):
        if os.path.islink(dst):
            os.unlink(dst)
        else:
            shutil.rmtree(dst, ignore_errors=True)

    def link_node_modules(self, pkg):
        dst = os.path.join(self.wt, pkg, "node_modules")
        if pkg in self.install_dirs and self.has_lockfile(pkg):
            self.install_node_modules(pkg)
            return
        if pkg in self.touched:
            # What npm ci left (a finished install or a failed one) must not reach the next commit: back to the
            # checkout's node_modules.
            self.remove_modules(dst)
            self.touched.discard(pkg)
            self.installed.pop(pkg, None)
        src = os.path.join(self.repo, pkg, "node_modules")
        if not os.path.isdir(src):
            raise RuntimeError(f"{os.path.join(pkg, 'node_modules')} is missing; run npm ci there first")
        if not os.path.lexists(dst):
            os.symlink(src, dst)

    def install_node_modules(self, pkg):
        """npm ci in the worktree, from the lockfile of the commit that is checked out (once per commit). The install
        scripts of the packages do not run (--ignore-scripts); the suite does not need one, and a root script that it
        needs would be run by name, here, after the install."""
        dst = os.path.join(self.wt, pkg, "node_modules")
        if self.head is not None and self.installed.get(pkg) == self.head and os.path.isdir(dst) and not os.path.islink(dst):
            return
        self.touched.add(pkg)
        self.installed.pop(pkg, None)
        self.remove_modules(dst)
        code, _, log = self.run(["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"], os.path.join(self.wt, pkg))
        if code != 0:
            self.remove_modules(dst)
            raise RuntimeError(f"npm ci failed in {pkg or '.'} for {short(self.head) if self.head else 'the checkout'} (exit {code}) [{log}]")
        self.installed[pkg] = self.head

    def run(self, argv, cwd, env=None):
        self.n += 1
        log = os.path.join(self.logs, f"run-{self.n}.log")
        nice = ["nice", "-n", "19"] if shutil.which("nice") else []
        e = dict(os.environ, **(env or {}))
        try:
            with open(log, "w") as f:
                p = subprocess.run(nice + argv, cwd=cwd, env=e, stdout=f, stderr=subprocess.STDOUT, timeout=self.timeout)
            code = p.returncode
        except subprocess.TimeoutExpired:
            code = 124
        except FileNotFoundError as ex:
            raise RuntimeError(f"cannot run {argv[0]}: {ex}")
        with open(log, errors="replace") as f:
            return code, f.read(), log

    def suite_steps(self):
        """[(name, argv, cwd, env)] for the full suite on the checked out commit."""
        if self.suite_cmd:
            return [("suite", ["bash", "-c", self.suite_cmd], self.wt, {})]
        steps = []
        scripts = os.path.join(self.wt, "scripts", "tests")
        if os.path.isdir(scripts):
            for name in sorted(os.listdir(scripts)):
                if name.endswith(".sh"):
                    steps.append((f"script scripts/tests/{name}", ["bash", f"scripts/tests/{name}"], self.wt, {}))
        if os.path.isfile(os.path.join(self.wt, "frontend", "package.json")):
            self.link_node_modules("frontend")
            steps.append(("vitest frontend", ["npx", "--no-install", "vitest", "run", "--maxWorkers=2"],
                          os.path.join(self.wt, "frontend"), {}))
        if os.path.isfile(os.path.join(self.wt, "src-tauri", "Cargo.toml")):
            steps.append(("cargo src-tauri", ["cargo", "test", "--locked"], os.path.join(self.wt, "src-tauri"),
                          {"CARGO_BUILD_JOBS": os.environ.get("CARGO_BUILD_JOBS", "2"), "CARGO_TERM_COLOR": "never"}))
        return steps

    def list_tests(self):
        """The tests the checked out commit lists, as a Counter of (kind, name): cargo test -- --list in src-tauri/ (inline
        #[test] fns and tests/ files) and vitest list in frontend/ (vitest tests, in-source ones included). Raises
        RuntimeError when a list cannot be made."""
        names = collections.Counter()
        crate = os.path.join(self.wt, "src-tauri")
        if os.path.isfile(os.path.join(crate, "Cargo.toml")):
            code, out, log = self.run(["cargo", "test", "--locked", "--", "--list"], crate,
                                      {"CARGO_BUILD_JOBS": os.environ.get("CARGO_BUILD_JOBS", "2"), "CARGO_TERM_COLOR": "never"})
            if code != 0:
                raise RuntimeError(f"cargo test -- --list failed (exit {code}) [{log}]")
            names.update(parse_cargo_list(out))
            code, out, log = self.run(["cargo", "test", "--locked", "--", "--list", "--ignored"], crate,
                                      {"CARGO_BUILD_JOBS": os.environ.get("CARGO_BUILD_JOBS", "2"), "CARGO_TERM_COLOR": "never"})
            if code != 0:
                raise RuntimeError(f"cargo test -- --list --ignored failed (exit {code}) [{log}]")
            for key, n in parse_cargo_list(out).items():
                names[("rust-ignored", key[1])] += n
        pkg = os.path.join(self.wt, "frontend")
        if os.path.isfile(os.path.join(pkg, "package.json")):
            self.link_node_modules("frontend")
            code, out, log = self.run(["npx", "--no-install", "vitest", "list"], pkg)
            if code != 0:
                raise RuntimeError(f"vitest list failed (exit {code}) [{log}]")
            for line in out.splitlines():
                if re.match(r"\A\S+\.[cm]?[jt]sx? > ", line):
                    names[("vitest", line.strip())] += 1
        return names

    def run_suite(self):
        """Run the full suite on the checked out commit. Return (status, detail, log): passed, failed or error."""
        steps = self.suite_steps()
        if not steps:
            raise RuntimeError("no tests found to run as the suite")
        last = ""
        for name, argv, cwd, env in steps:
            code, _, log = self.run(argv, cwd, env)
            last = log
            if code == 0:
                continue
            if code in (124, 126, 127):
                return "error", f"{name}: exit {code}", log
            return "failed", f"{name}: exit {code}", log
        return "passed", f"{len(steps)} step(s)", last

    def run_tests(self, tests, overlay):
        """Run every group on the checked out commit; with overlay, Rust files get the new tests applied.
        Return [(name, status, failing, detail, log)]."""
        out = []
        for pkg, files in sorted(tests.ts.items()):
            self.link_node_modules(pkg)
            report = os.path.join(self.dir, f"vitest-{self.n + 1}.json")
            code, _, log = self.run(["npx", "--no-install", "vitest", "run", "--maxWorkers=2", "--reporter=json",
                                     f"--outputFile={report}"] + [os.path.relpath(f, pkg) for f in files],
                                    os.path.join(self.wt, pkg))
            data = None
            if os.path.isfile(report):
                try:
                    with open(report) as f:
                        data = json.load(f)
                except ValueError:
                    pass
            out.append((f"vitest {pkg or '.'}", *eval_vitest(data, code), log, bool(vitest_ran_failures(data))))
        for crate, c in sorted(tests.rust.items()):
            for path, text in (c["files"].items() if overlay else []):
                with open(os.path.join(self.wt, path), "w") as f:
                    f.write(text)
            names = sorted(set(c["names"]))
            code, output, log = self.run(["cargo", "test", "--locked", "--"] + names, os.path.join(self.wt, crate),
                                         {"CARGO_BUILD_JOBS": os.environ.get("CARGO_BUILD_JOBS", "2"), "CARGO_TERM_COLOR": "never"})
            out.append((f"rust {crate}", *eval_cargo(output, code, names), log, bool(cargo_ran_failures(output, names))))
        for f in tests.scripts:
            argv = ["bash", f] if f.endswith(".sh") else [sys.executable, f]
            code, output, log = self.run(argv, self.wt)
            status = "passed" if code == 0 else ("error" if code in (126, 127) else "failed")
            out.append((f"script {f}", status, [f] if status == "failed" else [], f"exit {code}", log,
                        status == "failed" and script_ran_failure(f, code, output)))
        return out


def overlay_parent(runner, unit, tests):
    """Check out the parent and apply the new test files (Rust overlays are written by run_tests)."""
    runner.checkout(unit.parent)
    for files in tests.ts.values():
        git(runner.wt, "checkout", unit.sha, "--", *files)
    if tests.scripts:
        git(runner.wt, "checkout", unit.sha, "--", *tests.scripts)


def short(sha):
    return sha[:9]


def needs_run_failure(repo, sha, since):
    """True unless sha is an ancestor of since (a commit from before the rule)."""
    if not since:
        return True
    if subprocess.run(["git", "-C", repo, "cat-file", "-e", since + "^{commit}"], capture_output=True).returncode != 0:
        print(f"   note: {since[:12]} (the run-failure cutoff) is not in this clone; the commit is checked as a new one")
        return True
    return subprocess.run(["git", "-C", repo, "merge-base", "--is-ancestor", sha, since], capture_output=True).returncode != 0


def is_test_path(path):
    return bool(TS_TEST_RE.search(path) or path.startswith("scripts/tests/") or "/tests/" in "/" + path
                or "/__tests__/" in "/" + path)


def removed_tests(before, after):
    """The tests that the parent lists more often than the commit does, sorted: (kind, name) keys of the Counters
    that Runner.list_tests gives."""
    gone = [k for k, n in before.items() if after.get(k, 0) < n]
    # A test that is newly ignored (cargo test -- --list --ignored) no longer runs: it counts as removed.
    gone += [k for k, n in after.items() if k[0] == "rust-ignored" and before.get(k, 0) < n]
    return sorted(gone)


def parse_cargo_list(output):
    """Counter of ("rust", "<target>: <test>") from the output of cargo test -- --list. A doctest is listed as
    'src/lib.rs - item (line 12): test'; the line number is dropped so that moving code does not look like
    removing a test. The same name twice (two doctests of one item) counts twice."""
    names = collections.Counter()
    target = ""
    for line in output.splitlines():
        m = re.match(r"\A\s*(?:Running|Doc-tests) (.+?)(?: \(|$)", line)
        if m:
            target = m.group(1)
            continue
        m = re.match(r"\A(\S.*): test$", line)
        if m:
            names[("rust", f"{target}: " + re.sub(r" \(line \d+\)$", "", m.group(1)))] += 1
    return names


def npm_lock_dirs(changes):
    """The package dirs whose package-lock.json the commit changes, adds or deletes (each side installs only when it
    has the file: Runner.install_all)."""
    return sorted({os.path.dirname(c.path) for c in changes
                   if c.path.rsplit("/", 1)[-1] == "package-lock.json" and not c.special})


def refactor_exempt(runner, unit, say, kind="refactor"):
    """A refactor: commit (or a dependency bump) that changes no test file is exempt when the full suite passes on
    the parent and on the commit and no test was removed. Return True when exempt; otherwise say why and return
    False (the normal rule then applies)."""
    tests = [c.path for c in unit.changes if is_test_path(c.path)]
    if not tests and not find_tests(runner.repo, unit).empty():
        tests = ["a test inside a source file"]
    if tests:
        say("   refactor exemption refused: the commit changes test files (" + ", ".join(tests[:5])
            + (" ..." if len(tests) > 5 else "") + "); the normal rule applies")
        return False
    say(f"   {kind}: running the full suite on the parent and on the commit")
    lists = {}
    # A change to an npm lockfile is tested against what that lockfile installs: npm ci in the worktree on each side,
    # in every package dir whose lockfile changed (not with --suite-cmd, which brings its own suite).
    dirs = [] if runner.suite_cmd else npm_lock_dirs(unit.changes)
    for label, sha in (("parent", unit.parent), ("commit", unit.sha)):
        try:
            with runner.installing(dirs):
                runner.checkout(sha)
                runner.install_all()
                status, detail, log = runner.run_suite()
                if status == "passed":
                    lists[label] = runner.list_tests()
        except (RuntimeError, GitError) as e:
            say(f"   refactor exemption refused: the suite could not run on the {label} ({e}); the normal rule applies")
            return False
        say(f"   suite on the {label} {short(sha)}: {status.upper()} ({detail})" + (f" [{log}]" if status != "passed" else ""))
        if status != "passed":
            tail_log(say, log)
            say(f"   refactor exemption refused: the suite did not pass on the {label}; the normal rule applies")
            return False
    gone = removed_tests(lists["parent"], lists["commit"])
    if gone:
        say("   refactor exemption refused: the commit removes tests (" + ", ".join(f"{k} {n}" for k, n in gone[:5])
            + (" ..." if len(gone) > 5 else "") + "); the normal rule applies")
        return False
    tag = "DEPENDABOT EXEMPT" if kind == DEPENDABOT_KIND else "REFACTOR EXEMPT"
    say(f"   {tag}: no test required for {short(unit.sha)} ({kind}: no test file changed, no test removed; the suite passes on both sides)")
    gha("warning", f"{tag} {short(unit.sha)}")
    return True


def test_only_exempt(runner, unit, say):
    """A commit that changes only test files (never a fixture or helper the gate uses) is exempt when the full
    suite passes on the commit. Return True when exempt; otherwise say why and return False."""
    if not unit.changes:
        return False
    def rust_ok(path):
        return rust_file_changes_only_in_test_mods(runner.repo, unit.parent, unit.sha, path)
    blockers = test_only_blockers(unit.changes, rust_ok)
    if blockers:
        say("   test-only exemption refused: " + "; ".join(f"{p} is {w}" for p, w in blockers[:5])
            + (" ..." if len(blockers) > 5 else "") + "; the normal rule applies")
        return False
    deleted = [c.path for c in unit.changes if c.status == "D"]
    if deleted:
        say("   test-only exemption refused: the commit deletes test files (" + ", ".join(deleted[:5])
            + (" ..." if len(deleted) > 5 else "") + "); the normal rule applies")
        return False
    in_mods = rust_test_mod_paths(unit.changes, rust_ok)
    if in_mods:
        say("   test-only: these .rs files change only inside test-only cfg modules: " + ", ".join(in_mods[:5])
            + (" ..." if len(in_mods) > 5 else ""))
    say("   test-only: running the full suite on the commit")
    try:
        runner.checkout(unit.sha)
        status, detail, log = runner.run_suite()
        after = runner.list_tests() if status == "passed" else None
    except (RuntimeError, GitError) as e:
        say(f"   test-only exemption refused: the suite could not run on the commit ({e}); the normal rule applies")
        return False
    say(f"   suite on the commit {short(unit.sha)}: {status.upper()} ({detail})" + (f" [{log}]" if status != "passed" else ""))
    if status != "passed":
        tail_log(say, log)
        say("   test-only exemption refused: the suite did not pass on the commit; the normal rule applies")
        return False
    try:
        runner.checkout(unit.parent)
        gone = removed_tests(runner.list_tests(), after)
    except (RuntimeError, GitError) as e:
        say(f"   test-only exemption refused: the tests of the parent could not be listed ({e}); the normal rule applies")
        return False
    if gone:
        say("   test-only exemption refused: the commit removes tests (" + ", ".join(f"{k} {n}" for k, n in gone[:5])
            + (" ..." if len(gone) > 5 else "") + "); the normal rule applies")
        return False
    say(f"   TEST-ONLY EXEMPT: no failing test required for {short(unit.sha)} (only test files changed, no test removed; the suite passes on the commit)")
    gha("warning", f"TEST-ONLY EXEMPT {short(unit.sha)}")
    return True


def exemption_candidate(repo, unit):
    """True when check_unit would try the full suite for this unit (the plan step installs the tools for it)."""
    subject = unit.message.splitlines()[0] if unit.message.strip() else ""
    if unit.forced or unit.old_rule or trailer(unit.message, "Fixes-Test") is not None:
        return False
    if REFACTOR_SUBJECT_RE.match(subject) or is_dependency_bump(repo, unit) or dependabot_bump(repo, unit) or pull_request_bump(repo, unit) or deps_subject_bump(repo, unit) or workflow_pin_update(repo, unit):
        return True
    return (not FIX_SUBJECT_RE.match(subject) and bool(unit.changes) and not test_only_blockers(
        unit.changes, lambda path: rust_file_changes_only_in_test_mods(repo, unit.parent, unit.sha, path)))


def check_unit(runner, unit, say):
    """Return 'pass', 'fail', 'error' or 'optout'."""
    is_fix, why, fixes_test, reason = classify(unit.message, unit.changes, unit.forced, unit.old_rule)
    subject = unit.message.splitlines()[0] if unit.message.strip() else ""
    say(f"== {unit.label} {short(unit.sha)} {subject}  [{why}]" + ("  [from before the path rule: judged by the earlier rule]" if unit.old_rule else ""))
    if reason is not None:
        if not reason.strip():
            say("   FAIL  No-Test-Reason trailer has no text")
            return "fail"
        if needs_run_failure(runner.repo, unit.sha, runner.run_failure_since):
            code = code_paths(unit.changes)
            if code:
                say("   FAIL  No-Test-Reason is allowed only when every changed path is a Markdown file (*.md, CHANGELOG.md,"
                    " docs/**/*.md) or under website/whats-new/; everything else needs a test. Needs a test: "
                    + ", ".join(code[:10]) + (" ..." if len(code) > 10 else ""))
                return "fail"
        say(f"   NO-TEST OPT-OUT: no test required for {short(unit.sha)}. Reason: {reason}")
        gha("warning", f"NO-TEST OPT-OUT {short(unit.sha)}: {reason}")
        return "optout"
    if not unit.forced and fixes_test is None and not unit.old_rule:
        bump = is_dependency_bump(runner.repo, unit)
        refactor_path = bool(REFACTOR_SUBJECT_RE.match(subject) or bump)
        if refactor_path and refactor_exempt(
                runner, unit, say, "dependency bump" if bump and not REFACTOR_SUBJECT_RE.match(subject) else "refactor"):
            return "refactor"
        # A bump by dependabot[bot] that the stricter rule above does not take (it adds or drops a crate or a package).
        if not refactor_path and dependabot_bump(runner.repo, unit) and refactor_exempt(runner, unit, say, DEPENDABOT_KIND):
            return "dependabot"
        # The pull request as a whole, when it is a manifest and lockfile change only and not every commit is by
        # dependabot[bot].
        if (not refactor_path and unit.label == "pull request" and not dependabot_author(unit.authors)
                and pull_request_bump(runner.repo, unit) and refactor_exempt(runner, unit, say, PR_BUMP_KIND)):
            return "refactor"
        # A single commit by a person with a dependency-bump subject, when it is a manifest and lockfile change only.
        if (not refactor_path and deps_subject_bump(runner.repo, unit)
                and refactor_exempt(runner, unit, say, COMMIT_BUMP_KIND)):
            return "refactor"
        # A workflow file whose only changes are action pin updates (the SHA, and the comment after it).
        if not refactor_path and workflow_pin_update(runner.repo, unit) and refactor_exempt(runner, unit, say, WORKFLOW_PIN_KIND):
            return "refactor"
    if not unit.forced and fixes_test is None and not unit.old_rule and not FIX_SUBJECT_RE.match(subject):
        if test_only_exempt(runner, unit, say):
            return "testonly"
    tests = find_tests(runner.repo, unit)
    if tests.empty():
        say("   FAIL  this fix commit adds or changes no test (add one that fails without the fix, or give a No-Test-Reason trailer)")
        return "fail"
    for d in tests.describe():
        say(f"   test: {d}")
    try:
        overlay_parent(runner, unit, tests)
        parent = runner.run_tests(tests, overlay=True)
    except (RuntimeError, GitError) as e:
        say(f"   ERROR  {e}")
        return "error"
    for name, status, failing, detail, log, _ran in parent:
        say(f"   parent {short(unit.parent)}: {name}: {status.upper()} ({detail})" + (f" [{log}]" if status == "error" else ""))
        for f in failing[:8]:
            say(f"      failing on the parent: {f}")
        if status == "error":
            tail_log(say, log)
    failed_on_parent = [x for x in parent if x[1] == "failed"]
    if not failed_on_parent:
        if any(x[1] == "error" for x in parent):
            say("   ERROR  the tests gave no verdict on the parent")
            return "error"
        say("   FAIL  the tests already pass on the parent, so they do not show the bug")
        return "fail"
    if not any(x[5] for x in failed_on_parent):
        if needs_run_failure(runner.repo, unit.sha, runner.run_failure_since):
            say("   FAIL  no test runs and fails on an assertion on the parent: a Rust test that does not compile there,"
                " a test file that does not load, an import error or a crash does not count by itself. Add a test that"
                " runs on the parent and fails on what it checks")
            return "fail"
        say("   note: no assertion failure on the parent; allowed for commits from before the run-failure rule")
    if fixes_test:
        # The named test must be one that fails on the parent: a test title, a Rust fn name or a test file.
        named = [f for x in failed_on_parent for f in x[2]]
        for x in failed_on_parent:
            if x[0].startswith("vitest "):
                named += tests.ts.get(x[0][len("vitest "):] if x[0][len("vitest "):] != "." else "", [])
        if not any(fixes_test.lower() in h.lower() for h in named):
            say(f"   FAIL  Fixes-Test names {fixes_test!r}, which is not among the tests that fail on the parent")
            return "fail"
    try:
        runner.checkout(unit.sha)
        fixed = runner.run_tests(tests, overlay=False)
    except (RuntimeError, GitError) as e:
        say(f"   ERROR  {e}")
        return "error"
    verdict = "pass"
    for name, status, failing, detail, log, _ran in fixed:
        say(f"   fix {short(unit.sha)}: {name}: {status.upper()} ({detail})" + (f" [{log}]" if status != "passed" else ""))
        for f in failing[:8]:
            say(f"      failing on the fix: {f}")
        if status == "error":
            tail_log(say, log)
        if status == "failed":
            verdict = "fail"
        elif status == "error" and verdict == "pass":
            verdict = "error"
    say(f"   {'PASS' if verdict == 'pass' else verdict.upper()}  fails on the parent, passes on the fix" if verdict == "pass"
        else f"   {verdict.upper()}  the tests do not all pass on the fix commit")
    return verdict


def tail_log(say, log):
    try:
        with open(log, errors="replace") as f:
            for line in f.read().splitlines()[-15:]:
                say("      | " + line)
    except OSError:
        pass


def gha(level, msg):
    if os.environ.get("GITHUB_ACTIONS") == "true":
        print(f"::{level}::{msg}")


# ---------------------------------------------------------------- main

EMPTY_TREE = "4b825dc642cb6eb9a060e54bf8d69288fbee4904"


def last_tag(repo, head):
    """The newest v* tag before head (the one before it when head is itself tagged)."""
    head_sha = git(repo, "rev-parse", f"{head}^{{commit}}").strip()
    tag = git(repo, "describe", "--tags", "--abbrev=0", "--match", "v[0-9]*", head_sha, check=False).strip()
    if tag and git(repo, "rev-parse", f"{tag}^{{commit}}").strip() == head_sha:
        tag = git(repo, "describe", "--tags", "--abbrev=0", "--match", "v[0-9]*", head_sha + "^", check=False).strip()
    if not tag:
        raise GitError("no release tag (v*) found before the head commit; use --range")
    return tag


def push_base(repo, before, head):
    """The base of the range for a push event (github.event.before .. github.event.after). A zero before (a new
    branch), a before this clone does not have, or a before that is not an ancestor of head (a force-push) cannot
    give a range, so everything since the last tag is checked instead."""
    head_sha = git(repo, "rev-parse", f"{head}^{{commit}}").strip()
    if not before.strip("0"):
        why = "the before sha is zero (a new branch)"
    elif subprocess.run(["git", "-C", repo, "cat-file", "-e", f"{before}^{{commit}}"], capture_output=True).returncode != 0:
        why = f"the before sha {before[:9]} is not in this clone"
    elif subprocess.run(["git", "-C", repo, "merge-base", "--is-ancestor", before, head_sha], capture_output=True).returncode != 0:
        why = f"the before sha {before[:9]} is not an ancestor of {head_sha[:9]} (a force-push)"
    else:
        return git(repo, "rev-parse", f"{before}^{{commit}}").strip()
    tag = last_tag(repo, head)
    print(f"push range: {why}; checking everything since the last tag {tag}", flush=True)
    return tag


def collect_units(repo, args):
    head = args.head
    units, seen = [], set()

    def add(sha, forced=False):
        sha = git(repo, "rev-parse", f"{sha}^{{commit}}").strip()
        if sha in seen and not forced:
            return
        parents = git(repo, "rev-list", "--parents", "-n", "1", sha).split()[1:]
        if len(parents) != 1:
            if forced:
                raise GitError(f"{sha} is a merge or root commit; name a regular commit")
            return
        message = git(repo, "log", "-1", "--format=%B", sha)
        authors = (git(repo, "log", "-1", "--format=%ae", sha).rstrip("\n"),)
        changes = changed_files(repo, parents[0], sha)
        old_rule = not forced and before_path_rule(repo, sha)
        if not forced and not classify(message, changes, old_rule=old_rule)[0]:
            return
        seen.add(sha)
        units.append(Unit("commit", sha, parents[0], message, forced, changes, old_rule, authors))

    base = None
    if args.range:
        base = args.range.split("..")[0]
        if ".." not in args.range:
            raise GitError("--range needs BASE..HEAD")
        head = args.range.split("..", 1)[1] or head
    elif args.since_last_tag:
        base = last_tag(repo, head)
    elif args.push_before is not None:
        base = push_base(repo, args.push_before, head)
    elif args.base_ref:
        base = git(repo, "merge-base", args.base_ref, head).strip()
    if base:
        for sha in git(repo, "rev-list", "--no-merges", "--reverse", f"{base}..{head}").split():
            add(sha)
        head_sha = git(repo, "rev-parse", f"{head}^{{commit}}").strip()
        merge_base = git(repo, "merge-base", base, head_sha).strip()
        whole = changed_files(repo, merge_base, head_sha) if merge_base != head_sha else []
        # The pull request is squash-merged, so what lands is one commit with the title as its subject. It is
        # checked as one change when the title says fix: or when the whole change touches a code path.
        old_pr = before_path_rule(repo, head_sha)
        if args.pr_title and (FIX_SUBJECT_RE.match(args.pr_title) or (code_paths(whole) and not old_pr)):
            body = ""
            if args.pr_body_file and os.path.isfile(args.pr_body_file):
                with open(args.pr_body_file, encoding="utf-8") as f:
                    body = f.read()
            pr_authors = [e for e in git(repo, "log", "--no-merges", "--format=%ae", f"{merge_base}..{head_sha}").split("\n") if e]
            units.append(Unit("pull request", head_sha, merge_base, args.pr_title + "\n\n" + body, False, whole, old_pr, pr_authors))
        considered = len(git(repo, "rev-list", "--no-merges", f"{base}..{head}").split())
    else:
        considered = 0
    for sha in args.commit or []:
        add(sha, forced=True)
    return units, considered, base, head


def suite_cmd_refused(env):
    """Why --suite-cmd may not be used here, or None. The flag replaces the suite, so it is for the script's own
    tests only: it needs FIXTEST_ALLOW_SUITE_CMD=1, and it is refused in CI and in the release gate."""
    if str(env.get("CI", "")).strip().lower() not in ("", "false", "0") or env.get("GITHUB_ACTIONS") or env.get("SPARKDOWN_RELEASE_GATE"):
        return "--suite-cmd is refused in CI and in the release gate (the real suite must run)"
    if env.get("FIXTEST_ALLOW_SUITE_CMD") != "1":
        return "--suite-cmd is only for the script's own tests; it needs FIXTEST_ALLOW_SUITE_CMD=1 in the environment"
    return None


def main(argv):
    ap = argparse.ArgumentParser(description="Check that bug-fix commits come with a test that fails on the parent.")
    ap.add_argument("--range", help="BASE..HEAD: check the fix commits in this range")
    ap.add_argument("--since-last-tag", action="store_true", help="range from the last v* tag before --head")
    ap.add_argument("--base-ref", help="range from the merge base of this ref and --head (pull requests)")
    ap.add_argument("--head", default="HEAD")
    ap.add_argument("--push-before", metavar="SHA", help="range of a push event: SHA..--head (github.event.before..after); "
                    "a zero or unknown SHA, or one that is not an ancestor of --head (force-push), means everything since the last tag")
    ap.add_argument("--commit", action="append", help="treat this commit as a fix commit (repeatable)")
    ap.add_argument("--pr-title", help="a pull request title; when it starts with fix: the whole PR is checked as one change")
    ap.add_argument("--pr-body-file", help="file with the pull request text (for a No-Test-Reason trailer)")
    ap.add_argument("--plan", action="store_true", help="list the fix commits and their tests; run nothing")
    ap.add_argument("--workdir", default=os.environ.get("TMPDIR", "/tmp"), help="where the temporary worktree goes")
    ap.add_argument("--timeout", type=int, default=1800, help="seconds per test run")
    ap.add_argument("--suite-cmd", help="shell command that runs the full suite instead of the default (scripts/tests/*.sh, "
                    "vitest in frontend/, cargo test in src-tauri/); only for the script's own tests: needs "
                    "FIXTEST_ALLOW_SUITE_CMD=1 and is refused in CI and in the release gate")
    ap.add_argument("--run-failure-since", default=RUN_FAILURE_SINCE, metavar="SHA",
                    help="fix commits that are not ancestors of SHA need a test that runs and fails on the parent "
                         "(default: the commit the rule came in with; tests use their own)")
    args = ap.parse_args(argv)
    if not (args.range or args.since_last_tag or args.base_ref or args.commit or args.push_before is not None):
        ap.error("give --range, --since-last-tag, --base-ref, --push-before or --commit")
    if args.suite_cmd:
        why = suite_cmd_refused(os.environ)
        if why:
            ap.error(why)
    repo = git(os.getcwd(), "rev-parse", "--show-toplevel").strip()

    def say(msg):
        print(msg, flush=True)

    try:
        units, considered, base, head = collect_units(repo, args)
    except GitError as e:
        say(f"ERROR  {e}")
        return 2
    if base:
        say(f"range {base}..{head}: {considered} commit(s), {len(units)} commit(s) to check")
    if args.plan:
        needs_rust = needs_node = False
        node_dirs = set()
        for u in units:
            is_fix, why, _, reason = classify(u.message, u.changes, u.forced, u.old_rule)
            t = find_tests(repo, u)
            if exemption_candidate(repo, u):
                needs_rust |= os.path.isfile(os.path.join(repo, "src-tauri", "Cargo.toml"))
                if os.path.isfile(os.path.join(repo, "frontend", "package.json")):
                    node_dirs.add("frontend")
            say(f"{short(u.sha)} {u.message.splitlines()[0] if u.message.strip() else ''} [{why}] tests: {t.describe() or 'none'}"
                + (f" NO-TEST-REASON: {reason}" if reason else ""))
            if reason is None:
                needs_rust |= bool(t.rust)
                node_dirs |= set(t.ts)
        out = os.environ.get("GITHUB_OUTPUT")
        if out:
            with open(out, "a") as f:
                f.write(f"fix_units={len(units)}\nneeds_rust={'true' if needs_rust else 'false'}\nnode_dirs={' '.join(sorted(node_dirs))}\n")
        return 0
    if not units:
        say("RESULT: PASS (no commits to check)")
        return 0
    try:
        runner = Runner(repo, args.workdir, args.timeout, args.suite_cmd)
        runner.run_failure_since = args.run_failure_since
    except (GitError, OSError) as e:
        say(f"ERROR  {e}")
        return 2
    results = []
    for u in units:
        results.append((u, check_unit(runner, u, say)))
    counts = {k: sum(1 for _, r in results if r == k) for k in ("pass", "fail", "error", "optout", "refactor", "testonly", "dependabot")}
    for u, r in results:
        if r in ("fail", "error"):
            gha("error", f"fix-test check {r}: {short(u.sha)} {u.message.splitlines()[0] if u.message.strip() else ''}")
    tail = f"{counts['pass']} passed, {counts['fail']} failed, {counts['error']} without a verdict, {counts['optout']} opted out"
    if counts["refactor"]:
        tail += f", {counts['refactor']} refactor-exempt"
    if counts["testonly"]:
        tail += f", {counts['testonly']} test-only-exempt"
    if counts["dependabot"]:
        tail += f", {counts['dependabot']} dependabot-exempt"
    status = 1 if counts["fail"] else (2 if counts["error"] else 0)
    label = ("PASS", "FAIL", "ERROR")[status]
    say(f"RESULT: {label} ({tail})")
    # The exemptions and opt-outs are listed whatever the result: the gate summary reads them from the log.
    for u, r in results:
        subject = u.message.splitlines()[0] if u.message.strip() else ""
        if r == "optout":
            say(f"NO-TEST OPT-OUT {u.sha} {subject} -- Reason: {classify(u.message, u.changes, u.forced)[3]}")
        elif r == "refactor":
            say(f"REFACTOR EXEMPT {u.sha} {subject} -- the suite passes on the parent and on the commit")
        elif r == "dependabot":
            say(f"DEPENDABOT EXEMPT {u.sha} {subject} -- the suite passes on the parent and on the commit")
        elif r == "testonly":
            say(f"TEST-ONLY EXEMPT {u.sha} {subject} -- only test files changed and the suite passes on the commit")
    return status


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
