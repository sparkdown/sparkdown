#!/usr/bin/env python3
"""Deterministic shard planning, shard input checks, and final verification for release-gate.yml.

Subcommands:
  plan                 Build shard-manifest.json and its SHA-256 digest from a target commit.
  verify-shard-inputs  Validate manifest digest, commit, tree, scenario pin, binary hash, and
                       run metadata on a verify-ui shard runner; prints --only journey IDs.
  record-shard         Write shard-meta.json for one verify-ui shard.
  finalize             Verify all job outcomes, exact-once journey coverage across core and
                       shards, artifact metadata, and evidence files.

Exit status: 0 on success, 1 on verification failure, 2 on usage error.
"""
import argparse
import hashlib
import json
import pathlib
import re
import subprocess
import sys

SCHEMA_VERSION = 1
HEX40 = re.compile(r"^[0-9a-f]{40}$")
HEX64 = re.compile(r"^[0-9a-f]{64}$")
PIN_RE = re.compile(r'^readonly SCENARIOS_PIN="([0-9a-f]{64})"$', re.M)
VALID_STATUSES = ("PASS", "FAIL", "PARTIAL", "DESKTOP", "PENDING")


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def git_rev_parse(repo: pathlib.Path, rev: str) -> str:
    p = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "--verify", rev],
        capture_output=True,
        text=True,
    )
    if p.returncode != 0:
        raise ValueError(f"git rev-parse {rev} failed in {repo}: {p.stderr.strip()}")
    return p.stdout.strip()


def read_pin_from_gate_script(script_path: pathlib.Path) -> str:
    text = script_path.read_text(encoding="utf-8")
    m = PIN_RE.search(text)
    if not m:
        raise ValueError(f"could not find readonly SCENARIOS_PIN in {script_path}")
    return m.group(1)


def resolve_expected_pin(args) -> str:
    if getattr(args, "expected_scenarios_pin", None):
        pin = args.expected_scenarios_pin.strip()
    elif getattr(args, "pin_from", None):
        pin = read_pin_from_gate_script(pathlib.Path(args.pin_from))
    else:
        raise ValueError("must provide --expected-scenarios-pin or --pin-from")
    if not HEX64.fullmatch(pin):
        raise ValueError(f"invalid scenarios pin: {pin!r}")
    return pin


def scenarios_dir(repo: pathlib.Path) -> pathlib.Path:
    return repo / ".cursor" / "skills" / "verify-sparkdown" / "scenarios"


def compute_scenarios_digest(repo: pathlib.Path) -> str:
    """Matches verify.py scenarios_digest()."""
    d = scenarios_dir(repo)
    if not d.is_dir():
        raise ValueError(f"scenarios directory not found: {d}")
    files = sorted("./" + str(p.relative_to(d)) for p in d.rglob("*") if p.is_file())
    listing = "".join(f"{hashlib.sha256((d / f[2:]).read_bytes()).hexdigest()}  {f}\n" for f in files)
    return hashlib.sha256(listing.encode("utf-8")).hexdigest()


def load_journey_catalog(repo: pathlib.Path) -> list[str]:
    scen_file = scenarios_dir(repo) / "journeys.json"
    if not scen_file.is_file():
        raise ValueError(f"journeys.json not found: {scen_file}")
    data = json.loads(scen_file.read_text(encoding="utf-8"))
    rows = data.get("journeys")
    if not isinstance(rows, list) or not rows:
        raise ValueError("journeys.json lists no journeys")
    ids = []
    seen = set()
    for row in rows:
        jid = row.get("id")
        if not isinstance(jid, str) or not jid.strip():
            raise ValueError(f"invalid journey entry in journeys.json: {row!r}")
        if jid in seen:
            raise ValueError(f"duplicate journey id in journeys.json: {jid}")
        seen.add(jid)
        ids.append(jid)
    return ids


def parse_csv_ids(raw: str) -> list[str]:
    items = [x.strip() for x in raw.split(",") if x.strip()]
    if len(items) != len(set(items)):
        raise ValueError(f"duplicate journey id in list: {raw!r}")
    return items


