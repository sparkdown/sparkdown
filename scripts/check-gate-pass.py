#!/usr/bin/env python3
"""Check that a strict release-gate PASS is on record for one exact commit.

release.sh runs this before it builds, and again right before it tags. All
of these must hold, read with gh api (nothing is run locally):

  1. The newest commit status with context release-gate/strict on <sha> is
     "success", and its target_url is a run of this repository's Actions.
  2. That run is the Release gate workflow (.github/workflows/release-gate.yml),
     started by workflow_dispatch from main, titled "Release gate <sha>", and
     it concluded "success".
  3. docs/release-ledger.tsv on main has a row "release gate PASS for <sha12>"
     whose evidence names the commit, the run URL and PASS (and is not a test
     row).

Usage: scripts/check-gate-pass.py <40-char sha> [--repo owner/name]
Exit 0 when all hold, 1 when any does not, 2 on bad usage.
"""
import argparse
import json
import os
import re
import subprocess
import sys

CONTEXT = "release-gate/strict"
WORKFLOW_PATH = ".github/workflows/release-gate.yml"
LEDGER_PATH = "docs/release-ledger.tsv"


def gh_api(path, raw=False):
    argv = ["gh", "api"]
    if raw:
        argv += ["-H", "Accept: application/vnd.github.raw"]
    argv.append(path)
    p = subprocess.run(argv, capture_output=True, text=True)
    if p.returncode != 0:
        raise LookupError(f"gh api {path} failed: {p.stderr.strip()[:300]}")
    return p.stdout if raw else json.loads(p.stdout)


def check(sha, repo):
    """Return a list of problems (empty when the gate PASS is on record)."""
    statuses = gh_api(f"repos/{repo}/commits/{sha}/statuses?per_page=100")
    strict = [s for s in statuses if s.get("context") == CONTEXT]
    if not strict:
        return [f"no {CONTEXT} status on {sha}; run the Release gate workflow for this commit"]
    newest = max(strict, key=lambda s: (s.get("updated_at") or s.get("created_at") or "", s.get("id") or 0))
    if newest.get("state") != "success":
        return [f"newest {CONTEXT} status on {sha} is {newest.get('state')!r}: {newest.get('description') or ''}"]
    url = newest.get("target_url") or ""
    m = re.fullmatch(r"https://github\.com/" + re.escape(repo) + r"/actions/runs/(\d+)(?:/job/\d+)?", url)
    if not m:
        return [f"{CONTEXT} status on {sha} does not point at a run of {repo}: {url!r}"]
    run_url = f"https://github.com/{repo}/actions/runs/{m.group(1)}"
    run = gh_api(f"repos/{repo}/actions/runs/{m.group(1)}")
    problems = []
    want = {"path": WORKFLOW_PATH, "event": "workflow_dispatch", "head_branch": "main",
            "status": "completed", "conclusion": "success", "display_title": f"Release gate {sha}"}
    for key, value in want.items():
        got = run.get(key)
        if key == "path":
            got = (got or "").split("@", 1)[0]
        if got != value:
            problems.append(f"run {run_url}: {key} is {got!r}, expected {value!r}")
    ledger = gh_api(f"repos/{repo}/contents/{LEDGER_PATH}?ref=main", raw=True)
    decision = f"release gate PASS for {sha[:12]}"
    rows = [line.split("\t") for line in ledger.splitlines() if line.strip()]
    found = [r for r in rows if len(r) >= 4 and r[2] == decision and f"commit {sha}" in r[3]
             and f"run {run_url}" in r[3] and "PASS" in r[3].split(" ; ") and "TEST" not in r[3]]
    if not found:
        problems.append(f"no row {decision!r} in {LEDGER_PATH} on main naming commit {sha} and run {run_url}")
    return problems


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("sha")
    ap.add_argument("--repo", default=os.environ.get("SPARKDOWN_REPO", "sparkdown/sparkdown"))
    args = ap.parse_args()
    if not re.fullmatch(r"[0-9a-f]{40}", args.sha):
        print(f"error: expected a full 40-character commit sha, got {args.sha!r}", file=sys.stderr)
        return 2
    try:
        problems = check(args.sha, args.repo)
    except (LookupError, ValueError) as e:
        problems = [str(e)]
    if problems:
        for p in problems:
            print(f"error: {p}", file=sys.stderr)
        print(f"error: no strict release-gate PASS on record for {args.sha}", file=sys.stderr)
        return 1
    print(f"ok: strict release-gate PASS on record for {args.sha}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
