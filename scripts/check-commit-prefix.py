#!/usr/bin/env python3
"""Commit subject check: each new commit's subject starts with a conventional type.

A subject passes when it starts with one of
    fix feat chore docs test refactor ci build perf
then an optional (scope), an optional "!", then ": " and the description:
    fix: ...    feat(editor): ...    refactor!: ...    ci(rules)!: ...

Usage:
  check-commit-prefix.py --base A --head B [--skip-bots]   commits in A..B
  check-commit-prefix.py --subject TEXT                    one subject

Only the commits in A..B are checked, never older history. Merge commits are
not checked, and with --skip-bots commits by bots (name or address with
"[bot]", such as Dependabot) are skipped: the same exemptions as
check-wording.py.
Exit status: 0 every subject passes, 1 a subject fails, 2 usage or git error.
"""
import argparse
import os
import re
import subprocess
import sys

TYPES = ("fix", "feat", "chore", "docs", "test", "refactor", "ci", "build", "perf")
SUBJECT_RE = re.compile(r"^(?:" + "|".join(TYPES) + r")(?:\([^()\s][^()]*\))?!?: \S")


def subject_ok(subject):
    return bool(SUBJECT_RE.match(subject))


def git(*args):
    p = subprocess.run(["git", *args], capture_output=True, text=True)
    if p.returncode != 0:
        raise RuntimeError(p.stderr.strip() or "git " + " ".join(args) + " failed")
    return p.stdout


def report(sha):
    msg = f"commit {sha[:7]}: subject must start with one of {', '.join(TYPES)}, an optional (scope) and !, then ': '"
    print(msg)
    if os.environ.get("GITHUB_ACTIONS") == "true":
        print("::error title=Commit subject::" + msg)


def check_range(base, head, skip_bots):
    bad = checked = 0
    fmt = "%H%x1f%an%x1f%ae%x1f%s%x1e"
    for rec in git("log", "--no-merges", "--format=" + fmt, base + ".." + head).split("\x1e"):
        if not rec.strip():
            continue
        sha, name, email, subject = rec.strip("\n").split("\x1f", 3)
        if skip_bots and ("[bot]" in name or "[bot]@" in email):
            continue
        checked += 1
        if not subject_ok(subject):
            report(sha.strip())
            bad += 1
    print(f"{checked} commit(s) checked in {base[:12]}..{head[:12]}, {bad} without a type prefix")
    return bad


def main(argv):
    ap = argparse.ArgumentParser(description="Check that commit subjects start with a conventional type.")
    ap.add_argument("--base")
    ap.add_argument("--head")
    ap.add_argument("--subject")
    ap.add_argument("--skip-bots", action="store_true")
    a = ap.parse_args(argv[1:])
    if a.subject is not None:
        if subject_ok(a.subject):
            return 0
        report("-------")
        return 1
    if not (a.base and a.head):
        ap.error("give --base and --head, or --subject")
    try:
        return 1 if check_range(a.base, a.head, a.skip_bots) else 0
    except RuntimeError as e:
        print(f"error: {e}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
