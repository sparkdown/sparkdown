#!/usr/bin/env python3
"""Check that the release ledger is append-only and well formed.

    ledger-check.py --base REF [--head REF|WORKTREE] [--file docs/release-ledger.tsv]

Compares the ledger at BASE with the ledger at HEAD (a commit, or WORKTREE
for the files on disk). It fails when an existing line changed or was
removed, when a line does not have the four tab-separated columns
date, actor, decision, evidence, or when a date has no time zone.
See docs/release-ledger.md.
"""
import argparse
import os
import subprocess
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ledger_common as lc  # noqa: E402


def git(repo, *args):
    return subprocess.run(["git", "-C", repo, *args], capture_output=True)


def read_at(repo, rev, path):
    """Bytes of path at rev, or None when it is not there."""
    if rev == "WORKTREE":
        full = os.path.join(repo, path)
        if not os.path.isfile(full):
            return None
        with open(full, "rb") as f:
            return f.read()
    p = git(repo, "show", f"{rev}:{path}")
    return p.stdout if p.returncode == 0 else None


def main(argv):
    ap = argparse.ArgumentParser(description="Check the release ledger is append-only.")
    ap.add_argument("--base", required=True, help="the earlier commit (the PR base or the push's before commit)")
    ap.add_argument("--head", default="HEAD", help="the later commit, or WORKTREE for the working tree")
    ap.add_argument("--file", default=lc.DEFAULT_PATH)
    args = ap.parse_args(argv)
    repo = git(os.getcwd(), "rev-parse", "--show-toplevel").stdout.decode().strip()

    if git(repo, "rev-parse", "--verify", "--quiet", f"{args.base}^{{commit}}").returncode != 0:
        print(f"ERROR: base {args.base!r} is not a commit here (a shallow clone? use fetch-depth: 0)")
        return 2
    # Compare with the merge base, so main moving on after the branch was cut does not count.
    if args.head != "WORKTREE":
        mb = git(repo, "merge-base", args.base, args.head)
        base = mb.stdout.decode().strip() if mb.returncode == 0 else args.base
    else:
        base = args.base
    old = read_at(repo, base, args.file)
    new = read_at(repo, args.head, args.file)

    problems = []
    if new is None:
        if old is not None:
            problems.append(f"{args.file} was deleted; the ledger is append-only")
        else:
            print(f"{args.file} does not exist yet; nothing to check")
            return 0
    else:
        problems += lc.check_format(new)
        problems += lc.check_append_only(old, new)
    if problems:
        for p in problems:
            print(f"FAIL  {p}")
            if os.environ.get("GITHUB_ACTIONS") == "true":
                print(f"::error title=Release ledger::{p}")
        print(f"RESULT: FAIL ({len(problems)} problem(s)) in {args.file}")
        return 1
    old_n = old.count(b"\n") if old else 0
    added = new.count(b"\n") - old_n
    print(f"RESULT: PASS {args.file}: earlier lines unchanged, {added} line(s) added, format ok")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
