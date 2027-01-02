#!/usr/bin/env python3
"""Unit and workflow-structure tests for sharded verify-ui in release-gate.yml."""
import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SHARDS_PY = ROOT / "scripts" / "release-gate-shards.py"
WEIGHTS_JSON = ROOT / "scripts" / "release-gate-journey-weights.json"
GATE_SH = ROOT / "scripts" / "release-gate.sh"
WORKFLOW_YML = ROOT / ".github" / "workflows" / "release-gate.yml"
CODEOWNERS = ROOT / ".github" / "CODEOWNERS"
CI_YML = ROOT / ".github" / "workflows" / "ci.yml"


def run(argv, cwd=None, env=None):
    return subprocess.run(argv, cwd=cwd, env=env, capture_output=True, text=True)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def parse_jobs(yml_text: str) -> dict[str, str]:
    jobs_text = yml_text.split("\njobs:\n", 1)[1]
    return {
        m.group(1): m.group(2)
        for m in re.finditer(r"^  ([A-Za-z0-9_-]+):\n(.*?)(?=^  \S|\Z)", jobs_text, re.M | re.S)
    }


class WorkflowAndGateStructure(unittest.TestCase):
    def setUp(self):
        self.yml = WORKFLOW_YML.read_text(encoding="utf-8")
        self.jobs = parse_jobs(self.yml)
        self.gate_sh = GATE_SH.read_text(encoding="utf-8")

    def test_expected_jobs_exist_and_legacy_gate_removed(self):
        self.assertEqual(set(self.jobs.keys()), {"gate-core", "verify-ui", "gate-finalize", "ledger"})
        self.assertNotIn("gate", self.jobs)

    def test_permissions_are_least_privilege(self):
        # verify-ui has contents: read ONLY
        ui = self.jobs["verify-ui"]
        m = re.search(r"^    permissions:\n((?:      .*\n)+)", ui, re.M)
        self.assertIsNotNone(m, "verify-ui must declare permissions")
        self.assertEqual(m.group(1).strip(), "contents: read")

        # ledger is the ONLY job with contents: write
        writers = [n for n, b in self.jobs.items() if re.search(r"contents:\s*write", b)]
        self.assertEqual(writers, ["ledger"])

    def test_verify_ui_matrix_and_guardrails(self):
        ui = self.jobs["verify-ui"]
        self.assertIn("runs-on: ubuntu-24.04", ui)
        self.assertIn("fail-fast: false", ui)
        self.assertIn("shard: [1, 2, 3]", ui)
        self.assertNotIn("continue-on-error", ui)
        self.assertIn("node-version: 22.22.2", ui)
        self.assertIn("VERIFY_NODE22=", ui)
        self.assertIn("verify-shard-inputs", ui)
        self.assertIn("scan-secrets.py", ui)
        self.assertIn("chmod +x", ui)
        self.assertIn("if-no-files-found: error", ui)

    def test_gate_core_runs_j17_and_uploads_pinned_bundle(self):
        core = self.jobs["gate-core"]
        self.assertIn("--verify-only j17", core)
        self.assertIn("--export-binary", core)
        self.assertIn("--core-meta-out", core)
        self.assertIn("release-gate-shards.py plan", core)
        self.assertIn("manifest_sha256", core)
        self.assertIn("if-no-files-found: error", core)
        self.assertRegex(core, r"retention-days:\s*[1-3]\b")
        self.assertNotIn("GATE: ALL PASS", core)
        # gate-core posts pending only, never final success/failure
        self.assertNotIn("state=success", core)
        self.assertNotIn('state="$state"', core)

    def test_gate_finalize_is_only_final_status_and_all_pass_job(self):
        fin = self.jobs["gate-finalize"]
        self.assertIn("needs: [gate-core, verify-ui]", fin)
        self.assertIn("if: always()", fin)
        self.assertIn("release-gate-shards.py finalize", fin)
        self.assertIn("scan-secrets.py", fin)
        self.assertIn("GATE: ALL PASS", fin)
        self.assertIn('state="$state"', fin)
        self.assertIn("ledger-append.py --dry-run", fin)
        self.assertIn("if: steps.finalize.outputs.result != 'PASS'", fin)

    def test_ledger_depends_on_gate_finalize(self):
        led = self.jobs["ledger"]
        self.assertIn("needs: gate-finalize", led)
        self.assertIn("needs.gate-finalize.outputs.result == 'PASS'", led)
        self.assertIn("needs.gate-finalize.outputs.release_run == 'yes'", led)
        self.assertIn("needs.gate-finalize.outputs.tree", led)

    def test_all_actions_pinned_to_40_hex_sha(self):
        uses = re.findall(r"^\s*-?\s*uses:\s*(\S+)", self.yml, re.M)
        self.assertGreater(len(uses), 5)
        for u in uses:
            self.assertRegex(u, r"^[^@]+@[0-9a-f]{40}$", f"unpinned action: {u}")

    def test_pr_paths_codeowners_and_ci_wired(self):
        for rel in ("scripts/release-gate-shards.py", "scripts/release-gate-journey-weights.json"):
            self.assertIn(rel, self.yml)
            self.assertIn("/" + rel, CODEOWNERS.read_text(encoding="utf-8"))
        ci = CI_YML.read_text(encoding="utf-8")
        self.assertIn("bash scripts/tests/release-gate-shards.sh", ci)
        self.assertIn("bash scripts/tests/release-gate-timeout.sh", ci)

    def test_weights_file_outside_scenarios_and_valid(self):
        self.assertTrue(WEIGHTS_JSON.is_file())
        self.assertNotIn("scenarios", WEIGHTS_JSON.parts)
        data = json.loads(WEIGHTS_JSON.read_text(encoding="utf-8"))
        self.assertGreater(float(data["default_seconds"]), 0)
        self.assertIsInstance(data["weights"], dict)
        self.assertGreaterEqual(len(data["weights"]), 26)

    def test_release_gate_sh_rejects_empty_verify_only_and_guards_all_pass(self):
        # Must check flag presence before invoking release-gate.sh so parent fails immediately
        self.assertIn("--verify-only", self.gate_sh)
        self.assertIn("--export-binary", self.gate_sh)
        self.assertIn("--core-meta-out", self.gate_sh)
        # Empty --verify-only must exit 2 before tool checks
        clean_env = {"PATH": "/usr/bin:/bin", "BUILD_ENV": "/nonexistent", "SRC": "/nonexistent"}
        for bad_val in ("", "   ", ","):
            p = subprocess.run(
                ["bash", str(GATE_SH), "--release", "--verify-only", bad_val, "a" * 40],
                env=clean_env,
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(p.returncode, 2, p.stdout + p.stderr)
            self.assertIn("--verify-only", p.stderr)
        # Partial mode prints GATE: CORE PASS, never GATE: ALL PASS
        self.assertIn("GATE: CORE PASS", self.gate_sh)
        self.assertIn("if [ $PARTIAL_MODE -eq 1 ]; then", self.gate_sh)
        self.assertLess(
            self.gate_sh.index("if [ $PARTIAL_MODE -eq 1 ]; then"),
            self.gate_sh.rindex('echo "GATE: ALL PASS"'),
        )


    def test_exported_and_restored_binary_keeps_sparkdown_name(self):
        import tarfile
        import textwrap

        def step_run(name):
            marker = f"      - name: {name}\n"
            self.assertIn(marker, self.yml)
            block = self.yml.split(marker, 1)[1].split("\n      - ", 1)[0]
            run_block = block.split("        run: |\n", 1)[1]
            return textwrap.dedent(run_block)

        core = self.jobs["gate-core"]
        exported = re.search(r'--export-binary\s+"([^"]+)"', core)
        self.assertIsNotNone(exported)
        self.assertEqual(pathlib.PurePosixPath(exported.group(1)).name, "sparkdown")
        planned = re.search(r'release-gate-shards\.py plan.*?\n\s*--binary\s+"([^"]+)"', core, re.S)
        self.assertIsNotNone(planned)
        self.assertEqual(planned.group(1), exported.group(1))
        restored = re.search(r'^\s*BIN="([^"]+)"', self.jobs["verify-ui"], re.M)
        self.assertIsNotNone(restored)
        self.assertEqual(pathlib.PurePosixPath(restored.group(1)).name, "sparkdown")

        # Execute the actual archive and restore commands from the workflow.
        with tempfile.TemporaryDirectory(prefix="rg-binary-name-") as d:
            root = pathlib.Path(d)
            work, shard = root / "core", root / "shard"
            (shard / "bin").mkdir(parents=True)
            (shard / "bundle").mkdir()
            env = {**os.environ, "GATE_WORK": str(work), "SHARD_WORK": str(shard)}
            dest = pathlib.Path(exported.group(1).replace("$GATE_WORK", str(work)))
            dest.parent.mkdir(parents=True)
            dest.write_text("#!/bin/sh\nexit 0\n")
            pack = [l.strip() for l in step_run("Build shard manifest and archive release binary").splitlines()
                    if l.strip().startswith("tar ")]
            unpack = [l.strip() for l in step_run("Verify shard inputs and run verify-ui shard").splitlines()
                      if l.strip().startswith(("tar ", "BIN=", "chmod +x"))]
            self.assertEqual(len(pack), 1)
            self.assertEqual(len(unpack), 3)
            p = subprocess.run(["bash", "-e", "-c", pack[0]], env=env, capture_output=True, text=True)
            self.assertEqual(p.returncode, 0, p.stderr)
            archives = list(work.glob("*.tar"))
            self.assertEqual(len(archives), 1)
            shutil.copy(archives[0], shard / "bundle" / archives[0].name)
            with tarfile.open(archives[0]) as tf:
                self.assertEqual(tf.getnames(), ["sparkdown"])
            p = subprocess.run(["bash", "-e", "-c", "\n".join(unpack) + '\nprintf "%s" "$BIN"'],
                               env=env, capture_output=True, text=True)
            self.assertEqual(p.returncode, 0, p.stderr)
            got = pathlib.Path(p.stdout)
            self.assertEqual(got.name, "sparkdown")
            self.assertTrue(os.access(got, os.X_OK))
            self.assertEqual(got.read_bytes(), dest.read_bytes())

    def test_failed_shard_stops_harness_scans_logs_and_records_result(self):
        import textwrap
        marker = "      - name: Verify shard inputs and run verify-ui shard\n"
        block = self.yml.split(marker, 1)[1].split("\n      - ", 1)[0]
        script = textwrap.dedent(block.split("        run: |\n", 1)[1])
        script = 'SKILL="$SHARD_WORK/repo/.cursor/skills/verify-sparkdown"' + script.split(
            'SKILL="$SHARD_WORK/repo/.cursor/skills/verify-sparkdown"', 1)[1]
        script = re.sub(r"\$\{\{.*?\}\}", "1", script)
        for verify_exit, scan_exit in ((0, 0), (1, 0), (0, 1)):
            with self.subTest(verify_exit=verify_exit, scan_exit=scan_exit), \
                    tempfile.TemporaryDirectory(prefix="rg-shard-result-") as d:
                root = pathlib.Path(d)
                skill = root / "repo/.cursor/skills/verify-sparkdown/scripts"
                skill.mkdir(parents=True)
                (root / "logs").mkdir()
                (root / "scripts").mkdir()
                (skill / "harness.py").write_text(
                    "import os,sys\n"
                    "open(os.environ['SHARD_WORK']+'/events','a').write('harness '+sys.argv[1]+'\\n')\n")
                (skill / "verify.py").write_text(
                    "import os,sys\n"
                    "if '--print-scenarios-hash' in sys.argv: print('pin')\n"
                    "else: sys.exit(int(os.environ['VERIFY_EXIT']))\n")
                (root / "scripts/scan-secrets.py").write_text(
                    "import os,sys\n"
                    "open(os.environ['SHARD_WORK']+'/events','a').write('scan\\n')\n"
                    "sys.exit(int(os.environ['SCAN_EXIT']))\n")
                (root / "scripts/release-gate-shards.py").write_text(
                    "import os,sys,json\n"
                    "json.dump(sys.argv[1:],open(os.environ['SHARD_WORK']+'/shard-meta.json','w'))\n")
                binary = root / "sparkdown"
                binary.write_text("binary")
                env = {**os.environ, "SHARD_WORK": d, "BIN": str(binary), "SHARD": "1",
                       "ONLY_IDS": "j01", "VERIFY_EXIT": str(verify_exit), "SCAN_EXIT": str(scan_exit),
                       "MANIFEST_SHA256": "m", "TARGET_SHA": "c", "EXPECTED_TREE": "t", "CORE_ATTEMPT": "1"}
                p = subprocess.run(["bash", "-e", "-c", script], cwd=d, env=env,
                                   capture_output=True, text=True, timeout=10)
                self.assertEqual(p.returncode, 1 if verify_exit or scan_exit else 0, p.stdout + p.stderr)
                self.assertEqual((root / "events").read_text().splitlines(),
                                 ["harness up", "harness down", "scan"])
                recorded = json.loads((root / "shard-meta.json").read_text())
                self.assertEqual(recorded[recorded.index("--exit-code") + 1], str(verify_exit))
                self.assertEqual(recorded[recorded.index("--secret-scan-exit-code") + 1], str(scan_exit))

class ShardPlannerAndVerifier(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="rg-shards-test-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)

        # Build a tiny local git repo containing the real scenarios/ directory
        self.repo = self.tmp / "repo"
        self.repo.mkdir()
        scen_dst = self.repo / ".cursor" / "skills" / "verify-sparkdown" / "scenarios"
        shutil.copytree(ROOT / ".cursor" / "skills" / "verify-sparkdown" / "scenarios", scen_dst)
        git_env = {
            **os.environ,
            "GIT_AUTHOR_NAME": "Test",
            "GIT_AUTHOR_EMAIL": "test@example.com",
            "GIT_COMMITTER_NAME": "Test",
            "GIT_COMMITTER_EMAIL": "test@example.com",
        }
        for cmd in (
            ["git", "init", "-q"],
            ["git", "add", "."],
            ["git", "commit", "-q", "-m", "init"],
        ):
            p = run(cmd, cwd=self.repo, env=git_env)
            self.assertEqual(p.returncode, 0, p.stderr)

        self.commit = run(["git", "rev-parse", "HEAD"], cwd=self.repo).stdout.strip()
        self.tree = run(["git", "rev-parse", "HEAD^{tree}"], cwd=self.repo).stdout.strip()

        self.bin = self.tmp / "sparkdown"
        self.bin.write_bytes(b"fake-release-binary-content-v1\n")
        self.bin_sha = sha256_bytes(self.bin.read_bytes())

        self.pin = re.search(
            r'^readonly SCENARIOS_PIN="([0-9a-f]{64})"$',
            GATE_SH.read_text(encoding="utf-8"),
            re.M,
        ).group(1)

        self.run_id = "999000111"
        self.run_attempt = "1"
        self.manifest_path = self.tmp / "shard-manifest.json"
        self.digest_path = self.tmp / "shard-manifest.sha256"

        p = run([
            sys.executable, str(SHARDS_PY), "plan",
            "--repo", str(self.repo),
            "--binary", str(self.bin),
            "--weights", str(WEIGHTS_JSON),
            "--shards", "3",
            "--core-journeys", "j17",
            "--pin-from", str(GATE_SH),
            "--run-id", self.run_id,
            "--run-attempt", self.run_attempt,
            "--out", str(self.manifest_path),
            "--digest-out", str(self.digest_path),
        ])
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        self.manifest_digest = self.digest_path.read_text(encoding="utf-8").strip()
        self.manifest = json.loads(self.manifest_path.read_text(encoding="utf-8"))

    def make_valid_finalize_tree(self, desktop_journey=None, desktop_evidence=None):
        """Create a complete, valid core + 3-shard output tree for finalize tests."""
        work = pathlib.Path(tempfile.mkdtemp(prefix="fin-", dir=self.tmp))
        core_ev = work / "core-ev"
        core_ev.mkdir()
        core_meta = work / "core-meta.json"
        core_meta.write_text(json.dumps({
            "schema_version": 1,
            "commit": self.commit,
            "tree": self.tree,
            "binary_sha256": self.bin_sha,
            "scenarios_sha256": self.pin,
            "run_id": self.run_id,
            "run_attempt": self.run_attempt,
            "verify_only": ["j17"],
            "exit_code": 0,
            "failed_count": 0,
            "pending_count": 0,
            "core_steps_ok": True,
            "results": ["PASS 1s clone"],
        }), encoding="utf-8")

        def build_rows(ids, ev_dir):
            rows = []
            for jid in ids:
                if jid == desktop_journey:
                    row = {
                        "id": jid,
                        "recheck": jid[1:],
                        "title": f"journey {jid}",
                        "status": "DESKTOP",
                        "detail": "desktop route",
                        "seconds": 5.0,
                        "evidence": desktop_evidence if desktop_evidence is not None else [],
                        "ok": True,
                    }
                else:
                    row = {
                        "id": jid,
                        "recheck": jid[1:],
                        "title": f"journey {jid}",
                        "status": "PASS",
                        "detail": "ok",
                        "seconds": 5.0,
                        "evidence": [],
                        "ok": True,
                    }
                rows.append(row)
            return {
                "app": "SparkDown 0.4.10",
                "binary_sha256": self.bin_sha,
                "commit": self.commit,
                "repo_head": self.commit,
                "scenarios_sha256": self.pin,
                "journeys": rows,
                "ok": True,
                "failed": [],
            }

        (core_ev / "results.json").write_text(
            json.dumps(build_rows(self.manifest["core_journeys"], core_ev)), encoding="utf-8"
        )

        shards_dir = work / "shards"
        for sk, s_ids in self.manifest["shards"].items():
            sd = shards_dir / f"shard-{sk}"
            ev = sd / "verify-evidence"
            ev.mkdir(parents=True)
            if desktop_journey in s_ids and desktop_evidence:
                for rel in (desktop_evidence if isinstance(desktop_evidence, list) else [desktop_evidence]):
                    if not os.path.isabs(rel) and ".." not in rel:
                        fp = ev / rel
                        fp.parent.mkdir(parents=True, exist_ok=True)
                        fp.write_bytes(b"png-bytes")
            (ev / "results.json").write_text(json.dumps(build_rows(s_ids, ev)), encoding="utf-8")
            p = run([
                sys.executable, str(SHARDS_PY), "record-shard",
                "--shard", sk,
                "--manifest-sha256", self.manifest_digest,
                "--commit", self.commit,
                "--tree", self.tree,
                "--binary-sha256", self.bin_sha,
                "--scenarios-sha256", self.pin,
                "--run-id", self.run_id,
                "--run-attempt", self.run_attempt,
                "--assigned", ",".join(s_ids),
                "--exit-code", "0",
                "--secret-scan-exit-code", "0",
                "--out", str(sd / "shard-meta.json"),
            ])
            self.assertEqual(p.returncode, 0, p.stderr)

        return work, core_meta, core_ev, shards_dir

    def run_finalize(self, core_meta, core_ev, shards_dir, manifest_path=None,
                     manifest_digest=None, commit=None, tree=None, pin=None,
                     run_id=None, run_attempt=None, core_run_attempt=None, outcomes=None):
        cmd = [
            sys.executable, str(SHARDS_PY), "finalize",
            "--manifest", str(manifest_path or self.manifest_path),
            "--expected-manifest-sha256", manifest_digest or self.manifest_digest,
            "--repo", str(self.repo),
            "--expected-commit", commit or self.commit,
            "--expected-tree", tree or self.tree,
            "--expected-scenarios-pin", pin or self.pin,
            "--run-id", run_id or self.run_id,
            "--run-attempt", run_attempt or self.run_attempt,
            "--core-result-file", str(core_meta),
            "--core-evidence-dir", str(core_ev),
            "--shards-dir", str(shards_dir),
            "--job-outcomes", json.dumps(outcomes or {"gate-core": "success", "verify-ui": "success"}),
        ]
        if core_run_attempt is not None:
            cmd.extend(["--core-run-attempt", str(core_run_attempt)])
        return run(cmd)

    def test_plan_exact_once_and_balanced(self):
        self.assertEqual(len(self.manifest["all_journeys"]), 26)
        self.assertEqual(self.manifest["core_journeys"], ["j17"])
        self.assertEqual(set(self.manifest["shards"].keys()), {"1", "2", "3"})
        seen = list(self.manifest["core_journeys"])
        for sk in ("1", "2", "3"):
            self.assertTrue(self.manifest["shards"][sk])
            seen.extend(self.manifest["shards"][sk])
        self.assertEqual(len(seen), 26)
        self.assertEqual(set(seen), set(self.manifest["all_journeys"]))
        # Verify weights are balanced within 15s across the 3 shards
        w = json.loads(WEIGHTS_JSON.read_text(encoding="utf-8"))["weights"]
        totals = [sum(w[j] for j in self.manifest["shards"][sk]) for sk in ("1", "2", "3")]
        self.assertLess(max(totals) - min(totals), 15.0, f"unbalanced shards: {totals}")

    def test_plan_rejects_bad_pin_and_unknown_core_journey(self):
        p = run([
            sys.executable, str(SHARDS_PY), "plan",
            "--repo", str(self.repo), "--binary", str(self.bin),
            "--weights", str(WEIGHTS_JSON), "--shards", "3",
            "--core-journeys", "j17", "--expected-scenarios-pin", "0" * 64,
            "--run-id", "1", "--run-attempt", "1", "--out", str(self.tmp / "m1.json"),
        ])
        self.assertEqual(p.returncode, 1)
        p2 = run([
            sys.executable, str(SHARDS_PY), "plan",
            "--repo", str(self.repo), "--binary", str(self.bin),
            "--weights", str(WEIGHTS_JSON), "--shards", "3",
            "--core-journeys", "j99", "--expected-scenarios-pin", self.pin,
            "--run-id", "1", "--run-attempt", "1", "--out", str(self.tmp / "m2.json"),
        ])
        self.assertEqual(p2.returncode, 1)

    def test_verify_shard_inputs_pass_and_reject_mismatches(self):
        base_args = [
            sys.executable, str(SHARDS_PY), "verify-shard-inputs",
            "--manifest", str(self.manifest_path),
            "--expected-manifest-sha256", self.manifest_digest,
            "--repo", str(self.repo),
            "--binary", str(self.bin),
            "--shard", "1",
            "--expected-scenarios-pin", self.pin,
            "--run-id", self.run_id,
            "--run-attempt", self.run_attempt,
        ]
        ok = run(base_args)
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertEqual(ok.stdout.strip(), ",".join(self.manifest["shards"]["1"]))

        # Mismatched manifest digest
        bad_digest = base_args[:]
        bad_digest[bad_digest.index("--expected-manifest-sha256") + 1] = "f" * 64
        self.assertEqual(run(bad_digest).returncode, 1)

        # Mismatched binary hash
        other_bin = self.tmp / "other-bin"
        other_bin.write_bytes(b"different-binary")
        bad_bin = base_args[:]
        bad_bin[bad_bin.index("--binary") + 1] = str(other_bin)
        self.assertEqual(run(bad_bin).returncode, 1)

        # Mismatched run_id / attempt / pin / unknown shard
        for flag, val in (("--run-id", "0"), ("--run-attempt", "2"), ("--expected-scenarios-pin", "1" * 64), ("--shard", "9")):
            mut = base_args[:]
            mut[mut.index(flag) + 1] = val
            self.assertEqual(run(mut).returncode, 1, f"expected failure for {flag}={val}")

    def test_finalize_passes_on_valid_all_pass_and_desktop_with_evidence(self):
        _, core_meta, core_ev, shards_dir = self.make_valid_finalize_tree()
        p = self.run_finalize(core_meta, core_ev, shards_dir)
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        self.assertIn("FINALIZE: OK (26 journeys verified exact-once", p.stdout)

        # Also passes when a journey is DESKTOP with non-empty evidence file
        j_s1 = self.manifest["shards"]["1"][0]
        _, cm2, ce2, sd2 = self.make_valid_finalize_tree(
            desktop_journey=j_s1, desktop_evidence=[f"{j_s1}/desktop/shot.png"]
        )
        p2 = self.run_finalize(cm2, ce2, sd2)
        self.assertEqual(p2.returncode, 0, p2.stdout + p2.stderr)

    def test_finalize_rejects_non_success_job_outcomes(self):
        _, core_meta, core_ev, shards_dir = self.make_valid_finalize_tree()
        for bad in (
            {"gate-core": "failure", "verify-ui": "success"},
            {"gate-core": "success", "verify-ui": "failure"},
            {"gate-core": "success", "verify-ui": "cancelled"},
            {"gate-core": "success", "verify-ui": "skipped"},
            {"gate-core": "skipped", "verify-ui": "skipped"},
        ):
            p = self.run_finalize(core_meta, core_ev, shards_dir, outcomes=bad)
            self.assertEqual(p.returncode, 1, f"expected failure for outcomes={bad}")

    def test_finalize_rejects_missing_duplicate_unknown_misassigned_and_empty(self):
        # 1. Missing journey from shard 1
        _, cm, ce, sd = self.make_valid_finalize_tree()
        r1_path = sd / "shard-1" / "verify-evidence" / "results.json"
        r1 = json.loads(r1_path.read_text(encoding="utf-8"))
        dropped = r1["journeys"].pop()
        r1_path.write_text(json.dumps(r1), encoding="utf-8")
        self.assertEqual(self.run_finalize(cm, ce, sd).returncode, 1)

        # 2. Misassigned journey (move dropped journey into shard 2)
        r2_path = sd / "shard-2" / "verify-evidence" / "results.json"
        r2 = json.loads(r2_path.read_text(encoding="utf-8"))
        r2["journeys"].append(dropped)
        r2_path.write_text(json.dumps(r2), encoding="utf-8")
        self.assertEqual(self.run_finalize(cm, ce, sd).returncode, 1)

        # 3. Duplicate journey across shard 1 and shard 2
        _, cm2, ce2, sd2 = self.make_valid_finalize_tree()
        r1p = sd2 / "shard-1" / "verify-evidence" / "results.json"
        r2p = sd2 / "shard-2" / "verify-evidence" / "results.json"
        j_dup = json.loads(r1p.read_text(encoding="utf-8"))["journeys"][0]
        r2d = json.loads(r2p.read_text(encoding="utf-8"))
        r2d["journeys"].append(j_dup)
        r2p.write_text(json.dumps(r2d), encoding="utf-8")
        self.assertEqual(self.run_finalize(cm2, ce2, sd2).returncode, 1)

        # 4. Unknown journey ID
        _, cm3, ce3, sd3 = self.make_valid_finalize_tree()
        r1p = sd3 / "shard-1" / "verify-evidence" / "results.json"
        r1d = json.loads(r1p.read_text(encoding="utf-8"))
        r1d["journeys"].append({"id": "j99", "status": "PASS", "ok": True, "seconds": 1.0, "evidence": []})
        r1p.write_text(json.dumps(r1d), encoding="utf-8")
        self.assertEqual(self.run_finalize(cm3, ce3, sd3).returncode, 1)

        # 5. Empty shard results
        _, cm4, ce4, sd4 = self.make_valid_finalize_tree()
        r1p = sd4 / "shard-1" / "verify-evidence" / "results.json"
        r1d = json.loads(r1p.read_text(encoding="utf-8"))
        r1d["journeys"] = []
        r1p.write_text(json.dumps(r1d), encoding="utf-8")
        self.assertEqual(self.run_finalize(cm4, ce4, sd4).returncode, 1)

    def test_finalize_rejects_bad_statuses_and_bad_desktop_evidence(self):
        for bad_st in ("FAIL", "PARTIAL", "PENDING", "SKIPPED"):
            _, cm, ce, sd = self.make_valid_finalize_tree()
            r1p = sd / "shard-1" / "verify-evidence" / "results.json"
            r1d = json.loads(r1p.read_text(encoding="utf-8"))
            r1d["journeys"][0]["status"] = bad_st
            r1p.write_text(json.dumps(r1d), encoding="utf-8")
            self.assertEqual(self.run_finalize(cm, ce, sd).returncode, 1, f"expected fail for status={bad_st}")

        j_s1 = self.manifest["shards"]["1"][0]
        # DESKTOP without evidence
        _, cm1, ce1, sd1 = self.make_valid_finalize_tree(desktop_journey=j_s1, desktop_evidence=[])
        self.assertEqual(self.run_finalize(cm1, ce1, sd1).returncode, 1)

        # DESKTOP with empty evidence file
        _, cm2, ce2, sd2 = self.make_valid_finalize_tree(
            desktop_journey=j_s1, desktop_evidence=[f"{j_s1}/desktop/empty.png"]
        )
        (sd2 / "shard-1" / "verify-evidence" / j_s1 / "desktop" / "empty.png").write_bytes(b"")
        self.assertEqual(self.run_finalize(cm2, ce2, sd2).returncode, 1)

        # DESKTOP with path-traversal evidence
        _, cm3, ce3, sd3 = self.make_valid_finalize_tree(
            desktop_journey=j_s1, desktop_evidence=["../shard-meta.json"]
        )
        self.assertEqual(self.run_finalize(cm3, ce3, sd3).returncode, 1)

    def test_finalize_rejects_metadata_and_exit_code_mismatches(self):
        # Nonzero shard exit code
        _, cm, ce, sd = self.make_valid_finalize_tree()
        smp = sd / "shard-1" / "shard-meta.json"
        sm = json.loads(smp.read_text(encoding="utf-8"))
        sm["exit_code"] = 1
        smp.write_text(json.dumps(sm), encoding="utf-8")
        self.assertEqual(self.run_finalize(cm, ce, sd).returncode, 1)

        # Nonzero secret_scan_exit_code
        _, cm2, ce2, sd2 = self.make_valid_finalize_tree()
        smp = sd2 / "shard-2" / "shard-meta.json"
        sm = json.loads(smp.read_text(encoding="utf-8"))
        sm["secret_scan_exit_code"] = 1
        smp.write_text(json.dumps(sm), encoding="utf-8")
        self.assertEqual(self.run_finalize(cm2, ce2, sd2).returncode, 1)

        # Core step failure
        _, cm3, ce3, sd3 = self.make_valid_finalize_tree()
        c = json.loads(cm3.read_text(encoding="utf-8"))
        c["core_steps_ok"] = False
        cm3.write_text(json.dumps(c), encoding="utf-8")
        self.assertEqual(self.run_finalize(cm3, ce3, sd3).returncode, 1)

        # Mismatched manifest digest / commit / tree / pin / run_id / attempt / binary
        _, cm4, ce4, sd4 = self.make_valid_finalize_tree()
        self.assertEqual(self.run_finalize(cm4, ce4, sd4, manifest_digest="0" * 64).returncode, 1)
        self.assertEqual(self.run_finalize(cm4, ce4, sd4, commit="a" * 40).returncode, 1)
        self.assertEqual(self.run_finalize(cm4, ce4, sd4, tree="b" * 40).returncode, 1)
        self.assertEqual(self.run_finalize(cm4, ce4, sd4, pin="c" * 64).returncode, 1)
        self.assertEqual(self.run_finalize(cm4, ce4, sd4, run_id="12345").returncode, 1)
        self.assertEqual(self.run_finalize(cm4, ce4, sd4, run_attempt="2").returncode, 1)

        # Mismatched binary_sha256 in shard results.json
        r3p = sd4 / "shard-3" / "verify-evidence" / "results.json"
        r3d = json.loads(r3p.read_text(encoding="utf-8"))
        r3d["binary_sha256"] = "d" * 64
        r3p.write_text(json.dumps(r3d), encoding="utf-8")
        self.assertEqual(self.run_finalize(cm4, ce4, sd4).returncode, 1)


    def test_finalize_supports_failed_job_rerun_attempt_and_rejects_stale_attempts(self):
        # gate-core + shards 1,2 ran in attempt 1; shard 3 reran in attempt 2; finalize runs in attempt 2
        _, cm, ce, sd = self.make_valid_finalize_tree()
        s3p = sd / "shard-3" / "shard-meta.json"
        s3 = json.loads(s3p.read_text(encoding="utf-8"))
        s3["run_attempt"] = "2"
        s3["core_run_attempt"] = "1"
        s3p.write_text(json.dumps(s3), encoding="utf-8")
        ok = self.run_finalize(cm, ce, sd, run_attempt="2", core_run_attempt="1")
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)

        # Reject shard attempt greater than current finalize run_attempt
        bad_future = self.run_finalize(cm, ce, sd, run_attempt="1", core_run_attempt="1")
        self.assertEqual(bad_future.returncode, 1)

        # Reject mismatched core_run_attempt on shard
        s3["core_run_attempt"] = "2"
        s3p.write_text(json.dumps(s3), encoding="utf-8")
        bad_core = self.run_finalize(cm, ce, sd, run_attempt="2", core_run_attempt="1")
        self.assertEqual(bad_core.returncode, 1)

        # Workflow wires core_attempt and overwrite: true for failed-job reruns
        yml = WORKFLOW_YML.read_text(encoding="utf-8")
        self.assertIn("core_attempt:", yml)
        self.assertIn("needs.gate-core.outputs.core_attempt", yml)
        self.assertIn("overwrite: true", yml)


    def test_plan_and_shard_inputs_reject_renamed_binary(self):
        renamed = self.tmp / "sparkdown-bin"
        shutil.copy(self.bin, renamed)
        plan = run([
            sys.executable, str(SHARDS_PY), "plan",
            "--repo", str(self.repo), "--binary", str(renamed),
            "--weights", str(WEIGHTS_JSON), "--pin-from", str(GATE_SH),
            "--run-id", self.run_id, "--run-attempt", self.run_attempt,
            "--out", str(self.tmp / "renamed-manifest.json"),
        ])
        self.assertEqual(plan.returncode, 1, plan.stdout + plan.stderr)
        self.assertIn("must be named sparkdown", plan.stderr)
        shard = run([
            sys.executable, str(SHARDS_PY), "verify-shard-inputs",
            "--manifest", str(self.manifest_path),
            "--expected-manifest-sha256", self.manifest_digest,
            "--repo", str(self.repo), "--binary", str(renamed), "--shard", "1",
            "--pin-from", str(GATE_SH),
            "--run-id", self.run_id, "--run-attempt", self.run_attempt,
        ])
        self.assertEqual(shard.returncode, 1, shard.stdout + shard.stderr)
        self.assertIn("must be named sparkdown", shard.stderr)

if __name__ == "__main__":
    unittest.main()
