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



class ReviewFixTests(unittest.TestCase):
    def test_palette_keyboard_picks_first_item_at_position_zero(self):
        vs = load_module("vs_palette_zero", SCRIPTS / "vs.py")
        app = object.__new__(vs.App)
        keys = []
        app.key = lambda *a: None
        app.say = lambda *a: None
        app.xkey = lambda *a: keys.append(a)
        app.s = mock.Mock()
        app.s.find.return_value = "input"
        def js(script, *a):
            if "findIndex" in script:
                return [0] if "[i]" in script else 0
            return ["Help: Check for updates"]
        app.s.js.side_effect = js
        with mock.patch.object(vs.time, "sleep", lambda s: None):
            app.palette("Check for Updates", keyboard=True)
        self.assertIn(("Return",), keys)
        self.assertFalse(any("Down" in k for k in keys), keys)

    def test_prompt_journeys_are_partial_without_accessibility(self):
        journeys = load_module("journeys_a11y", SCRIPTS / "journeys.py")
        src = (SCRIPTS / "journeys.py").read_text()
        for name in ("j01", "j19", "j22"):
            start = src.index(f"def {name}(")
            end = src.index("\ndef ", start + 1)
            body = src[start:end]
            self.assertNotIn('not ctx.st.get("a11y") or "sleep" in t', body, name)
            self.assertIn('status = "PASS" if ctx.st.get("a11y") else "PARTIAL"', body, name)
        self.assertTrue(hasattr(journeys, "j01"))

    def test_system_sshd_does_not_get_unpacked_fish_libraries(self):
        with tempfile.TemporaryDirectory() as td:
            tools = pathlib.Path(td)
            root = tools / "root"
            (root / "usr/bin").mkdir(parents=True)
            fish = root / "usr/bin/fish"
            fish.write_text("#!/bin/sh\n")
            fish.chmod(0o755)
            sys_sshd = tools / "system-sshd"
            sys_sshd.write_text("#!/bin/sh\n")
            sys_sshd.chmod(0o755)
            (tools / "bin").mkdir()
            wrapper = tools / "bin/fish"
            wrapper.write_text("#!/bin/sh\n")
            wrapper.chmod(0o755)
            env = dict(os.environ, VERIFY_TOOLS=str(tools), VERIFY_SSHD=str(sys_sshd), VERIFY_FISH=str(fish))
            env.pop("VERIFY_SSHD_LIBS", None)
            with mock.patch.dict(os.environ, env, clear=True):
                bootstrap = load_module("bootstrap_libs", SCRIPTS / "bootstrap.py")
                settings = bootstrap.settings(create=False)
            self.assertEqual(settings.get("VERIFY_SSHD"), str(sys_sshd))
            self.assertNotIn("VERIFY_SSHD_LIBS", settings)

    def test_unpacked_sshd_still_records_its_libraries(self):
        with tempfile.TemporaryDirectory() as td:
            tools = pathlib.Path(td)
            root = tools / "root"
            (root / "usr/sbin").mkdir(parents=True)
            sshd = root / "usr/sbin/sshd"
            sshd.write_text("#!/bin/sh\n")
            sshd.chmod(0o755)
            env = dict(os.environ, VERIFY_TOOLS=str(tools), VERIFY_SSHD=str(sshd))
            with mock.patch.dict(os.environ, env, clear=True):
                bootstrap = load_module("bootstrap_unpacked_sshd", SCRIPTS / "bootstrap.py")
                settings = bootstrap.settings(create=False)
            self.assertEqual(settings.get("VERIFY_SSHD_LIBS"), str(root / "usr/lib/x86_64-linux-gnu"))

    def test_check_requires_bwrap_for_unpacked_fish(self):
        with tempfile.TemporaryDirectory() as td:
            tools = pathlib.Path(td)
            root = tools / "root"
            (root / "usr/bin").mkdir(parents=True)
            real = root / "usr/bin/fish"
            real.write_text("#!/bin/sh\n")
            real.chmod(0o755)
            (tools / "bin").mkdir()
            wrapper = tools / "bin/fish"
            wrapper.write_text("#!/bin/sh\n")
            wrapper.chmod(0o755)
            env = dict(os.environ, VERIFY_TOOLS=str(tools))
            with mock.patch.dict(os.environ, env, clear=False):
                bootstrap = load_module("bootstrap_bwrap", SCRIPTS / "bootstrap.py")
            real_which = shutil_which = __import__("shutil").which

            def which_no_bwrap(name, *a, **k):
                if name == "bwrap":
                    return None
                return real_which(name, *a, **k)

            ok_ldd = subprocess.CompletedProcess([], 0, "", "")
            with mock.patch.object(bootstrap.shutil, "which", side_effect=which_no_bwrap), \
                 mock.patch.object(bootstrap, "sh", return_value=ok_ldd):
                rows = bootstrap.check({"VERIFY_FISH": str(wrapper)})
            fish_rows = [r for r in rows if r[0].startswith("fish")]
            self.assertTrue(fish_rows, rows)
            self.assertFalse(fish_rows[0][1], fish_rows)

    def test_j18_does_not_treat_an_early_child_exit_as_the_grace_drop(self):
        src = (SCRIPTS / "journeys.py").read_text()
        start = src.index("def j18(")
        end = src.index("\ndef ", start + 1)
        body = src[start:end]
        self.assertNotIn("preauth_dropped_in_log() or not ctx.sshd_children()", body)
        self.assertIn("LOGIN_GRACE_SECS", body)

    def test_j17_rustup_fallback_only_when_no_active_toolchain(self):
        src = (SCRIPTS / "journeys.py").read_text()
        start = src.index("def j17(")
        end = src.index("\ndef ", start + 1)
        body = src[start:end]
        self.assertIn("no active toolchain", body)
        self.assertNotIn("if active.returncode != 0:\n            env[\"RUSTUP_TOOLCHAIN\"] = \"stable\"", body)

    def test_verify_exits_nonzero_when_no_journey_ran(self):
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
            empty = pathlib.Path(td) / "scenarios"
            empty.mkdir()
            (empty / "journeys.json").write_text(json.dumps({"journeys": []}))
            ev = pathlib.Path(td) / "ev"
            runner = pathlib.Path(td) / "run_verify.py"
            runner.write_text(
                "import importlib.util, pathlib, sys\n"
                "spec = importlib.util.spec_from_file_location('verify_zero', sys.argv[1])\n"
                "mod = importlib.util.module_from_spec(spec)\n"
                "spec.loader.exec_module(mod)\n"
                "mod.SCEN = pathlib.Path(sys.argv[2])\n"
                "mod.SCEN_DIR = mod.SCEN.parent\n"
                "sys.argv = ['verify.py', '--bin', sys.argv[3], '--evidence', sys.argv[4]]\n"
                "raise SystemExit(mod.main())\n"
            )
            env = dict(os.environ, VERIFY_RUN=str(run_dir))
            r = subprocess.run(
                [sys.executable, str(runner), str(SCRIPTS / "verify.py"), str(empty / "journeys.json"), str(fake_bin), str(ev)],
                capture_output=True, text=True, env=env,
            )
            self.assertEqual(r.returncode, 1, r.stdout + r.stderr)


    def _unpacked_fish_rows(self, bwrap_path, help_text, share_present):
        with tempfile.TemporaryDirectory() as td:
            tools = pathlib.Path(td)
            root = tools / "root"
            (root / "usr/bin").mkdir(parents=True)
            real = root / "usr/bin/fish"
            real.write_text("#!/bin/sh\n")
            real.chmod(0o755)
            (tools / "bin").mkdir()
            wrapper = tools / "bin/fish"
            wrapper.write_text("#!/bin/sh\n")
            wrapper.chmod(0o755)
            env = dict(os.environ, VERIFY_TOOLS=str(tools))
            with mock.patch.dict(os.environ, env, clear=False):
                bootstrap = load_module("bootstrap_overlay", SCRIPTS / "bootstrap.py")
            real_which = __import__("shutil").which

            def which(name, *a, **k):
                if name == "bwrap":
                    return bwrap_path
                return real_which(name, *a, **k)

            def fake_sh(cmd, **kw):
                if cmd and cmd[0] == bwrap_path and "--help" in cmd:
                    return subprocess.CompletedProcess(cmd, 0, help_text, "")
                return subprocess.CompletedProcess(cmd, 0, "", "")

            real_is_dir = pathlib.Path.is_dir

            def is_dir(self):
                if str(self) == "/usr/share/fish":
                    return share_present
                return real_is_dir(self)

            with mock.patch.object(bootstrap.shutil, "which", side_effect=which), \
                 mock.patch.object(bootstrap, "sh", side_effect=fake_sh), \
                 mock.patch.object(pathlib.Path, "is_dir", is_dir):
                rows = bootstrap.check({"VERIFY_FISH": str(wrapper)})
            return [r for r in rows if r[0].startswith("fish")]

    def test_check_rejects_bwrap_without_overlay_when_system_fish_share_is_absent(self):
        rows = self._unpacked_fish_rows("/usr/bin/bwrap", "usage: bwrap [--bind SRC DEST]\n", share_present=False)
        self.assertTrue(rows, rows)
        self.assertFalse(rows[0][1], rows)

    def test_check_accepts_bwrap_with_overlay_when_system_fish_share_is_absent(self):
        help_text = "--overlay-src SRC\n--tmp-overlay DEST\n"
        rows = self._unpacked_fish_rows("/usr/bin/bwrap", help_text, share_present=False)
        self.assertTrue(rows, rows)
        self.assertTrue(rows[0][1], rows)

    def test_check_accepts_older_bwrap_when_system_fish_share_exists(self):
        rows = self._unpacked_fish_rows("/usr/bin/bwrap", "usage: bwrap [--bind SRC DEST]\n", share_present=True)
        self.assertTrue(rows, rows)
        self.assertTrue(rows[0][1], rows)

if __name__ == "__main__":
    unittest.main()
