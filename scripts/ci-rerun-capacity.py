#!/usr/bin/env python3
"""Decide whether a finished workflow run should be rerun because a job was
cancelled when no GitHub-hosted runner picked it up.

Only failed jobs are rerun, and only when every failed or cancelled job of
that attempt is either
  * a runner-capacity cancellation: an annotation
    "The job was not acquired by Runner of type hosted even after multiple
    attempts", or a cancelled job with runner_id 0 and no steps; or
  * the E2E summary job, when its log shows only "Missing results (job
    failed before reporting)" for runner-capacity jobs and no FAIL cell.
A run is rerun at most 2 times (it is not rerun once run_attempt is 3).
Any other failed job means no rerun.

Usage:
  ci-rerun-capacity.py --run-id ID [--attempt N] [--dry-run]
  ci-rerun-capacity.py --fixture DIR [--dry-run]

--fixture reads run.json, jobs.json, annotations/<job_id>.json and
logs/<job_id>.txt from DIR (offline, for tests). Without --dry-run a
"rerun" decision calls the rerun-failed-jobs API, writes the reason to the
step summary and adds the "infra" label to a related pull request.

Prints one line starting with "would rerun", "rerun requested" or
"no rerun". Exit status is 0 unless the lookup itself failed.
"""
import argparse
import io
import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
import zipfile

CAPACITY_TEXT = "The job was not acquired by Runner of type hosted even after multiple attempts"
MISSING_PREFIX = "Missing results (job failed before reporting):"
SUMMARY_JOB = "E2E summary (all OSes)"
UNSUCCESSFUL = {"failure", "cancelled", "timed_out", "startup_failure", "action_required"}
MAX_ATTEMPTS = 3  # first attempt + 2 reruns
INFRA_LABEL = "infra"
ANSI = re.compile(chr(27) + r"\[[0-9;]*[A-Za-z]")

# Report labels written by e2e/lib (Report name + " · tmux on/off") and the
# job-name fragment that identifies the job producing that report.
REPORT_LABELS = [
    ("Arch + Hyprland latest (vkms)", "Hyprland latest"),
    ("Arch + Hyprland (vkms)", "Hyprland pinned"),
    ("Ubuntu (X11, WebKitWebDriver)", "Ubuntu"),
    ("Windows", "Windows"),
    ("macOS", "macOS"),
]


def job_matches_report(job_name, label):
    base, _, variant = label.partition(" · ")
    frag = None
    for prefix, f in REPORT_LABELS:
        if base == prefix:
            frag = f
            break
    if frag is None or frag not in job_name:
        return False
    if frag == "Hyprland pinned" and "latest" in job_name:
        return False
    if "tmux" in job_name and variant:
        return variant in job_name
    return True