def assign_shards(
    all_journeys: list[str],
    core_journeys: list[str],
    weights_map: dict[str, float],
    default_seconds: float,
    shard_count: int,
) -> dict[str, list[str]]:
    if shard_count < 1:
        raise ValueError("shard_count must be >= 1")
    catalog_set = set(all_journeys)
    core_set = set(core_journeys)
    unknown_core = sorted(core_set - catalog_set)
    if unknown_core:
        raise ValueError(f"unknown core journey id(s): {', '.join(unknown_core)}")
    remaining = [jid for jid in all_journeys if jid not in core_set]
    if len(remaining) < shard_count:
        raise ValueError(
            f"not enough remaining journeys ({len(remaining)}) for {shard_count} non-empty shards"
        )
    order_index = {jid: idx for idx, jid in enumerate(all_journeys)}
    # Deterministic Longest Processing Time first (LPT) bin packing.
    ranked = sorted(
        remaining,
        key=lambda jid: (-float(weights_map.get(jid, default_seconds)), order_index[jid]),
    )
    bins = [{"weight": 0.0, "ids": []} for _ in range(shard_count)]
    for jid in ranked:
        idx = min(range(shard_count), key=lambda i: (bins[i]["weight"], len(bins[i]["ids"]), i))
        bins[idx]["ids"].append(jid)
        bins[idx]["weight"] += float(weights_map.get(jid, default_seconds))
    shards: dict[str, list[str]] = {}
    for i, b in enumerate(bins, 1):
        if not b["ids"]:
            raise ValueError(f"shard {i} has no journeys assigned")
        shards[str(i)] = sorted(b["ids"], key=lambda jid: order_index[jid])
    return shards


def cmd_plan(args) -> int:
    repo = pathlib.Path(args.repo)
    binary = pathlib.Path(args.binary)
    weights_path = pathlib.Path(args.weights)
    out_path = pathlib.Path(args.out)

    if not binary.is_file():
        print(f"FAIL: binary not found: {binary}", file=sys.stderr)
        return 1
    # The UI journeys find the application by its executable name.
    if binary.name != "sparkdown":
        print(f"FAIL: release binary must be named sparkdown, got {binary.name!r}", file=sys.stderr)
        return 1
    if not weights_path.is_file():
        print(f"FAIL: weights file not found: {weights_path}", file=sys.stderr)
        return 1

    try:
        expected_pin = resolve_expected_pin(args)
        commit = git_rev_parse(repo, "HEAD")
        tree = git_rev_parse(repo, "HEAD^{tree}")
        actual_pin = compute_scenarios_digest(repo)
        if actual_pin != expected_pin:
            print(
                f"FAIL: scenarios pin mismatch (checkout={actual_pin}, expected={expected_pin})",
                file=sys.stderr,
            )
            return 1
        all_journeys = load_journey_catalog(repo)
        core_journeys = parse_csv_ids(args.core_journeys)
        wdata = json.loads(weights_path.read_text(encoding="utf-8"))
        weights_map = wdata.get("weights") or {}
        default_seconds = float(wdata.get("default_seconds", 30.0))
        shards = assign_shards(all_journeys, core_journeys, weights_map, default_seconds, args.shards)
        binary_sha256 = sha256_file(binary)
    except Exception as e:
        print(f"FAIL: {e}", file=sys.stderr)
        return 1

    manifest = {
        "schema_version": SCHEMA_VERSION,
        "commit": commit,
        "tree": tree,
        "run_id": str(args.run_id),
        "run_attempt": str(args.run_attempt),
        "binary_sha256": binary_sha256,
        "scenarios_sha256": actual_pin,
        "all_journeys": all_journeys,
        "core_journeys": core_journeys,
        "shard_count": args.shards,
        "shards": shards,
    }
    payload = (json.dumps(manifest, sort_keys=True, indent=2) + "\n").encode("utf-8")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(payload)
    digest = hashlib.sha256(payload).hexdigest()
    if args.digest_out:
        dp = pathlib.Path(args.digest_out)
        dp.parent.mkdir(parents=True, exist_ok=True)
        dp.write_text(digest + "\n", encoding="utf-8")
    print(digest)
    return 0


