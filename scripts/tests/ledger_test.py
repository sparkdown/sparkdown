#!/usr/bin/env python3
"""Tests for the release ledger scripts (scripts/ledger-check.py, scripts/ledger-append.py).

Run: bash scripts/tests/ledger.sh
"""
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CHECK = os.path.join(ROOT, "scripts", "ledger-check.py")
APPEND = os.path.join(ROOT, "scripts", "ledger-append.py")
LEDGER = "docs/release-ledger.tsv"
H = "date\tactor\tdecision\tevidence\n"
R1 = "2026-12-08T11:50:13-06:00\tunknown\tv0.4.9 published\thttps://github.com/sparkdown/sparkdown/releases/tag/v0.4.9\n"
R2 = "2026-12-09T20:54:04-06:00\tSparky\tPR #273 merged\thttps://github.com/sparkdown/sparkdown/pull/273\n"


class LedgerTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.mkdtemp(prefix="ledger-test-")
        self.addCleanup(shutil.rmtree, self.dir, True)
        self.env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.com", GIT_COMMITTER_NAME="t",
                        GIT_COMMITTER_EMAIL="t@example.com", GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_SYSTEM="/dev/null")
        self.env.pop("GITHUB_ACTIONS", None)
        self.sh("git", "init", "-q", "-b", "main")

    def sh(self, *argv):
        return subprocess.run(argv, cwd=self.dir, env=self.env, capture_output=True, text=True, check=True).stdout.strip()

    def write(self, text):
        os.makedirs(os.path.join(self.dir, "docs"), exist_ok=True)
        with open(os.path.join(self.dir, LEDGER), "w", encoding="utf-8") as f:
            f.write(text)

    def read(self):
        with open(os.path.join(self.dir, LEDGER), encoding="utf-8") as f:
            return f.read()

    def commit(self, msg):
        self.sh("git", "add", "-A")
        self.sh("git", "commit", "-q", "-m", msg)
        return self.sh("git", "rev-parse", "HEAD")

    def check(self, base, head="HEAD"):
        p = subprocess.run([sys.executable, CHECK, "--base", base, "--head", head], cwd=self.dir, env=self.env,
                           capture_output=True, text=True)
        return p.returncode, p.stdout + p.stderr

    def append(self, *args):
        p = subprocess.run([sys.executable, APPEND, *args], cwd=self.dir, env=self.env, capture_output=True, text=True)
        return p.returncode, p.stdout + p.stderr

    def base_with_ledger(self):
        self.write(H + R1)
        return self.commit("ledger")

    def test_no_ledger_anywhere_passes(self):
        base = self.commit_empty()
        code, out = self.check(base)
        self.assertEqual(code, 0, out)

    def commit_empty(self):
        with open(os.path.join(self.dir, "a.txt"), "w") as f:
            f.write("a")
        return self.commit("start")

    def test_new_ledger_passes(self):
        base = self.commit_empty()
        self.write(H + R1)
        self.commit("add ledger")
        code, out = self.check(base)
        self.assertEqual(code, 0, out)

    def test_appending_passes(self):
        base = self.base_with_ledger()
        self.write(H + R1 + R2)
        self.commit("append")
        code, out = self.check(base)
        self.assertEqual(code, 0, out)
        self.assertIn("1 line(s) added", out)

    def test_unchanged_passes(self):
        base = self.base_with_ledger()
        with open(os.path.join(self.dir, "b.txt"), "w") as f:
            f.write("b")
        self.commit("other change")
        code, out = self.check(base)
        self.assertEqual(code, 0, out)

    def test_changed_line_fails(self):
        base = self.base_with_ledger()
        self.write(H + R1.replace("unknown", "Sparky") + R2)
        self.commit("edit history")
        code, out = self.check(base)
        self.assertEqual(code, 1, out)
        self.assertIn("line 2 changed or was removed", out)

    def test_removed_line_fails(self):
        base = self.base_with_ledger()
        self.write(H)
        self.commit("drop row")
        code, out = self.check(base)
        self.assertEqual(code, 1, out)

    def test_deleted_ledger_fails(self):
        base = self.base_with_ledger()
        os.remove(os.path.join(self.dir, LEDGER))
        self.commit("delete ledger")
        code, out = self.check(base)
        self.assertEqual(code, 1, out)
        self.assertIn("was deleted", out)

    def test_bad_column_count_fails(self):
        base = self.base_with_ledger()
        self.write(H + R1 + "2026-12-09T20:54:04-06:00\tSparky\ttoo few columns\n")
        self.commit("bad row")
        code, out = self.check(base)
        self.assertEqual(code, 1, out)
        self.assertIn("line 3 has 3 columns, expected 4", out)

    def test_extra_column_fails(self):
        base = self.base_with_ledger()
        self.write(H + R1 + R2.rstrip("\n") + "\textra\n")
        self.commit("bad row")
        code, out = self.check(base)
        self.assertEqual(code, 1, out)
        self.assertIn("5 columns", out)

    def test_bad_header_fails(self):
        base = self.commit_empty()
        self.write("when\twho\twhat\tproof\n")
        self.commit("bad header")
        code, out = self.check(base)
        self.assertEqual(code, 1, out)
        self.assertIn("header", out)

    def test_date_without_zone_fails(self):
        base = self.base_with_ledger()
        self.write(H + R1 + R2.replace("-06:00", ""))
        self.commit("no zone")
        code, out = self.check(base)
        self.assertEqual(code, 1, out)
        self.assertIn("time zone", out)

    def test_empty_cell_fails(self):
        base = self.base_with_ledger()
        self.write(H + R1 + "2026-12-09T20:54:04-06:00\t\tno actor\tx\n")
        self.commit("empty actor")
        code, out = self.check(base)
        self.assertEqual(code, 1, out)
        self.assertIn("actor is empty", out)

    def test_worktree_is_checked(self):
        base = self.base_with_ledger()
        self.write(H + R1.replace("v0.4.9 published", "v0.4.9 withdrawn"))
        code, out = self.check(base, "WORKTREE")
        self.assertEqual(code, 1, out)

    def test_main_moving_on_does_not_fail_a_branch(self):
        base = self.base_with_ledger()
        self.sh("git", "checkout", "-q", "-b", "topic")
        with open(os.path.join(self.dir, "c.txt"), "w") as f:
            f.write("c")
        self.commit("topic work")
        self.sh("git", "checkout", "-q", "main")
        self.write(H + R1 + R2)
        moved = self.commit("main appends")
        self.sh("git", "checkout", "-q", "topic")
        code, out = self.check(moved)
        self.assertEqual(code, 0, out)

    def check_branch(self, branch="release-gate-ledger"):
        p = subprocess.run([sys.executable, CHECK, "--branch", branch], cwd=self.dir, env=self.env,
                           capture_output=True, text=True)
        return p.returncode, p.stdout + p.stderr

    def test_branch_mode_compares_with_the_fetched_branch(self):
        pushed = self.base_with_ledger()
        self.sh("git", "update-ref", "refs/remotes/origin/release-gate-ledger", pushed)
        self.write(H + R1 + R2)
        code, out = self.check_branch()
        self.assertEqual(code, 0, out)
        self.assertIn("1 line(s) added", out)
        self.write(H + R2)
        code, out = self.check_branch()
        self.assertEqual(code, 1, out)
        self.assertIn("line 2 changed or was removed", out)

    def test_branch_mode_on_a_new_branch_checks_the_format(self):
        self.write(H + R1)
        code, out = self.check_branch()
        self.assertEqual(code, 0, out)
        self.assertIn("not on origin yet", out)
        self.write(H + "2026-12-09\tx\ty\tz\n")
        code, out = self.check_branch()
        self.assertEqual(code, 1, out)

    def test_base_or_branch_is_required(self):
        p = subprocess.run([sys.executable, CHECK], cwd=self.dir, env=self.env, capture_output=True, text=True)
        self.assertEqual(p.returncode, 2, p.stderr)

    def test_append_adds_a_row_with_ct_date(self):
        self.base_with_ledger()
        code, out = self.append("--actor", "Sparky", "--decision", "ship it", "--evidence", "PR #1")
        self.assertEqual(code, 0, out)
        text = self.read()
        self.assertTrue(text.startswith(H + R1))
        last = text.splitlines()[-1].split("\t")
        self.assertEqual(last[1:], ["Sparky", "ship it", "PR #1"])
        self.assertRegex(last[0], r"[+-]\d\d:\d\d$")
        code, out = self.check("HEAD", "WORKTREE")
        self.assertEqual(code, 0, out)

    def test_append_flattens_tabs_and_newlines(self):
        self.base_with_ledger()
        code, out = self.append("--actor", "a", "--decision", "one\ttwo\nthree", "--evidence", "e", "--date", "2026-12-09T10:00:00-06:00")
        self.assertEqual(code, 0, out)
        self.assertEqual(self.read().splitlines()[-1], "2026-12-09T10:00:00-06:00\ta\tone two three\te")

    def test_append_rejects_a_bad_date_and_writes_nothing(self):
        self.base_with_ledger()
        code, out = self.append("--actor", "a", "--decision", "d", "--evidence", "e", "--date", "yesterday")
        self.assertEqual(code, 1, out)
        self.assertEqual(self.read(), H + R1)

    def test_append_dry_run_writes_nothing(self):
        self.base_with_ledger()
        code, out = self.append("--actor", "a", "--decision", "d", "--evidence", "e", "--dry-run")
        self.assertEqual(code, 0, out)
        self.assertEqual(self.read(), H + R1)

    def test_repo_ledger_is_well_formed(self):
        with open(os.path.join(ROOT, LEDGER), "rb") as f:
            data = f.read()
        sys.path.insert(0, os.path.join(ROOT, "scripts"))
        import ledger_common
        self.assertEqual(ledger_common.check_format(data), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
