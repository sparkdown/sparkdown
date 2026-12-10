#!/usr/bin/env python3
"""Run the verify-sparkdown journeys against a built SparkDown binary.

  verify.py --bin PATH --evidence DIR [--only j24,j01] [--repo DIR]
  verify.py --print-scenarios-hash      the pinned value the gate compares

Needs a bed from "harness.py up" (same VERIFY_DISPLAY / VERIFY_RUN). The
scenario list is ../scenarios/journeys.json; its sha256 is printed and saved,
and a scenario with no journey here is a FAIL, never a skip.
Writes DIR/results.json, DIR/summary.md and DIR/<journey>/ (log, screenshots).
Exit 0 only when every selected journey is PASS, PARTIAL or DESKTOP."""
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
OK = ("PASS", "PARTIAL", "DESKTOP")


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
    ver = subprocess.run([ctx.bin, "--version"], capture_output=True, text=True).stdout.strip()
    sha = hashlib.sha256(pathlib.Path(ctx.bin).read_bytes()).hexdigest()
    head = subprocess.run(["git", "-C", a.repo, "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
    print(f"verify-sparkdown: {ver} ({sha[:12]}), repo {head[:12]}, scenarios sha256 {digest}")
    rows = []
    found_ids = set()
    for sc in scen["journeys"]:
        jid = sc["id"]
        if only and jid not in only:
            continue
        found_ids.add(jid)
        fn = journeys.ALL.get(jid)
        t0 = time.time()
        if fn is None:
            status, detail = "FAIL", "no journey implements this scenario"
        elif sc.get("route") == "desktop":
            status, detail = "DESKTOP", sc.get("desktop", "")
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
                status, detail = fn(ctx)
            except vs.JourneyFail as e:
                status, detail = "FAIL", str(e)
            except Exception as e:  # noqa: BLE001
                status, detail = "FAIL", f"harness error: {e!r}"
                (ctx.ev / jid).mkdir(parents=True, exist_ok=True)
                (ctx.ev / jid / "traceback.txt").write_text(traceback.format_exc())
        dt = time.time() - t0
        rows.append({"id": jid, "recheck": sc["recheck"], "title": sc["title"], "status": status, "detail": detail, "seconds": round(dt, 1)})
        print(f"    {status:8s} {dt:6.1f}s  {detail[:300]}", flush=True)
    res = {"app": ver, "binary_sha256": sha, "repo_head": head, "scenarios_sha256": digest,
           "finished": datetime.datetime.now().astimezone().isoformat(timespec="seconds"), "journeys": rows}
    (ctx.ev / "results.json").write_text(json.dumps(res, indent=2))
    lines = [f"# verify-sparkdown: {ver}", "", f"- binary sha256 {sha}", f"- repo HEAD {head}", f"- scenarios sha256 {digest}",
             f"- finished {res['finished']}", "", "| Journey | RECHECK | Status | Time | Detail |", "|---|---|---|---|---|"]
    for r in rows:
        lines.append(f"| {r['id']} {r['title']} | {r['recheck']} | {r['status']} | {r['seconds']}s | {r['detail'].replace('|', '/')} |")
    (ctx.ev / "summary.md").write_text("\n".join(lines) + "\n")
    if only:
        missing = only - found_ids
        if missing:
            print(f"VERIFY: FAILED - requested journey IDs not found: {','.join(sorted(missing))}")
            return 1
    bad = [r["id"] for r in rows if r["status"] not in OK]
    print(f"VERIFY: {'ALL OK' if not bad else 'FAILED ' + ','.join(bad)} ({len(rows)} journeys) -> {ctx.ev}/summary.md")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