def cmd_verify_shard_inputs(args) -> int:
    manifest_path = pathlib.Path(args.manifest)
    repo = pathlib.Path(args.repo)
    binary = pathlib.Path(args.binary)
    shard_key = str(args.shard)
    problems = []

    if binary.name != "sparkdown":
        print(f"FAIL: release binary must be named sparkdown, got {binary.name!r}", file=sys.stderr)
        return 1

    if not manifest_path.is_file():
        print(f"FAIL: manifest not found: {manifest_path}", file=sys.stderr)
        return 1
    if not binary.is_file():
        print(f"FAIL: binary not found: {binary}", file=sys.stderr)
        return 1

    try:
        expected_pin = resolve_expected_pin(args)
    except Exception as e:
        print(f"FAIL: {e}", file=sys.stderr)
        return 1

    if not HEX64.fullmatch(args.expected_manifest_sha256):
        problems.append(f"invalid expected manifest sha256: {args.expected_manifest_sha256!r}")
    else:
        got_digest = sha256_file(manifest_path)
        if got_digest != args.expected_manifest_sha256:
            problems.append(
                f"manifest sha256 mismatch (got {got_digest}, expected {args.expected_manifest_sha256})"
            )

    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    except Exception as e:
        print(f"FAIL: invalid manifest JSON: {e}", file=sys.stderr)
        return 1

    if manifest.get("schema_version") != SCHEMA_VERSION:
        problems.append(f"unexpected manifest schema_version: {manifest.get('schema_version')!r}")

    try:
        head = git_rev_parse(repo, "HEAD")
        tree = git_rev_parse(repo, "HEAD^{tree}")
    except Exception as e:
        problems.append(str(e))
        head, tree = "", ""

    if head and manifest.get("commit") != head:
        problems.append(f"commit mismatch (repo={head}, manifest={manifest.get('commit')})")
    if tree and manifest.get("tree") != tree:
        problems.append(f"tree mismatch (repo={tree}, manifest={manifest.get('tree')})")
    if str(manifest.get("run_id")) != str(args.run_id):
        problems.append(f"run_id mismatch (got={manifest.get('run_id')}, expected={args.run_id})")
    if str(manifest.get("run_attempt")) != str(args.run_attempt):
        problems.append(
            f"run_attempt mismatch (got={manifest.get('run_attempt')}, expected={args.run_attempt})"
        )

    try:
        actual_pin = compute_scenarios_digest(repo)
        if actual_pin != expected_pin:
            problems.append(f"scenarios pin mismatch (repo={actual_pin}, expected={expected_pin})")
        if manifest.get("scenarios_sha256") != expected_pin:
            problems.append(
                f"manifest scenarios_sha256 mismatch (manifest={manifest.get('scenarios_sha256')}, expected={expected_pin})"
            )
        catalog = set(load_journey_catalog(repo))
    except Exception as e:
        problems.append(str(e))
        catalog = set()

    got_bin_sha = sha256_file(binary)
    if manifest.get("binary_sha256") != got_bin_sha:
        problems.append(
            f"binary sha256 mismatch (binary={got_bin_sha}, manifest={manifest.get('binary_sha256')})"
        )

    shards = manifest.get("shards")
    assigned = shards.get(shard_key) if isinstance(shards, dict) else None
    if not isinstance(assigned, list) or not assigned:
        problems.append(f"shard {shard_key} has no journeys assigned in manifest")
        assigned = []
    else:
        if len(assigned) != len(set(assigned)):
            problems.append(f"shard {shard_key} lists duplicate journeys")
        if catalog:
            unknown = sorted(set(assigned) - catalog)
            if unknown:
                problems.append(f"shard {shard_key} lists unknown journey(s): {', '.join(unknown)}")

    if problems:
        for p in problems:
            print(f"FAIL: {p}", file=sys.stderr)
        return 1

    print(",".join(assigned))
    return 0


def cmd_record_shard(args) -> int:
    assigned = parse_csv_ids(args.assigned)
    if not assigned:
        print("FAIL: assigned journey list must not be empty", file=sys.stderr)
        return 1
    meta = {
        "schema_version": SCHEMA_VERSION,
        "shard": str(args.shard),
        "manifest_sha256": args.manifest_sha256,
        "commit": args.commit,
        "tree": args.tree,
        "binary_sha256": args.binary_sha256,
        "scenarios_sha256": args.scenarios_sha256,
        "run_id": str(args.run_id),
        "run_attempt": str(args.run_attempt),
        "core_run_attempt": str(args.core_run_attempt or args.run_attempt),
        "assigned": assigned,
        "exit_code": int(args.exit_code),
        "secret_scan_exit_code": int(args.secret_scan_exit_code),
    }
    out = pathlib.Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(meta, sort_keys=True, indent=2) + "\n", encoding="utf-8")
    return 0


