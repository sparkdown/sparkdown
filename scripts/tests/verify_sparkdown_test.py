#!/usr/bin/env python3
"""Unit tests for the verify-sparkdown scripts and scenarios guard."""
import importlib.util
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

REPO = pathlib.Path(__file__).resolve().parents[2]
SKILL = REPO / ".cursor" / "skills" / "verify-sparkdown"
SCRIPTS = SKILL / "scripts"
SCENARIOS = SKILL / "scenarios" / "journeys.json"
GUARD = REPO / ".github" / "workflows" / "scenarios-guard.yml"


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    sys.path.insert(0, str(SCRIPTS))
    try:
        spec.loader.exec_module(mod)
    finally:
        if str(SCRIPTS) in sys.path:
            sys.path.remove(str(SCRIPTS))
    return mod


class VerifySparkdownTests(unittest.TestCase):
    def test_skill_files_and_scenarios_hash(self):
        self.assertTrue(SCENARIOS.is_file(), "scenarios/journeys.json should exist")
        verify_py = SCRIPTS / "verify.py"
        self.assertTrue(verify_py.is_file(), "scripts/verify.py should exist")
        r = subprocess.run(
            [sys.executable, str(verify_py), "--print-scenarios-hash"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(r.returncode, 0, r.stderr)
        digest = r.stdout.strip()
        self.assertEqual(len(digest), 64, f"expected sha256 hex digest, got {digest!r}")
        data = json.loads(SCENARIOS.read_text())
        self.assertGreater(len(data["journeys"]), 0)

    def test_verify_rejects_unknown_only_id(self):
        verify_py = SCRIPTS / "verify.py"
        self.assertTrue(verify_py.is_file(), "scripts/verify.py should exist")
        with tempfile.TemporaryDirectory() as td:
            run_dir = pathlib.Path(td) / "run"
            run_dir.mkdir()
            (run_dir / "state.json").write_text(json.dumps({
                "run": str(run_dir),
                "display": ":99",
                "dbus": "unix:path=/tmp/none",
                "remote_home": str(run_dir),
            }))
            fake_bin = pathlib.Path(td) / "fake-bin"
            fake_bin.write_text("#!/bin/sh\necho 0.0.0\n")
            fake_bin.chmod(0o755)
            env = dict(os.environ, VERIFY_RUN=str(run_dir))
            r = subprocess.run(
                [sys.executable, str(verify_py), "--bin", str(fake_bin), "--evidence", td, "--only", "j999"],
                capture_output=True,
                text=True,
                env=env,
            )
            self.assertEqual(r.returncode, 2, f"expected exit 2 for unknown --only id, got {r.returncode}: {r.stdout} {r.stderr}")
            self.assertIn("unknown --only", r.stderr)

    def test_bootstrap_check_is_read_only(self):
        bootstrap_py = SCRIPTS / "bootstrap.py"
        self.assertTrue(bootstrap_py.is_file(), "scripts/bootstrap.py should exist")
        with tempfile.TemporaryDirectory() as td:
            env = dict(os.environ, VERIFY_TOOLS=td)
            subprocess.run([sys.executable, str(bootstrap_py), "--check"], capture_output=True, text=True, env=env)
            self.assertEqual(list(pathlib.Path(td).iterdir()), [], "--check must not write files into VERIFY_TOOLS")

    def test_vs_tmux_ls_surfaces_unexpected_errors(self):
        vs_py = SCRIPTS / "vs.py"
        self.assertTrue(vs_py.is_file(), "scripts/vs.py should exist")
        vs = load_module("vs_under_test", vs_py)
        ctx = object.__new__(vs.Ctx)
        with mock.patch.object(vs.subprocess, "run", return_value=subprocess.CompletedProcess([], 1, "", "no server running on /tmp/s")):
            self.assertEqual(ctx._tmux_ls("/tmp/s"), {})
        with mock.patch.object(vs.subprocess, "run", return_value=subprocess.CompletedProcess([], 1, "", "error connecting to /tmp/s (Permission denied)")):
            with self.assertRaises(vs.JourneyFail):
                ctx._tmux_ls("/tmp/s")

    def test_scenarios_guard_workflow_rules(self):
        self.assertTrue(GUARD.is_file(), "scenarios-guard.yml should exist")
        text = GUARD.read_text()
        self.assertIn("--no-renames", text)
        self.assertIn("git rev-list -n 1", text)
        self.assertIn("head -n 1", text)


if __name__ == "__main__":
    unittest.main()