class _NoAuthRedirect(urllib.request.HTTPRedirectHandler):
    """Job logs redirect to blob storage, which rejects a GitHub
    Authorization header, so drop it when the host changes."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        new = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new is not None and urllib.parse.urlparse(newurl).netloc != urllib.parse.urlparse(req.full_url).netloc:
            new.remove_header("Authorization")
        return new


class Source:
    """Loads run, jobs, annotations and logs from the API or a fixture dir."""

    def __init__(self, repo, fixture=None):
        self.repo = repo
        self.fixture = fixture
        self.token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN")

    def _get(self, path, raw=False):
        url = f"https://api.github.com/repos/{self.repo}/{path}"
        req = urllib.request.Request(url, headers={
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": "sparkdown-ci-rerun",
        })
        if self.token:
            req.add_header("Authorization", f"Bearer {self.token}")
        with urllib.request.urlopen(req, timeout=60) as r:
            data = r.read()
        return data if raw else json.loads(data)

    def _post(self, path):
        url = f"https://api.github.com/repos/{self.repo}/{path}"
        req = urllib.request.Request(url, method="POST", data=b"", headers={
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": "sparkdown-ci-rerun",
        })
        if self.token:
            req.add_header("Authorization", f"Bearer {self.token}")
        with urllib.request.urlopen(req, timeout=60) as r:
            return r.status

    def run(self, run_id, attempt):
        if self.fixture:
            return load_json(os.path.join(self.fixture, "run.json"))
        if attempt:
            return self._get(f"actions/runs/{run_id}/attempts/{attempt}")
        return self._get(f"actions/runs/{run_id}")

    def jobs(self, run_id, attempt):
        if self.fixture:
            return load_json(os.path.join(self.fixture, "jobs.json"))["jobs"]
        jobs, page = [], 1
        while True:
            d = self._get(f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100&page={page}")
            jobs += d["jobs"]
            if len(d["jobs"]) < 100:
                return jobs
            page += 1

    def annotations(self, job_id):
        if self.fixture:
            p = os.path.join(self.fixture, "annotations", f"{job_id}.json")
            return load_json(p) if os.path.exists(p) else []
        return self._get(f"check-runs/{job_id}/annotations?per_page=100")

    def log(self, job_id):
        if self.fixture:
            p = os.path.join(self.fixture, "logs", f"{job_id}.txt")
            if not os.path.exists(p):
                return None
            with open(p, encoding="utf-8-sig", errors="replace") as f:
                return f.read()
        try:
            url = f"https://api.github.com/repos/{self.repo}/actions/jobs/{job_id}/logs"
            req = urllib.request.Request(url, headers={"User-Agent": "sparkdown-ci-rerun"})
            if self.token:
                req.add_header("Authorization", f"Bearer {self.token}")
            opener = urllib.request.build_opener(_NoAuthRedirect)
            with opener.open(req, timeout=60) as r:
                data = r.read()
        except urllib.error.HTTPError:
            return None
        if data[:2] == b"PK":
            with zipfile.ZipFile(io.BytesIO(data)) as z:
                data = b"\n".join(z.read(n) for n in z.namelist())
        return data.decode("utf-8-sig", errors="replace")

    def pulls_for_commit(self, sha):
        if self.fixture:
            p = os.path.join(self.fixture, "pulls.json")
            return load_json(p) if os.path.exists(p) else []
        return self._get(f"commits/{sha}/pulls")


def load_json(path):
    with open(path, encoding="utf-8") as f:
        return json.load(f)


def clean(text):
    return ANSI.sub("", text or "")


def is_capacity(job, annotations):
    messages = [a.get("message") or "" for a in annotations]
    if any(CAPACITY_TEXT in m for m in messages):
        return True
    if any("canceled by @" in m or "cancelled by @" in m for m in messages):
        return False
    return (job.get("conclusion") == "cancelled"
            and job.get("runner_id") == 0
            and not job.get("steps"))


def missing_labels(log):
    for line in clean(log).splitlines():
        i = line.find(MISSING_PREFIX)
        if i >= 0:
            rest = line[i + len(MISSING_PREFIX):].strip()
            rest = rest.rstrip("*").strip()
            return rest
    return None


def label_present(missing_text, label):
    # Labels contain ", " inside parentheses, so look for each known label
    # bounded by the list separators.
    pattern = r"(?:^|, )" + re.escape(label) + r"(?=, |$)"
    return re.search(pattern, missing_text) is not None


def decide(src, run_id, attempt=None):
    run = src.run(run_id, attempt)
    attempt = attempt or run.get("run_attempt", 1)
    jobs = src.jobs(run_id, attempt)
    bad = [j for j in jobs if j.get("conclusion") in UNSUCCESSFUL]
    info = {"run_id": run.get("id", run_id), "attempt": attempt,
            "workflow": run.get("name"), "run_conclusion": run.get("conclusion"),
            "capacity": [], "propagated": [], "other": []}
    if run.get("status") not in (None, "completed"):
        info["reason"] = f"attempt {attempt} is {run.get('status')}, not completed"
        info["rerun"] = False
        return info, run
    capacity, propagated, other = [], [], []
    pending_summary = []
    for j in bad:
        anns = src.annotations(j["id"])
        if is_capacity(j, anns):
            capacity.append(j)
        elif j.get("name") == SUMMARY_JOB:
            pending_summary.append(j)
        else:
            other.append(j)
    for j in pending_summary:
        log = src.log(j["id"])
        ok = False
        detail = "log unavailable"
        if log is not None:
            text = clean(log)
            miss = missing_labels(text)
            has_fail = "**FAIL**" in text
            if miss is not None and not has_fail and capacity:
                unexplained = []
                for base, _ in REPORT_LABELS:
                    for variant in ("tmux off", "tmux on"):
                        label = f"{base} · {variant}"
                        if label_present(miss, label) and not any(
                                job_matches_report(c.get("name", ""), label) for c in capacity):
                            unexplained.append(label)
                if not unexplained:
                    ok = True
                    detail = f"only missing results for: {miss}"
                else:
                    detail = "missing results for jobs that are not runner-capacity: " + ", ".join(unexplained)
            elif has_fail:
                detail = "summary lists FAIL results"
            elif miss is None:
                detail = "summary failed without a missing-results line"
        if ok:
            propagated.append(j)
        else:
            j = dict(j, _why=detail)
            other.append(j)
    info["capacity"] = [j["name"] for j in capacity]
    info["propagated"] = [j["name"] for j in propagated]
    info["other"] = [j["name"] + (f" ({j['_why']})" if j.get("_why") else "") for j in other]
    if not bad:
        info["rerun"] = False
        info["reason"] = "no failed or cancelled jobs"
    elif not capacity:
        info["rerun"] = False
        info["reason"] = "no job matches the runner-capacity signature"
    elif other:
        info["rerun"] = False
        info["reason"] = "mixed failures: a failed job is not a runner-capacity cancellation"
    elif int(attempt) >= MAX_ATTEMPTS:
        info["rerun"] = False
        info["reason"] = f"infra: runner capacity, but attempt {attempt} reached the limit of 2 reruns"
    else:
        info["rerun"] = True
        info["reason"] = "infra: runner capacity; every failed or cancelled job was not picked up by a runner"
    return info, run


def related_pulls(src, run):
    """Open pull requests for the run: from the run payload, else from the
    head commit, else from the head branch."""
    nums = [p["number"] for p in run.get("pull_requests") or []
            if p.get("state", "open") == "open"]
    if not nums and run.get("head_sha") and not src.fixture:
        try:
            nums = [p["number"] for p in src.pulls_for_commit(run["head_sha"])
                    if p.get("state", "open") == "open"]
        except urllib.error.HTTPError:
            nums = []
    owner = (run.get("head_repository") or {}).get("owner", {}).get("login")
    if not nums and run.get("head_branch") and owner and not src.fixture:
        try:
            q = urllib.parse.quote(f"{owner}:{run['head_branch']}")
            nums = [p["number"] for p in src._get(f"pulls?state=open&head={q}")]
        except urllib.error.HTTPError:
            nums = []
    return sorted(set(nums))


def report(info, dry_run):
    if info["rerun"]:
        head = "would rerun" if dry_run else "rerun requested"
    else:
        head = "no rerun"
    lines = [f"{head}: run {info['run_id']} attempt {info['attempt']} ({info['workflow']}): {info['reason']}"]
    if info["capacity"]:
        lines.append("  runner-capacity jobs: " + "; ".join(info["capacity"]))
    if info["propagated"]:
        lines.append("  summary jobs that only report those: " + "; ".join(info["propagated"]))
    if info["other"]:
        lines.append("  other failed jobs: " + "; ".join(info["other"]))
    return lines


def write_summary(lines):
    p = os.environ.get("GITHUB_STEP_SUMMARY")
    if p:
        with open(p, "a", encoding="utf-8") as f:
            f.write("\n".join(lines) + "\n")


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", "sparkdown/sparkdown"))
    ap.add_argument("--run-id", type=int)
    ap.add_argument("--attempt", type=int)
    ap.add_argument("--fixture")
    ap.add_argument("--dry-run", action="store_true")
    a = ap.parse_args(argv)
    if not a.fixture and not a.run_id:
        ap.error("--run-id or --fixture is required")
    src = Source(a.repo, a.fixture)
    try:
        info, run = decide(src, a.run_id, a.attempt)
    except urllib.error.HTTPError as e:
        print(f"lookup failed: HTTP {e.code} for run {a.run_id}", file=sys.stderr)
        return 2
    lines = report(info, a.dry_run)
    if info["rerun"] and not a.dry_run and not a.fixture:
        try:
            src._post(f"actions/runs/{info['run_id']}/rerun-failed-jobs")
        except urllib.error.HTTPError as e:
            lines[0] = lines[0].replace("rerun requested", "no rerun", 1)
            lines.append(f"  rerun-failed-jobs API returned HTTP {e.code}")
            for l in lines:
                print(l)
            write_summary(["## Rerun runner-capacity cancellations", ""] + lines)
            return 1
        pulls = related_pulls(src, run)
        for n in pulls:
            try:
                req_ok = add_label(src, n)
                lines.append(f"  labeled PR #{n} {INFRA_LABEL}" if req_ok else f"  could not label PR #{n}")
            except urllib.error.HTTPError as e:
                lines.append(f"  could not label PR #{n}: HTTP {e.code}")
        if not pulls:
            lines.append("  no related pull request to label")
    for l in lines:
        print(l)
    if info["rerun"]:
        print(f"::notice title=infra::{lines[0]}")
    write_summary(["## Rerun runner-capacity cancellations", ""] + [f"- {l.strip()}" for l in lines])
    if os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as f:
            f.write(f"rerun={'true' if info['rerun'] and not a.dry_run else 'false'}\n")
    return 0


def add_label(src, number):
    url = f"https://api.github.com/repos/{src.repo}/issues/{number}/labels"
    body = json.dumps({"labels": [INFRA_LABEL]}).encode()
    req = urllib.request.Request(url, method="POST", data=body, headers={
        "Accept": "application/vnd.github+json",
        "Content-Type": "application/json",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "sparkdown-ci-rerun",
    })
    if src.token:
        req.add_header("Authorization", f"Bearer {src.token}")
    with urllib.request.urlopen(req, timeout=60) as r:
        return 200 <= r.status < 300


if __name__ == "__main__":
    sys.exit(main())