def check_evidence_file(ev_dir: pathlib.Path, rel_path: str) -> str | None:
    if not isinstance(rel_path, str) or not rel_path.strip():
        return "empty evidence path"
    p = pathlib.Path(rel_path)
    if p.is_absolute():
        return f"absolute evidence path: {rel_path}"
    try:
        ev_root = ev_dir.resolve(strict=True)
        resolved = (ev_dir / p).resolve(strict=True)
    except OSError:
        return f"missing evidence file: {rel_path}"
    try:
        resolved.relative_to(ev_root)
    except ValueError:
        return f"evidence path escapes evidence directory: {rel_path}"
    if not resolved.is_file():
        return f"evidence path is not a regular file: {rel_path}"
    if resolved.stat().st_size == 0:
        return f"evidence file is empty: {rel_path}"
    return None


def verify_results_bundle(
    label: str,
    results_path: pathlib.Path,
    ev_dir: pathlib.Path,
    expected_ids: list[str],
    expected_commit: str,
    expected_binary_sha: str,
    expected_scenarios_sha: str,
) -> tuple[list[str], dict[str, dict]]:
    problems: list[str] = []
    verified_rows: dict[str, dict] = {}

    if not results_path.is_file():
        return [f"{label}: results.json not found at {results_path}"], verified_rows
    try:
        res = json.loads(results_path.read_text(encoding="utf-8"))
    except Exception as e:
        return [f"{label}: invalid JSON in results.json: {e}"], verified_rows

    if res.get("repo_head") != expected_commit:
        problems.append(f"{label}: repo_head is {res.get('repo_head')!r}, expected {expected_commit!r}")
    if res.get("commit") != expected_commit:
        problems.append(f"{label}: commit is {res.get('commit')!r}, expected {expected_commit!r}")
    if res.get("binary_sha256") != expected_binary_sha:
        problems.append(
            f"{label}: binary_sha256 is {res.get('binary_sha256')!r}, expected {expected_binary_sha!r}"
        )
    if res.get("scenarios_sha256") != expected_scenarios_sha:
        problems.append(
            f"{label}: scenarios_sha256 is {res.get('scenarios_sha256')!r}, expected {expected_scenarios_sha!r}"
        )
    if res.get("ok") is not True:
        problems.append(f"{label}: results.json ok is {res.get('ok')!r}, expected True")
    if res.get("failed"):
        problems.append(f"{label}: results.json lists failed journeys: {res.get('failed')!r}")

    rows = res.get("journeys")
    if not isinstance(rows, list) or not rows:
        problems.append(f"{label}: results.json lists no journeys")
        return problems, verified_rows

    seen_in_file: list[str] = []
    for row in rows:
        if not isinstance(row, dict):
            problems.append(f"{label}: non-object journey row")
            continue
        jid = row.get("id")
        st = row.get("status")
        if not isinstance(jid, str) or not jid:
            problems.append(f"{label}: journey row missing id")
            continue
        if jid in seen_in_file:
            problems.append(f"{label}: duplicate journey {jid} in results.json")
            continue
        seen_in_file.append(jid)
        if st not in VALID_STATUSES:
            problems.append(f"{label}: journey {jid} has unknown status {st!r}")
            continue
        if st == "PASS":
            if row.get("ok") is False:
                problems.append(f"{label}: journey {jid} has status PASS but ok=false")
            verified_rows[jid] = row
        elif st == "DESKTOP":
            att = row.get("evidence")
            files = [att] if isinstance(att, str) else list(att or [])
            if not files:
                problems.append(f"{label}: journey {jid} is DESKTOP with no evidence attached")
            else:
                ev_errs = [err for f in files if (err := check_evidence_file(ev_dir, f)) is not None]
                if ev_errs:
                    problems.append(f"{label}: journey {jid} DESKTOP evidence invalid: {'; '.join(ev_errs)}")
                else:
                    verified_rows[jid] = row
        else:
            problems.append(f"{label}: journey {jid} status is {st}")

    expected_set = set(expected_ids)
    got_set = set(seen_in_file)
    missing = sorted(expected_set - got_set)
    extra = sorted(got_set - expected_set)
    if missing:
        problems.append(f"{label}: missing assigned journey(s): {', '.join(missing)}")
    if extra:
        problems.append(f"{label}: unexpected or misassigned journey(s): {', '.join(extra)}")

    return problems, verified_rows


