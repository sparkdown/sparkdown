#!/usr/bin/env python3
"""Check that a strict release-gate PASS is on record for one exact commit.

release.sh runs this before it builds, right before it tags, and before
--manifest-only rewrites latest.json. Everything is read with gh api from
sparkdown/sparkdown; the repository is fixed here (no environment variable and no
--repo option is read), and nothing is run locally. All of these must hold:

  1. The newest commit status with context release-gate/strict on <sha> is
     "success", it was created by github-actions[bot] (the workflow's
     GITHUB_TOKEN, not a personal token), and its target_url is a run of
     sparkdown/sparkdown's Actions.
  2. That run belongs to sparkdown/sparkdown (repository and head
     repository), is the Strict release gate workflow
     (.github/workflows/release-gate.yml), was started by workflow_dispatch
     from main on <sha> itself (head_sha), is titled "Release gate <sha>",
     and concluded "success".
  3. docs/release-ledger.tsv on the release-gate-ledger branch has a row
     whose fields are exactly: actor "Release gate workflow", decision
     "release gate PASS for <sha12>", evidence
     "commit <sha> ; tree <tree> ; run <run url> ; PASS", where <tree> is the
     commit's real tree (read from the API) and <run url> is the run above.

  4. No tag named main exists in sparkdown/sparkdown. A dispatch whose ref is
     a tag called main would otherwise report head_branch "main" too.

Usage: scripts/check-gate-pass.py <40-char sha>
Exit 0 when all hold, 1 when any does not, 2 on bad usage.
"""
import argparse
import json
import re
import subprocess
import sys

REPO = "sparkdown/sparkdown"
CONTEXT = "release-gate/strict"
STATUS_CREATOR = "github-actions[bot]"
WORKFLOW_PATH = ".github/workflows/release-gate.yml"
LEDGER_BRANCH = "release-gate-ledger"
LEDGER_PATH = "docs/release-ledger.tsv"
LEDGER_ACTOR = "Release gate workflow"


def gh_api(path, raw=False):
    argv = ["gh", "api"]
    if raw:
        argv += ["-H", "Accept: application/vnd.github.raw"]
    argv.append(path)
    p = subprocess.run(argv, capture_output=True, text=True)
    if p.returncode != 0:
        raise LookupError(f"gh api {path} failed: {p.stderr.strip()[:300]}")
    return p.stdout if raw else json.loads(p.stdout)


def ref_exists(path):
    """True when gh api finds the ref, False on a 404, LookupError on any other failure."""
    p = subprocess.run(["gh", "api", path], capture_output=True, text=True)
    if p.returncode == 0:
        return True
    if "404" in p.stderr or "Not Found" in p.stderr:
        return False
    raise LookupError(f"gh api {path} failed: {p.stderr.strip()[:300]}")


def ledger_rows(text):
    """Parse the ledger TSV into dicts (the header row names the columns)."""
    lines = [line for line in text.splitlines() if line]
    if not lines:
        return []
    head = lines[0].split("\t")
    return [dict(zip(head, line.split("\t"))) for line in lines[1:] if len(line.split("\t")) == len(head)]


def check(sha):
    """Return a list of problems (empty when the gate PASS is on record)."""
    if ref_exists(f"repos/{REPO}/git/ref/tags/main"):
        return ["a tag named main exists in " + REPO + "; a release run must come from the branch main"]
    statuses = gh_api(f"repos/{REPO}/commits/{sha}/statuses?per_page=100")
    strict = [s for s in statuses if s.get("context") == CONTEXT]
    if not strict:
        return [f"no {CONTEXT} status on {sha}; run the Release gate workflow for this commit"]
    newest = max(strict, key=lambda s: (s.get("updated_at") or s.get("created_at") or "", s.get("id") or 0))
    if newest.get("state") != "success":
        return [f"newest {CONTEXT} status on {sha} is {newest.get('state')!r}: {newest.get('description') or ''}"]
    creator = newest.get("creator") or {}
    if creator.get("login") != STATUS_CREATOR or creator.get("type") != "Bot":
        return [f"newest {CONTEXT} status on {sha} was created by {creator.get('login')!r} "
                f"({creator.get('type')!r}), not {STATUS_CREATOR} (the workflow's token)"]
    url = newest.get("target_url") or ""
    m = re.fullmatch(r"https://github\.com/" + re.escape(REPO) + r"/actions/runs/(\d+)(?:/job/\d+)?", url)
    if not m:
        return [f"{CONTEXT} status on {sha} does not point at a run of {REPO}: {url!r}"]
    run_url = f"https://github.com/{REPO}/actions/runs/{m.group(1)}"
    run = gh_api(f"repos/{REPO}/actions/runs/{m.group(1)}")
    problems = []
    want = {"repository": REPO, "head_repository": REPO, "path": WORKFLOW_PATH, "event": "workflow_dispatch",
            "head_branch": "main", "head_sha": sha, "status": "completed", "conclusion": "success",
            "display_title": f"Release gate {sha}"}
    for key, value in want.items():
        got = run.get(key)
        if key in ("repository", "head_repository"):
            got = (got or {}).get("full_name")
        elif key == "path":
            got = (got or "").split("@", 1)[0]
        if got != value:
            problems.append(f"run {run_url}: {key} is {got!r}, expected {value!r}")
    if problems:
        return problems
    tree = (gh_api(f"repos/{REPO}/git/commits/{sha}").get("tree") or {}).get("sha")
    ledger = gh_api(f"repos/{REPO}/contents/{LEDGER_PATH}?ref={LEDGER_BRANCH}", raw=True)
    decision = f"release gate PASS for {sha[:12]}"
    evidence = f"commit {sha} ; tree {tree} ; run {run_url} ; PASS"
    if not any(r.get("actor") == LEDGER_ACTOR and r.get("decision") == decision and r.get("evidence") == evidence
               for r in ledger_rows(ledger)):
        problems.append(f"no row in {LEDGER_PATH} on {LEDGER_BRANCH} with actor {LEDGER_ACTOR!r}, decision "
                        f"{decision!r} and evidence {evidence!r}")
    return problems


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("sha")
    args = ap.parse_args()
    if not re.fullmatch(r"[0-9a-f]{40}", args.sha):
        print(f"error: expected a full 40-character commit sha, got {args.sha!r}", file=sys.stderr)
        return 2
    try:
        problems = check(args.sha)
    except (LookupError, ValueError, AttributeError) as e:
        problems = [str(e)]
    if problems:
        for p in problems:
            print(f"error: {p}", file=sys.stderr)
        print(f"error: no strict release-gate PASS on record for {args.sha} in {REPO}", file=sys.stderr)
        return 1
    print(f"ok: strict release-gate PASS on record for {args.sha} in {REPO}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
