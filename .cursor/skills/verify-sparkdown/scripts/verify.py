#!/usr/bin/env python3
"""Run the verify-sparkdown journeys against a built SparkDown binary.

  verify.py --bin PATH --evidence DIR [--only j24,j01] [--repo DIR]
  verify.py --print-scenarios-hash      the pinned value the gate compares

Needs a bed from "harness.py up" (same VERIFY_DISPLAY / VERIFY_RUN). The
scenario list is ../scenarios/journeys.json; its sha256 is printed and saved,
and a scenario with no journey here is a FAIL, never a skip.
Writes DIR/results.json, DIR/summary.md and DIR/<journey>/ (log, screenshots).
Exit 0 only when every selected journey is PASS, or DESKTOP with its evidence files present (results.json "ok" says the same per journey)."""
import argparse
import datetime
import hashlib
import json
import pathlib
import subprocess
import sys
import time
import traceback

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import vs  # noqa: E402
import journeys  # noqa: E402

SCEN_DIR = HERE.parent / "scenarios"
SCEN = SCEN_DIR / "journeys.json"


def scenarios_digest(d=SCEN_DIR):
    """sha256 over every file in scenarios/, the same value as
    (cd scenarios && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum) | sha256sum"""
    files = sorted("./" + str(p.relative_to(d)) for p in d.rglob("*") if p.is_file())
    listing = "".join(f"{hashlib.sha256((d / f[2:]).read_bytes()).hexdigest()}  {f}\n" for f in files)
    return hashlib.sha256(listing.encode()).hexdigest()
# Only PASS counts. PARTIAL (verified in part) is a failure. DESKTOP counts only
# when the row lists evidence files (a screenshot or log from the desktop route)
# that exist under the evidence dir and are not empty; see row_ok().


STATUSES = ("PASS", "FAIL", "PARTIAL", "DESKTOP", "PENDING")


def row_ok(row, evdir):
    """(ok, why-not). The one rule behind both results.json and the exit code."""
    st = row["status"]
    if st not in STATUSES:
        return False, f"unknown status {st}"
    if st == "PASS":
        return True, ""
    if st == "DESKTOP":
        files = row.get("evidence") or []
        if isinstance(files, str):
            files = [files]
        if not files:
            return False, "DESKTOP without evidence files"
        gone = [f for f in files if not (evdir / f).is_file() or (evdir / f).stat().st_size == 0]
        if gone:
            return False, f"DESKTOP evidence missing or empty: {gone}"
        return True, ""
    return False, f"status {st}"


def main():
    if "--print-scenarios-hash" in sys.argv:
        print(scenarios_digest())
        return 0
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--evidence", required=True)
    ap.add_argument("--only", default="")
    ap.add_argument("--repo", default=str(vs.REPO))
    a = ap.parse_args()
    digest = scenarios_digest()
    scen = json.loads(SCEN.read_text())
    ctx = vs.Ctx(a.bin, a.evidence, a.repo)
    ctx.scenarios = SCEN.parent
    only = {x.strip() for x in a.only.split(",") if x.strip()}
    known_ids = {sc["id"] for sc in scen["journeys"]}
    unknown = sorted(only - known_ids)
    if unknown:
        print(f"verify-sparkdown: unknown --only journey id(s): {', '.join(unknown)}", file=sys.stderr)
        return 2
    ver = subprocess.run([ctx.bin, "--version"], capture_output=True, text=True).stdout.strip()
    sha = hashlib.sha256(pathlib.Path(ctx.bin).read_bytes()).hexdigest()
    head = subprocess.run(["git", "-C", a.repo, "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
    print(f"verify-sparkdown: {ver} ({sha[:12]}), repo {head[:12]}, scenarios sha256 {digest}")
    rows = []
    for sc in scen["journeys"]:
        jid = sc["id"]
        if only and jid not in only:
            continue
        fn = journeys.ALL.get(jid)
        t0 = time.time()
        evidence = []
        if fn is None:
            status, detail = "FAIL", "no journey implements this scenario"
        elif sc.get("route") == "desktop":
            # Desktop-route results are attached by hand under <evidence>/<id>/desktop/.
            files = sorted(p for p in (ctx.ev / jid / "desktop").glob("*") if p.is_file()) if (ctx.ev / jid / "desktop").is_dir() else []
            status, detail, evidence = "DESKTOP", sc.get("desktop", ""), [str(p.relative_to(ctx.ev)) for p in files]
        else:
            print(f"==> {jid} {sc['title']}", flush=True)
            # Each journey starts from the same host state: no host tmux
            # server, an empty ssh-agent, no SparkDown entry in the host's
            # grok config, the default manifest.
            if ctx.ssh:
                ctx.rtmux_reset()
                ctx.agent_clear()
                ctx.remote_grok_entry(False)
            ctx.manifest("9.9.9")
            try:
                res_ = fn(ctx)
                status, detail = res_[0], res_[1]
                if len(res_) > 2:  # a journey may attach evidence files (relative to the evidence dir)
                    evidence = list(res_[2])
            except vs.JourneyFail as e:
                status, detail = "FAIL", str(e)
            except Exception as e:  # noqa: BLE001
                status, detail = "FAIL", f"harness error: {e!r}"
                (ctx.ev / jid).mkdir(parents=True, exist_ok=True)
                (ctx.ev / jid / "traceback.txt").write_text(traceback.format_exc())
        dt = time.time() - t0
        row = {"id": jid, "recheck": sc["recheck"], "title": sc["title"], "status": status, "detail": detail, "seconds": round(dt, 1),
               "evidence": evidence}
        row["ok"], why = row_ok(row, ctx.ev)
        if why and status == "DESKTOP":
            row["detail"] = f"{detail} [{why}]"
        rows.append(row)
        print(f"    {status:8s} {dt:6.1f}s  {row['detail'][:300]}", flush=True)
    res = {"app": ver, "binary_sha256": sha, "commit": head, "repo_head": head, "scenarios_sha256": digest,
           "finished": datetime.datetime.now().astimezone().isoformat(timespec="seconds"), "journeys": rows,
           "ok": bool(rows) and all(r["ok"] for r in rows), "failed": [r["id"] for r in rows if not r["ok"]]}
    (ctx.ev / "results.json").write_text(json.dumps(res, indent=2))
    lines = [f"# verify-sparkdown: {ver}", "", f"- binary sha256 {sha}", f"- repo HEAD {head}", f"- scenarios sha256 {digest}",
             f"- finished {res['finished']}", "", "| Journey | RECHECK | Status | Time | Detail |", "|---|---|---|---|---|"]
    for r in rows:
        lines.append(f"| {r['id']} {r['title']} | {r['recheck']} | {r['status']} | {r['seconds']}s | {r['detail'].replace('|', '/')} |")
    (ctx.ev / "summary.md").write_text("\n".join(lines) + "\n")
    # The exit code comes from the file just written, so the two cannot disagree.
    saved = json.loads((ctx.ev / "results.json").read_text())
    bad = saved["failed"]
    print(f"VERIFY: {'ALL OK' if not bad else 'FAILED ' + ','.join(bad)} ({len(rows)} journeys) -> {ctx.ev}/summary.md")
    return 1 if (bad or not rows) else 0


if __name__ == "__main__":
    sys.exit(main())