def cmd_finalize(args) -> int:
    problems: list[str] = []

    try:
        job_outcomes = json.loads(args.job_outcomes)
    except Exception as e:
        print(f"FAIL: invalid --job-outcomes JSON: {e}", file=sys.stderr)
        return 1

    for req_job in ("gate-core", "verify-ui"):
        outcome = job_outcomes.get(req_job)
        if outcome != "success":
            problems.append(f"required job {req_job} outcome is {outcome!r}, expected 'success'")

    if not HEX40.fullmatch(args.expected_commit):
        problems.append(f"invalid --expected-commit: {args.expected_commit!r}")
    if not HEX40.fullmatch(args.expected_tree):
        problems.append(f"invalid --expected-tree: {args.expected_tree!r}")
    if not HEX64.fullmatch(args.expected_manifest_sha256):
        problems.append(f"invalid --expected-manifest-sha256: {args.expected_manifest_sha256!r}")

    try:
        expected_pin = resolve_expected_pin(args)
    except Exception as e:
        problems.append(str(e))
        expected_pin = ""

    repo = pathlib.Path(args.repo)
    try:
        head = git_rev_parse(repo, "HEAD")
        tree = git_rev_parse(repo, "HEAD^{tree}")
        if head != args.expected_commit:
            problems.append(f"repo HEAD {head} does not match expected commit {args.expected_commit}")
        if tree != args.expected_tree:
            problems.append(f"repo tree {tree} does not match expected tree {args.expected_tree}")
        actual_pin = compute_scenarios_digest(repo)
        if expected_pin and actual_pin != expected_pin:
            problems.append(f"repo scenarios pin {actual_pin} does not match expected pin {expected_pin}")
        catalog = load_journey_catalog(repo)
    except Exception as e:
        problems.append(str(e))
        catalog = []

    manifest_path = pathlib.Path(args.manifest)
    manifest = None
    if not manifest_path.is_file():
        problems.append(f"manifest not found: {manifest_path}")
    else:
        got_digest = sha256_file(manifest_path)
        if got_digest != args.expected_manifest_sha256:
            problems.append(
                f"manifest sha256 mismatch (got {got_digest}, expected {args.expected_manifest_sha256})"
            )
        try:
            manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        except Exception as e:
            problems.append(f"invalid manifest JSON: {e}")

    if manifest is not None:
        if manifest.get("schema_version") != SCHEMA_VERSION:
            problems.append(f"manifest schema_version is {manifest.get('schema_version')!r}")
        if manifest.get("commit") != args.expected_commit:
            problems.append(
                f"manifest commit {manifest.get('commit')!r} != expected {args.expected_commit!r}"
            )
        if manifest.get("tree") != args.expected_tree:
            problems.append(
                f"manifest tree {manifest.get('tree')!r} != expected {args.expected_tree!r}"
            )
        if str(manifest.get("run_id")) != str(args.run_id):
            problems.append(
                f"manifest run_id {manifest.get('run_id')!r} != expected {args.run_id!r}"
            )
        core_attempt = str(args.core_run_attempt or args.run_attempt)
        if str(manifest.get("run_attempt")) != core_attempt:
            problems.append(
                f"manifest run_attempt {manifest.get('run_attempt')!r} != expected core attempt {core_attempt!r}"
            )
        if expected_pin and manifest.get("scenarios_sha256") != expected_pin:
            problems.append(
                f"manifest scenarios_sha256 {manifest.get('scenarios_sha256')!r} != expected {expected_pin!r}"
            )
        binary_sha = manifest.get("binary_sha256", "")
        if not isinstance(binary_sha, str) or not HEX64.fullmatch(binary_sha):
            problems.append(f"manifest binary_sha256 is invalid: {binary_sha!r}")

        m_all = manifest.get("all_journeys")
        if catalog and m_all != catalog:
            problems.append("manifest all_journeys does not match journeys.json in target commit")

        shard_count = manifest.get("shard_count")
        core_journeys = manifest.get("core_journeys")
        shards = manifest.get("shards")
        if not isinstance(shard_count, int) or shard_count < 1:
            problems.append(f"invalid manifest shard_count: {shard_count!r}")
            shard_count = 0
        if not isinstance(core_journeys, list) or not core_journeys:
            problems.append("manifest core_journeys is missing or empty")
            core_journeys = []
        if not isinstance(shards, dict):
            problems.append("manifest shards map is missing")
            shards = {}

        # Verify manifest itself partitions the catalog cleanly.
        planned_seen: dict[str, str] = {}
        for jid in core_journeys:
            if jid in planned_seen:
                problems.append(f"manifest lists duplicate journey {jid}")
            planned_seen[jid] = "core"
        expected_shard_keys = [str(i) for i in range(1, shard_count + 1)]
        if sorted(shards.keys()) != sorted(expected_shard_keys):
            problems.append(
                f"manifest shard keys {sorted(shards.keys())} != expected {expected_shard_keys}"
            )
        for sk in expected_shard_keys:
            s_ids = shards.get(sk)
            if not isinstance(s_ids, list) or not s_ids:
                problems.append(f"manifest shard {sk} is missing or empty")
                continue
            for jid in s_ids:
                if jid in planned_seen:
                    problems.append(
                        f"manifest assigns journey {jid} more than once ({planned_seen[jid]} and shard {sk})"
                    )
                planned_seen[jid] = f"shard-{sk}"
        if catalog:
            p_missing = sorted(set(catalog) - set(planned_seen.keys()))
            p_unknown = sorted(set(planned_seen.keys()) - set(catalog))
            if p_missing:
                problems.append(f"manifest omits journey(s): {', '.join(p_missing)}")
            if p_unknown:
                problems.append(f"manifest contains unknown journey(s): {', '.join(p_unknown)}")

        # Verify core-meta.json.
        core_meta_path = pathlib.Path(args.core_result_file)
        core_meta = None
        if not core_meta_path.is_file():
            problems.append(f"core metadata file not found: {core_meta_path}")
        else:
            try:
                core_meta = json.loads(core_meta_path.read_text(encoding="utf-8"))
            except Exception as e:
                problems.append(f"invalid core metadata JSON: {e}")

        if core_meta is not None:
            if core_meta.get("commit") != args.expected_commit:
                problems.append(
                    f"core-meta commit {core_meta.get('commit')!r} != expected {args.expected_commit!r}"
                )
            if core_meta.get("tree") != args.expected_tree:
                problems.append(
                    f"core-meta tree {core_meta.get('tree')!r} != expected {args.expected_tree!r}"
                )
            if core_meta.get("binary_sha256") != binary_sha:
                problems.append("core-meta binary_sha256 does not match manifest")
            if expected_pin and core_meta.get("scenarios_sha256") != expected_pin:
                problems.append("core-meta scenarios_sha256 does not match expected pin")
            if str(core_meta.get("run_id")) != str(args.run_id):
                problems.append(
                    f"core-meta run_id {core_meta.get('run_id')!r} != expected {args.run_id!r}"
                )
            if str(core_meta.get("run_attempt")) != core_attempt:
                problems.append(
                    f"core-meta run_attempt {core_meta.get('run_attempt')!r} != expected core attempt {core_attempt!r}"
                )
            if core_meta.get("exit_code") != 0:
                problems.append(f"core-meta exit_code is {core_meta.get('exit_code')!r}, expected 0")
            if core_meta.get("failed_count") != 0:
                problems.append(f"core-meta failed_count is {core_meta.get('failed_count')!r}, expected 0")
            if core_meta.get("pending_count") != 0:
                problems.append(f"core-meta pending_count is {core_meta.get('pending_count')!r}, expected 0")
            if core_meta.get("core_steps_ok") is not True:
                problems.append(f"core-meta core_steps_ok is {core_meta.get('core_steps_ok')!r}, expected True")

        # Verify core verify-evidence/results.json (e.g. j17).
        all_verified: dict[str, tuple[str, dict]] = {}
        core_ev = pathlib.Path(args.core_evidence_dir)
        c_probs, c_rows = verify_results_bundle(
            "gate-core",
            core_ev / "results.json",
            core_ev,
            core_journeys,
            args.expected_commit,
            binary_sha,
            expected_pin,
        )
        problems.extend(c_probs)
        for jid, row in c_rows.items():
            all_verified[jid] = ("gate-core", row)

        # Verify each shard's shard-meta.json and verify-evidence/results.json.
        shards_dir = pathlib.Path(args.shards_dir)
        for sk in expected_shard_keys:
            s_dir = shards_dir / f"shard-{sk}"
            s_meta_path = s_dir / "shard-meta.json"
            expected_s_ids = shards.get(sk) or []
            if not s_meta_path.is_file():
                problems.append(f"shard-{sk}: shard-meta.json not found at {s_meta_path}")
            else:
                try:
                    sm = json.loads(s_meta_path.read_text(encoding="utf-8"))
                except Exception as e:
                    problems.append(f"shard-{sk}: invalid shard-meta.json: {e}")
                    sm = None
                if sm is not None:
                    if str(sm.get("shard")) != sk:
                        problems.append(f"shard-{sk}: metadata shard is {sm.get('shard')!r}")
                    if sm.get("manifest_sha256") != args.expected_manifest_sha256:
                        problems.append(f"shard-{sk}: metadata manifest_sha256 mismatch")
                    if sm.get("commit") != args.expected_commit:
                        problems.append(f"shard-{sk}: metadata commit mismatch")
                    if sm.get("tree") != args.expected_tree:
                        problems.append(f"shard-{sk}: metadata tree mismatch")
                    if sm.get("binary_sha256") != binary_sha:
                        problems.append(f"shard-{sk}: metadata binary_sha256 mismatch")
                    if expected_pin and sm.get("scenarios_sha256") != expected_pin:
                        problems.append(f"shard-{sk}: metadata scenarios_sha256 mismatch")
                    if str(sm.get("run_id")) != str(args.run_id):
                        problems.append(f"shard-{sk}: metadata run_id mismatch")
                    sm_core_attempt = str(sm.get("core_run_attempt") or sm.get("run_attempt"))
                    if sm_core_attempt != core_attempt:
                        problems.append(
                            f"shard-{sk}: metadata core_run_attempt {sm_core_attempt!r} != expected {core_attempt!r}"
                        )
                    try:
                        s_att = int(str(sm.get("run_attempt")))
                        c_att = int(core_attempt)
                        cur_att = int(str(args.run_attempt))
                        if not (c_att <= s_att <= cur_att):
                            problems.append(
                                f"shard-{sk}: metadata run_attempt {s_att} outside [{c_att}, {cur_att}]"
                            )
                    except ValueError:
                        problems.append(f"shard-{sk}: invalid metadata run_attempt {sm.get('run_attempt')!r}")
                    if sm.get("assigned") != expected_s_ids:
                        problems.append(f"shard-{sk}: metadata assigned journeys do not match manifest")
                    if sm.get("exit_code") != 0:
                        problems.append(f"shard-{sk}: exit_code is {sm.get('exit_code')!r}, expected 0")
                    if sm.get("secret_scan_exit_code") != 0:
                        problems.append(
                            f"shard-{sk}: secret_scan_exit_code is {sm.get('secret_scan_exit_code')!r}, expected 0"
                        )

            s_ev = s_dir / "verify-evidence"
            s_probs, s_rows = verify_results_bundle(
                f"shard-{sk}",
                s_ev / "results.json",
                s_ev,
                expected_s_ids,
                args.expected_commit,
                binary_sha,
                expected_pin,
            )
            problems.extend(s_probs)
            for jid, row in s_rows.items():
                if jid in all_verified:
                    prev_owner, _ = all_verified[jid]
                    problems.append(f"duplicate verified journey {jid} across {prev_owner} and shard-{sk}")
                else:
                    all_verified[jid] = (f"shard-{sk}", row)

        # Exact-once union coverage check against rebuilt catalog.
        if catalog:
            missing_final = sorted(set(catalog) - set(all_verified.keys()))
            extra_final = sorted(set(all_verified.keys()) - set(catalog))
            if missing_final:
                problems.append(f"final coverage missing journey(s): {', '.join(missing_final)}")
            if extra_final:
                problems.append(f"final coverage has unknown journey(s): {', '.join(extra_final)}")

        # Print merged journey table.
        print(f"================ VERIFY-UI SHARD SUMMARY @ {args.expected_commit[:12]} ================")
        for jid in catalog:
            if jid in all_verified:
                owner, row = all_verified[jid]
                print(
                    f"  {jid:5s} {row.get('status', '?'):8s} {str(row.get('seconds', '?')):>6s}s  [{owner}]"
                )
            else:
                print(f"  {jid:5s} MISSING")
        print(f"verified journeys: {len(all_verified)}/{len(catalog)}")

    if problems:
        print("FINALIZE: FAILED")
        for p in problems:
            print(f"  - {p}")
        return 1

    print(f"FINALIZE: OK ({len(catalog)} journeys verified exact-once across gate-core + {manifest['shard_count']} shards)")
    return 0


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(description="Release gate UI shard planner and verifier")
    sub = ap.add_subparsers(dest="cmd", required=True)

    p_plan = sub.add_parser("plan")
    p_plan.add_argument("--repo", required=True)
    p_plan.add_argument("--binary", required=True)
    p_plan.add_argument("--weights", required=True)
    p_plan.add_argument("--shards", type=int, default=3)
    p_plan.add_argument("--core-journeys", default="j17")
    p_plan.add_argument("--expected-scenarios-pin")
    p_plan.add_argument("--pin-from")
    p_plan.add_argument("--run-id", required=True)
    p_plan.add_argument("--run-attempt", required=True)
    p_plan.add_argument("--out", required=True)
    p_plan.add_argument("--digest-out")
    p_plan.set_defaults(func=cmd_plan)

    p_vsi = sub.add_parser("verify-shard-inputs")
    p_vsi.add_argument("--manifest", required=True)
    p_vsi.add_argument("--expected-manifest-sha256", required=True)
    p_vsi.add_argument("--repo", required=True)
    p_vsi.add_argument("--binary", required=True)
    p_vsi.add_argument("--shard", required=True)
    p_vsi.add_argument("--expected-scenarios-pin")
    p_vsi.add_argument("--pin-from")
    p_vsi.add_argument("--run-id", required=True)
    p_vsi.add_argument("--run-attempt", required=True)
    p_vsi.set_defaults(func=cmd_verify_shard_inputs)

    p_rec = sub.add_parser("record-shard")
    p_rec.add_argument("--shard", required=True)
    p_rec.add_argument("--manifest-sha256", required=True)
    p_rec.add_argument("--commit", required=True)
    p_rec.add_argument("--tree", required=True)
    p_rec.add_argument("--binary-sha256", required=True)
    p_rec.add_argument("--scenarios-sha256", required=True)
    p_rec.add_argument("--run-id", required=True)
    p_rec.add_argument("--run-attempt", required=True)
    p_rec.add_argument("--core-run-attempt")
    p_rec.add_argument("--assigned", required=True)
    p_rec.add_argument("--exit-code", required=True, type=int)
    p_rec.add_argument("--secret-scan-exit-code", required=True, type=int)
    p_rec.add_argument("--out", required=True)
    p_rec.set_defaults(func=cmd_record_shard)

    p_fin = sub.add_parser("finalize")
    p_fin.add_argument("--manifest", required=True)
    p_fin.add_argument("--expected-manifest-sha256", required=True)
    p_fin.add_argument("--repo", required=True)
    p_fin.add_argument("--expected-commit", required=True)
    p_fin.add_argument("--expected-tree", required=True)
    p_fin.add_argument("--expected-scenarios-pin")
    p_fin.add_argument("--pin-from")
    p_fin.add_argument("--run-id", required=True)
    p_fin.add_argument("--run-attempt", required=True)
    p_fin.add_argument("--core-run-attempt")
    p_fin.add_argument("--core-result-file", required=True)
    p_fin.add_argument("--core-evidence-dir", required=True)
    p_fin.add_argument("--shards-dir", required=True)
    p_fin.add_argument("--job-outcomes", required=True)
    p_fin.set_defaults(func=cmd_finalize)

    return ap


def main(argv=None) -> int:
    ap = build_parser()
    args = ap.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
