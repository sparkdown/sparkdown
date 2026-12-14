#!/usr/bin/env python3
"""Tests for the standing-rule checks (docs/rules.md):
  scripts/check-wording.py + hooks, scripts/check-commit-prefix.py, scripts/check-no-aur.py,
  scripts/scan-secrets.py, scripts/check-pending-release.sh and its use in
  scripts/release.sh. Each enforcer has pass and fail cases; fail cases check
  that the output is neutral (never the matched word).
Run: bash scripts/tests/rules.sh
"""
import base64

REPO_VAR = "SPARKDOWN" + "_REPO"
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
S = os.path.join(ROOT, "scripts")


def w(b64):
    """A listed term, kept as base64 so this file does not spell it out."""
    return base64.b64decode(b64).decode()


T_WORD = w("c2VjdXJpdHk=")
T_HYPHEN_A = w("dW5zYWZlLWlubGluZQ==")
T_HYPHEN_B = w("cHJvdGVjdGVkLWJyYW5jaA==")
T_SHORT = w("c2FmZQ==")
T_VERB = w("ZXhwbG9pdA==")
P_ONE = w("c2Vj")
P_TWO = w("Y3Zl")
P_THREE = w("Z2hzYQ==")
T_PAIR = w("d29ybGQtcmVhZGFibGU=")
T_ALLOWED_PAIR = w("Y2FzZS1zZW5zaXRpdmU=")
T_ACRONYM = w("eHNz")
T_PAST = w("Zm9yZ2Vk")

NEUTRAL_MSG = "commit message uses a term from the wording list"
NEUTRAL_LINE = "line uses a term from the wording list"


def run(cmd, cwd=None, env=None, stdin=None):
    e = dict(os.environ)
    e.pop("GITHUB_ACTIONS", None)
    if env:
        e.update(env)
    return subprocess.run(cmd, cwd=cwd, env=e, input=stdin, capture_output=True, text=True)


def git(cwd, *args, env=None):
    p = run(["git", *args], cwd=cwd, env=env)
    assert p.returncode == 0, (args, p.stderr)
    return p.stdout.strip()


def new_repo(prefix="rules-test-"):
    d = tempfile.mkdtemp(prefix=prefix)
    git(d, "init", "-q", "-b", "main")
    git(d, "config", "user.name", "Test")
    git(d, "config", "user.email", "test@example.com")
    git(d, "config", "commit.gpgsign", "false")
    return d


def commit(d, msg, files=None, author=None):
    for name, text in (files or {}).items():
        with open(os.path.join(d, name), "w") as f:
            f.write(text)
        git(d, "add", name)
    env = {}
    if author:
        env = {"GIT_AUTHOR_NAME": author[0], "GIT_AUTHOR_EMAIL": author[1]}
    if not files:
        git(d, "commit", "-q", "--allow-empty", "-m", msg, env=env)
    else:
        git(d, "commit", "-q", "-m", msg, env=env)
    return git(d, "rev-parse", "HEAD")


class WordingMessage(unittest.TestCase):
    def check_message(self, text):
        with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as f:
            f.write(text)
        try:
            return run([sys.executable, os.path.join(S, "check-wording.py"), "--message-file", f.name])
        finally:
            os.unlink(f.name)

    def test_plain_messages_pass(self):
        for msg in [
            "Add a rerun for jobs cancelled for capacity (#272)",
            "Reopened windows focus the terminal that had focus",
            "The merge ran safely on a clean tree",       # an adverb is a different word
            "Add a safeguard for unsaved notes",           # a longer word is a different word
            "Paths are " + T_ALLOWED_PAIR + " on Linux",   # allowed pair
            "Match is insensitive to case",
            "Use a defensive copy of the list",
            "Wait 5 sec for the prompt",                   # a bare prefix without a number is fine
            "Fix quit prompt (#273)",
            "# a comment line is ignored by git\nSubject line",
        ]:
            p = self.check_message(msg)
            self.assertEqual(p.returncode, 0, msg)

    def test_listed_terms_fail_with_neutral_error(self):
        cases = {
            "word": "Update the " + T_WORD + " notes",
            "compound with hyphen": "Allow " + T_HYPHEN_A + " in the page policy",
            "compound with hyphen (2)": "Document the " + T_HYPHEN_B + " settings",
            "short word": "Run in " + T_SHORT + " mode",
            "inflected form": "Stop an " + T_VERB + "ed run",
            "camelCase": "Rename " + T_WORD.capitalize() + "Panel",
            "pair": "Files stay " + T_PAIR + " on purpose",
            "prefix and digits": "Follow up on " + P_ONE.upper() + "-043",
            "prefix and digits, no dash": P_ONE + "043 follow-up",
            "prefix and year": P_TWO.upper() + "-2024-1234 follow-up",
            "advisory id": P_THREE.upper() + "-abcd-efgh-ijkl",
            "short term": "A " + T_ACRONYM.upper() + " report",
            "in the body": "Subject line\n\nBody mentions a " + T_PAST + " header.",
        }
        for label, msg in cases.items():
            p = self.check_message(msg)
            self.assertEqual(p.returncode, 1, label)
            self.assertIn(NEUTRAL_MSG, p.stderr, label)
            out = (p.stdout + p.stderr).lower()
            for term in (T_WORD, T_SHORT, T_VERB, T_ACRONYM, P_TWO, P_THREE, T_PAST, P_ONE + "-0"):
                self.assertNotIn(term, out, "the output must not echo the term (" + label + ")")

    def test_hash_helper_matches_sha256(self):
        import hashlib
        p = run([sys.executable, os.path.join(S, "check-wording.py"), "--hash", "--exact"], stdin="Example")
        self.assertEqual(p.stdout.split(), [hashlib.sha256(b"example").hexdigest()])


class WordingRange(unittest.TestCase):
    def setUp(self):
        self.d = new_repo()
        self.addCleanup(shutil.rmtree, self.d, ignore_errors=True)
        # An old CHANGELOG line with a listed term: not part of the change, not checked.
        self.base = commit(self.d, "Start", {"CHANGELOG.md": "# Changelog\n\n- old line about " + T_WORD + "\n"})

    def check(self, *extra):
        head = git(self.d, "rev-parse", "HEAD")
        return run([sys.executable, os.path.join(S, "check-wording.py"), "--base", self.base, "--head", head, *extra], cwd=self.d)

    def test_clean_range_passes(self):
        commit(self.d, "Add a feature (#1)", {"a.txt": "a\n"})
        commit(self.d, "Add another", {"CHANGELOG.md": "# Changelog\n\n- old line about " + T_WORD + "\n- New entry\n"})
        p = self.check()
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)

    def test_bad_commit_is_named_by_sha_only(self):
        commit(self.d, "Fine commit", {"a.txt": "a\n"})
        bad = commit(self.d, "Handle the " + T_VERB + " report", {"b.txt": "b\n"})
        p = self.check()
        self.assertEqual(p.returncode, 1)
        self.assertIn("commit " + bad[:7] + ": " + NEUTRAL_MSG, p.stdout)
        self.assertNotIn(T_VERB, p.stdout + p.stderr)

    def test_changelog_added_line_is_checked_with_its_line_number(self):
        commit(self.d, "Add an entry", {"CHANGELOG.md": "# Changelog\n\n- old line about " + T_WORD + "\n- Fixed a " + T_PAST + " header\n"})
        p = self.check()
        self.assertEqual(p.returncode, 1)
        self.assertIn("CHANGELOG.md:4: " + NEUTRAL_LINE, p.stdout)
        self.assertNotIn(T_PAST, p.stdout + p.stderr)
        self.assertNotIn("CHANGELOG.md:3", p.stdout, "the old line is not part of this change")

    def test_bot_commits_are_skipped_only_with_the_option(self):
        commit(self.d, "Bump a package: release notes mention " + T_WORD + " fixes", {"c.txt": "c\n"},
               author=("dependabot[bot]", "49699333+dependabot[bot]@users.noreply.github.com"))
        self.assertEqual(self.check().returncode, 1)
        self.assertEqual(self.check("--skip-bots").returncode, 0)

    def test_merge_commits_are_not_checked(self):
        git(self.d, "checkout", "-q", "-b", "side")
        commit(self.d, "Side work", {"s.txt": "s\n"})
        git(self.d, "checkout", "-q", "main")
        commit(self.d, "Main work", {"m.txt": "m\n"})
        git(self.d, "merge", "-q", "--no-ff", "-m", "Merge " + T_WORD + " branch", "side")
        p = self.check()
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)


class WordingFileAllowlist(unittest.TestCase):
    """--file accepts one exact line in scripts/release.sh and nothing else."""

    def setUp(self):
        self.d = tempfile.mkdtemp(prefix="wording-allow-")
        self.addCleanup(shutil.rmtree, self.d, ignore_errors=True)
        with open(os.path.join(ROOT, "scripts", "release.sh"), encoding="utf-8") as f:
            self.lines = f.read().splitlines()
        self.line = self.lines[276]

    def check(self, path):
        return run([sys.executable, os.path.join(S, "check-wording.py"), "--file", path])

    def write(self, rel, text):
        path = os.path.join(self.d, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)
        return path

    def test_release_sh_passes(self):
        p = self.check(os.path.join(ROOT, "scripts", "release.sh"))
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        self.assertEqual(self.lines[276], self.line)
        self.assertTrue(self.line.startswith("elif SIGN_PASSWORD=$("), self.line[:20])

    def test_the_same_line_in_another_file_is_flagged(self):
        for rel in ("release.sh", "scripts/release-tag.sh", "other/scripts/release.sh", "copy.sh"):
            with self.subTest(rel):
                p = self.check(self.write(rel, "echo before\n" + self.line + "\n"))
                self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
                self.assertIn(":2: " + NEUTRAL_LINE, p.stdout)

    def test_a_copy_of_release_sh_outside_the_repo_is_flagged(self):
        p = self.check(self.write("scripts/release.sh", "\n".join(self.lines) + "\n"))
        self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
        self.assertIn(":277: " + NEUTRAL_LINE, p.stdout)

    def test_a_changed_version_of_the_line_is_flagged(self):
        # A copy of the checker's own layout (scripts/check-wording.py and scripts/release.sh) in a temp
        # directory, so the real scripts/release.sh is never written.
        shutil.copy(os.path.join(S, "check-wording.py"), self.write("scripts/check-wording.py", ""))
        shutil.copy(os.path.join(S, "wording-hashes.txt"), os.path.join(self.d, "scripts", "wording-hashes.txt"))
        copied = os.path.join(self.d, "scripts", "release.sh")
        script = os.path.join(self.d, "scripts", "check-wording.py")
        def check_copy():
            return run([sys.executable, script, "--file", copied])
        shutil.copy(os.path.join(ROOT, "scripts", "release.sh"), copied)
        self.assertEqual(check_copy().returncode, 0, "the unchanged copy passes, like the real file")
        changed = {
            "trailing space": self.line + " ",
            "leading space": " " + self.line,
            "extra argument": self.line.replace(" -w 2>", " -g -w 2>"),
            "other service": self.line.replace("sparkdown-updater-key", "sparkdown-other-key"),
            "moved, with the original kept": None,
        }
        for label, text in changed.items():
            with self.subTest(label):
                lines = list(self.lines)
                if text is None:
                    lines.insert(10, self.line)   # the same text at another line of the same file
                else:
                    lines[276] = text
                with open(copied, "w", encoding="utf-8", newline="\n") as f:
                    f.write("\n".join(lines) + "\n")
                p = check_copy()
                self.assertEqual(p.returncode, 1, label + ": " + p.stdout + p.stderr)
                self.assertIn(NEUTRAL_LINE, p.stdout)

    def test_the_allowlist_has_one_exact_entry(self):
        import importlib.util
        spec = importlib.util.spec_from_file_location("check_wording", os.path.join(S, "check-wording.py"))
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        self.assertEqual(mod.ALLOWED_FILE_LINES, (("scripts/release.sh", 277, self.line),))


class CommitPrefix(unittest.TestCase):
    def setUp(self):
        self.d = new_repo()
        self.addCleanup(shutil.rmtree, self.d, ignore_errors=True)
        # Older history without a prefix: never checked.
        self.base = commit(self.d, "Start without a prefix", {"a.txt": "a\n"})

    def check(self, *extra):
        head = git(self.d, "rev-parse", "HEAD")
        return run([sys.executable, os.path.join(S, "check-commit-prefix.py"), "--base", self.base, "--head", head, *extra], cwd=self.d)

    def subject(self, text):
        return run([sys.executable, os.path.join(S, "check-commit-prefix.py"), "--subject", text]).returncode

    def test_conventional_subjects_pass(self):
        for s in ("fix: a", "feat: b", "chore: c", "docs: d", "test: e", "refactor: f", "ci: g", "build: h",
                  "perf: i", "fix(editor): j", "feat!: k", "ci(rules)!: l"):
            self.assertEqual(self.subject(s), 0, s)

    def test_other_subjects_fail(self):
        for s in ("Fix: a", "fix:b", "fix(): c", "fixes: d", "Add a thing", "perf : e", "fix!(x): f", "style: g", "fix: "):
            self.assertEqual(self.subject(s), 1, s)

    def test_only_the_range_is_checked(self):
        commit(self.d, "feat: new thing", {"b.txt": "b\n"})
        p = self.check()
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)

    def test_bad_commit_is_named_by_sha(self):
        commit(self.d, "fix: fine", {"b.txt": "b\n"})
        bad = commit(self.d, "Missing prefix", {"c.txt": "c\n"})
        p = self.check()
        self.assertEqual(p.returncode, 1)
        self.assertIn("commit " + bad[:7] + ":", p.stdout)

    def test_bot_commits_are_skipped_only_with_the_option(self):
        commit(self.d, "Bump a package from 1 to 2", {"c.txt": "c\n"},
               author=("dependabot[bot]", "49699333+dependabot[bot]@users.noreply.github.com"))
        self.assertEqual(self.check().returncode, 1)
        self.assertEqual(self.check("--skip-bots").returncode, 0)

    def test_merge_commits_are_not_checked(self):
        git(self.d, "checkout", "-q", "-b", "side")
        commit(self.d, "fix: side work", {"s.txt": "s\n"})
        git(self.d, "checkout", "-q", "main")
        commit(self.d, "feat: main work", {"m.txt": "m\n"})
        git(self.d, "merge", "-q", "--no-ff", "-m", "Merge branch side", "side")
        p = self.check()
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)


class WordingHooks(unittest.TestCase):
    def setUp(self):
        self.d = new_repo()
        self.addCleanup(shutil.rmtree, self.d, ignore_errors=True)
        os.makedirs(os.path.join(self.d, "scripts"))
        for name in ("check-wording.py", "wording-hashes.txt", "install-hooks.sh"):
            shutil.copy(os.path.join(S, name), os.path.join(self.d, "scripts", name))
        shutil.copytree(os.path.join(S, "hooks"), os.path.join(self.d, "scripts", "hooks"))
        p = run(["bash", "scripts/install-hooks.sh"], cwd=self.d)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(git(self.d, "config", "core.hooksPath"), "scripts/hooks")

    def try_commit(self, msg, files=None):
        for name, text in (files or {}).items():
            with open(os.path.join(self.d, name), "w") as f:
                f.write(text)
            git(self.d, "add", name)
        return run(["git", "commit", "-q", "--allow-empty", "-m", msg], cwd=self.d)

    def test_commit_msg_hook_pass_and_fail(self):
        ok = self.try_commit("Add a plain change (#5)")
        self.assertEqual(ok.returncode, 0, ok.stderr)
        bad = self.try_commit("Tidy the " + T_WORD + " page")
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn(NEUTRAL_MSG, bad.stderr)
        self.assertNotIn(T_WORD, bad.stdout + bad.stderr)
        self.assertEqual(git(self.d, "rev-list", "--count", "HEAD"), "1", "the rejected commit was not made")

    def test_pre_commit_hook_checks_added_changelog_lines(self):
        ok = self.try_commit("Add changelog", {"CHANGELOG.md": "# Changelog\n\n- A plain entry\n"})
        self.assertEqual(ok.returncode, 0, ok.stderr)
        bad = self.try_commit("Add another entry", {"CHANGELOG.md": "# Changelog\n\n- A plain entry\n- Closed a " + T_ACRONYM + " gap\n"})
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("CHANGELOG.md:4: " + NEUTRAL_LINE, bad.stdout + bad.stderr)
        self.assertNotIn(T_ACRONYM, (bad.stdout + bad.stderr).lower())

    def test_repo_files_do_not_use_listed_terms(self):
        mine = ["scripts/check-wording.py", "scripts/wording-hashes.txt", "scripts/scan-secrets.py",
                "scripts/check-no-aur.py", "scripts/check-pending-release.sh", "scripts/install-hooks.sh",
                "scripts/hooks/commit-msg", "scripts/hooks/pre-commit", "scripts/tests/rules.sh",
                "scripts/tests/rules_test.py", "docs/rules.md",
                ".github/workflows/rules.yml", ".github/workflows/scan-logs.yml"]
        present = [os.path.join(ROOT, m) for m in mine if os.path.exists(os.path.join(ROOT, m))]
        self.assertGreaterEqual(len(present), 8)
        p = run([sys.executable, os.path.join(S, "check-wording.py"), "--file", *present])
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)


class NoAur(unittest.TestCase):
    def tree(self, files):
        d = tempfile.mkdtemp(prefix="aur-test-")
        self.addCleanup(shutil.rmtree, d, ignore_errors=True)
        for rel, text in files.items():
            path = os.path.join(d, rel)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w") as f:
                f.write(text)
        return d

    def run_check(self, d):
        return run([sys.executable, os.path.join(S, "check-no-aur.py"), d])

    def test_this_repo_passes(self):
        p = self.run_check(ROOT)
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)

    def test_local_pkgbuild_use_passes(self):
        d = self.tree({
            "scripts/release.sh": "# then refresh the AUR PKGBUILD from the published .deb\nbash scripts/update-pkgbuild.sh 1.2.3\n",
            ".github/workflows/linux-package.yml": "      - name: makepkg from the local deb\n        run: makepkg -f --nodeps --noconfirm\n",
        })
        self.assertEqual(self.run_check(d).returncode, 0)

    def test_publish_steps_fail(self):
        bad = {
            "host": "git remote add aur ssh://aur@aur.archlinux.org/sparkdown-bin.git",
            "address": "ssh-keyscan aur.archlinux.org >> ~/.ssh/known_hosts",
            "action": "      - uses: KSXGitHub/github-actions-deploy-aur@v2",
            "step name": "      - name: Publish to AUR",
            "job name": "  aur-publish:",
            "reverse order": "      - name: AUR package upload",
            "srcinfo": "        run: makepkg --printsrcinfo > .SRCINFO",
            "secret": "          key: secrets.AUR_SSH_PRIVATE_KEY",
        }
        for label, line in bad.items():
            d = self.tree({".github/workflows/x.yml": "jobs:\n" + line + "\n"})
            p = self.run_check(d)
            self.assertEqual(p.returncode, 1, label)
            self.assertIn(".github/workflows/x.yml:2: AUR publishing is off", p.stdout, label)
        d = self.tree({"scripts/push.sh": "#!/bin/bash\ngit push aur@aur.archlinux.org:sparkdown-bin.git master\n"})
        p = self.run_check(d)
        self.assertEqual(p.returncode, 1)
        self.assertIn("scripts/push.sh:2:", p.stdout)


class SecretScan(unittest.TestCase):
    def scan(self, text, *args):
        d = tempfile.mkdtemp(prefix="scan-test-")
        self.addCleanup(shutil.rmtree, d, ignore_errors=True)
        path = os.path.join(d, "gate.log")
        with open(path, "w") as f:
            f.write(text)
        return run([sys.executable, os.path.join(S, "scan-secrets.py"), d]), path

    def test_clean_output_passes(self):
        text = "\n".join([
            "==> cargo test",
            "TAURI_SIGNING_PRIVATE_KEY: ***",
            "TAURI_SIGNING_PRIVATE_KEY_PASSWORD: ***",
            "  TAURI_SIGNING_PRIVATE_KEY: " + "$" + "{{ secrets.TAURI_SIGNING_PRIVATE_KEY }}",
            "TAURI_SIGNING_PRIVATE_KEY=",
            "TAURI_SIGNING_PRIVATE_KEY=(set)",
            "Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY -ErrorAction SilentlyContinue",
            "-----BEGIN PGP SIGNATURE----- is not a private key",
            "RWQ" + "A" * 60 + " (a public key is fine)",
        ]) + "\n"
        p, _ = self.scan(text)
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)

    def test_hits_report_file_and_line_never_the_value(self):
        secret_tail = "Zx9Qw3Lm7Vb2Nk5Rt8Yh4Jd6Gf1Ps0Ca"
        cases = {
            "private key header": "-----BEGIN " + "OPENSSH PRIVATE KEY-----",
            "rsign header (base64)": "dW50cnVzdGVkIGNvbW1lbnQ6IHJzaWduIGVuY3J5cHRlZCBzZWNyZXQga2V5" + secret_tail,
            "minisign body": "RWRTY0Iy" + secret_tail * 3,
            "env value": "TAURI_SIGNING_PRIVATE_KEY=" + secret_tail,
            "env value, quoted": 'TAURI_SIGNING_PRIVATE_KEY: "' + secret_tail + '"',
            "password": "TAURI_SIGNING_PRIVATE_KEY_PASSWORD=hunter2",
        }
        for label, line in cases.items():
            p, path = self.scan("line one\nline two\n" + line + "\nline four\n")
            self.assertEqual(p.returncode, 1, label)
            self.assertIn(path + ":3: possible signing secret", p.stdout, label)
            for piece in (secret_tail, "hunter2"):
                self.assertNotIn(piece, p.stdout + p.stderr, label)

    def test_stdin_mode(self):
        p = run([sys.executable, os.path.join(S, "scan-secrets.py"), "--stdin"], stdin="ok\n-----BEGIN " + "PRIVATE KEY-----\n")
        self.assertEqual(p.returncode, 1)
        self.assertIn("<stdin>:2: possible signing secret", p.stdout)


GH_STUB = """#!/bin/bash
# stand-in for gh: prints the numbers in FAKE_ISSUES / FAKE_PRS (space separated), logs its arguments to FAKE_LOG
[ -n "$FAKE_LOG" ] && echo "$*" >> "$FAKE_LOG"
case "$1" in
  issue) [ "$FAKE_FAIL" = issue ] && exit 1; for n in $FAKE_ISSUES; do echo "$n"; done ;;
  pr)    [ "$FAKE_FAIL" = pr ] && exit 1; for n in $FAKE_PRS; do echo "$n"; done ;;
esac
exit 0
"""


class PendingRelease(unittest.TestCase):
    def setUp(self):
        self.bin = tempfile.mkdtemp(prefix="gh-stub-")
        self.addCleanup(shutil.rmtree, self.bin, ignore_errors=True)
        path = os.path.join(self.bin, "gh")
        with open(path, "w") as f:
            f.write(GH_STUB)
        os.chmod(path, os.stat(path).st_mode | stat.S_IXUSR)
        self.env = {"PATH": self.bin + os.pathsep + os.environ["PATH"], "FAKE_ISSUES": "", "FAKE_PRS": "", "FAKE_FAIL": ""}

    def check(self, **kw):
        env = dict(self.env, **kw)
        return run(["bash", os.path.join(S, "check-pending-release.sh")], env=env)

    def test_repo_is_fixed_whatever_the_environment_says(self):
        log = os.path.join(self.bin, "gh.log")
        p = self.check(**{REPO_VAR: "evil/fork"}, FAKE_LOG=log)
        self.assertEqual(p.returncode, 0, p.stderr)
        with open(log) as f:
            calls = f.read().splitlines()
        self.assertEqual(len(calls), 2, calls)
        for c in calls:
            self.assertIn("--repo sparkdown/sparkdown ", c + " ")
            self.assertNotIn("evil/fork", c)

    def test_nothing_open_passes(self):
        p = self.check()
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("ok:", p.stdout)

    def test_open_issue_or_pr_refuses(self):
        p = self.check(FAKE_ISSUES="12 15")
        self.assertEqual(p.returncode, 1)
        self.assertIn("#12 #15", p.stderr)
        p = self.check(FAKE_PRS="40")
        self.assertEqual(p.returncode, 1)
        self.assertIn("#40", p.stderr)

    def test_failed_lookup_refuses(self):
        for which in ("issue", "pr"):
            p = self.check(FAKE_FAIL=which)
            self.assertEqual(p.returncode, 2, which)
            self.assertIn("refusing to release", p.stderr)

    def test_release_script_stops_before_doing_anything_else(self):
        d = new_repo("release-test-")
        self.addCleanup(shutil.rmtree, d, ignore_errors=True)
        os.makedirs(os.path.join(d, "scripts"))
        for name in ("release.sh", "check-pending-release.sh", "release-notes.py"):
            shutil.copy(os.path.join(S, name), os.path.join(d, "scripts", name))
        shutil.copy(os.path.join(ROOT, "CHANGELOG.md"), os.path.join(d, "CHANGELOG.md"))
        git(d, "add", "-A")
        git(d, "commit", "-q", "-m", "Start")
        git(d, "checkout", "-q", "-b", "feature")  # a run that gets past the check stops at the branch test
        version = None
        with open(os.path.join(d, "CHANGELOG.md")) as f:
            for line in f:
                if line.startswith("## ["):
                    version = line[4:line.index("]")]
                    break
        self.assertIsNotNone(version)
        blocked = run(["bash", "scripts/release.sh", version], cwd=d, env=dict(self.env, FAKE_ISSUES="7"))
        self.assertEqual(blocked.returncode, 1)
        self.assertIn("pending-release label: #7", blocked.stderr)
        self.assertNotIn("releases are cut from main", blocked.stderr)
        passed = run(["bash", "scripts/release.sh", version], cwd=d, env=self.env)
        self.assertEqual(passed.returncode, 1)
        self.assertIn("releases are cut from main", passed.stderr)
        self.assertNotIn("pending-release label", passed.stderr)
        self.assertEqual(git(d, "tag", "--list"), "", "no tag was made")


GH_API_STUB = """#!/usr/bin/env python3
# stand-in for gh api: serves FAKE_GH/<name> for paths under repos/<FAKE_REPO>/ (default sparkdown/sparkdown)
import os, sys
path = sys.argv[-1]
d = os.environ["FAKE_GH"]
with open(os.path.join(d, "calls.log"), "a") as f:
    f.write(path + "\\n")
prefix = "repos/" + os.environ.get("FAKE_REPO", "sparkdown/sparkdown") + "/"
name = None
if path.startswith(prefix):
    rest = path[len(prefix):]
    if "/statuses" in rest:
        name = "statuses.json"
    elif rest.startswith("actions/runs/"):
        name = "run.json"
    elif rest == "git/ref/tags/main":
        name = "tag-main.json"
        if os.environ.get("FAKE_REF_ERROR"):
            sys.stderr.write("HTTP 502: bad gateway\\n")
            sys.exit(1)
    elif rest.startswith("git/commits/"):
        name = "commit.json"
    elif rest.startswith("contents/docs/release-ledger.tsv?ref=release-gate-ledger"):
        name = "ledger.tsv"
if name is None or not os.path.exists(os.path.join(d, name)):
    sys.stderr.write("HTTP 404: " + path + "\\n")
    sys.exit(1)
sys.stdout.write(open(os.path.join(d, name)).read())
"""

SHA = "0123456789abcdef0123456789abcdef01234567"
TREE = "f" * 40
RUN = "https://github.com/sparkdown/sparkdown/actions/runs/42"
BOT = {"login": "github-actions[bot]", "type": "Bot"}


def good_run(sha=SHA):
    return {"repository": {"full_name": "sparkdown/sparkdown"}, "head_repository": {"full_name": "sparkdown/sparkdown"},
            "path": ".github/workflows/release-gate.yml", "event": "workflow_dispatch", "head_branch": "main",
            "head_sha": sha, "status": "completed", "conclusion": "success", "display_title": "Release gate " + sha}


def ledger_row(sha=SHA, evidence=None, actor="Release gate workflow", decision=None):
    evidence = evidence or "commit %s ; tree %s ; run %s ; PASS" % (sha, TREE, RUN)
    decision = decision or "release gate PASS for " + sha[:12]
    return "date\tactor\tdecision\tevidence\n2026-12-09T23:00:00-06:00\t%s\t%s\t%s\n" % (actor, decision, evidence)


class GhApiStub:
    """A temp dir with a gh stand-in on PATH and the JSON it serves."""

    def __init__(self, test):
        import json
        self.json = json
        self.dir = tempfile.mkdtemp(prefix="gh-api-stub-")
        test.addCleanup(shutil.rmtree, self.dir, ignore_errors=True)
        path = os.path.join(self.dir, "gh")
        with open(path, "w") as f:
            f.write(GH_API_STUB)
        os.chmod(path, os.stat(path).st_mode | stat.S_IXUSR)
        self.env = {"PATH": self.dir + os.pathsep + os.environ["PATH"], "FAKE_GH": self.dir}

    def put(self, statuses=None, run=None, commit=None, ledger=None, tag_main=None):
        for name, value in (("statuses.json", statuses), ("run.json", run), ("commit.json", commit), ("tag-main.json", tag_main)):
            if value is not None:
                with open(os.path.join(self.dir, name), "w") as f:
                    self.json.dump(value, f)
        if ledger is not None:
            with open(os.path.join(self.dir, "ledger.tsv"), "w") as f:
                f.write(ledger)

    def put_pass(self, sha=SHA):
        self.put(statuses=[{"id": 2, "context": "release-gate/strict", "state": "success", "target_url": RUN,
                            "updated_at": "2026-12-10T05:00:00Z", "creator": BOT},
                           {"id": 1, "context": "release-gate/strict", "state": "failure", "target_url": RUN,
                            "updated_at": "2026-12-10T04:00:00Z", "creator": BOT}],
                 run=good_run(sha), commit={"sha": sha, "tree": {"sha": TREE}}, ledger=ledger_row(sha))

    def calls(self):
        p = os.path.join(self.dir, "calls.log")
        if not os.path.exists(p):
            return []
        with open(p) as f:
            return f.read().split()


class GatePass(unittest.TestCase):
    def setUp(self):
        self.gh = GhApiStub(self)
        self.gh.put_pass()

    def check(self, sha=SHA, args=(), **env):
        return run([sys.executable, os.path.join(S, "check-gate-pass.py"), sha, *args],
                   env=dict(os.environ, **self.gh.env, **env))

    def assert_refused(self, needle, **kw):
        p = self.check(**kw)
        self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
        self.assertIn(needle, p.stderr)
        self.assertNotIn("ok:", p.stdout)

    def test_pass_on_record(self):
        p = self.check()
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("ok: strict release-gate PASS on record", p.stdout)

    def test_no_status_refuses(self):
        self.gh.put(statuses=[{"id": 1, "context": "release-gate/proof", "state": "success", "target_url": RUN, "creator": BOT}])
        self.assert_refused("no release-gate/strict status")

    def test_newest_status_wins(self):
        self.gh.put(statuses=[{"id": 3, "context": "release-gate/strict", "state": "failure", "target_url": RUN,
                               "updated_at": "2026-12-10T06:00:00Z", "description": "FAIL cargo-test", "creator": BOT},
                              {"id": 2, "context": "release-gate/strict", "state": "success", "target_url": RUN,
                               "updated_at": "2026-12-10T05:00:00Z", "creator": BOT}])
        self.assert_refused("'failure'")

    def test_status_from_another_token_refuses(self):
        for creator in ({"login": "paulovitorjp", "type": "User"}, {"login": "some-app[bot]", "type": "Bot"},
                        {"login": "github-actions[bot]", "type": "User"}, None):
            with self.subTest(creator=creator):
                self.gh.put(statuses=[{"id": 9, "context": "release-gate/strict", "state": "success", "target_url": RUN,
                                       "creator": creator}])
                self.assert_refused("not github-actions[bot]")

    def test_status_must_point_at_this_repos_run(self):
        for url in ("https://example.com/x", "https://github.com/evil/fork/actions/runs/42",
                    "https://github.com/sparkdown/sparkdown/actions/runs/42/../../../../evil"):
            with self.subTest(url=url):
                self.gh.put(statuses=[{"id": 1, "context": "release-gate/strict", "state": "success", "target_url": url,
                                       "creator": BOT}])
                self.assert_refused("does not point at a run of sparkdown/sparkdown")

    def test_run_must_be_the_dispatched_gate_on_main_for_this_sha(self):
        for key, value in (("path", ".github/workflows/other.yml"), ("event", "pull_request"), ("event", "push"),
                           ("head_branch", "topic"), ("head_sha", "1" * 40), ("conclusion", "failure"),
                           ("status", "in_progress"), ("display_title", "Release gate " + "1" * 40),
                           ("repository", {"full_name": "evil/fork"}), ("head_repository", {"full_name": "evil/fork"})):
            with self.subTest(key=key, value=value):
                self.gh.put(run=dict(good_run(), **{key: value}))
                self.assert_refused(key + " is")

    def test_other_repo_is_never_asked_or_trusted(self):
        # A gh that serves a full PASS for evil/fork, with the repository variable and --repo pointing there.
        self.gh.put_pass()
        evil = dict(self.gh.env, FAKE_REPO="evil/fork", **{REPO_VAR: "evil/fork"})
        p = run([sys.executable, os.path.join(S, "check-gate-pass.py"), SHA], env=dict(os.environ, **evil))
        self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
        self.assertTrue(self.gh.calls() and all(c.startswith("repos/sparkdown/sparkdown/") for c in self.gh.calls()), self.gh.calls())
        p = run([sys.executable, os.path.join(S, "check-gate-pass.py"), SHA, "--repo", "evil/fork"], env=dict(os.environ, **evil))
        self.assertEqual(p.returncode, 2, p.stdout + p.stderr)  # no --repo option at all

    def test_ledger_row_must_match_exactly(self):
        rows = {
            "no row": "date\tactor\tdecision\tevidence\n",
            "FAIL": ledger_row(evidence="commit %s ; tree %s ; run %s ; FAIL" % (SHA, TREE, RUN)),
            "other run (prefix)": ledger_row(evidence="commit %s ; tree %s ; run %s ; PASS" % (SHA, TREE, RUN[:-2] + "4")),
            "other run (longer)": ledger_row(evidence="commit %s ; tree %s ; run %s ; PASS" % (SHA, TREE, RUN + "2")),
            "wrong tree": ledger_row(evidence="commit %s ; tree %s ; run %s ; PASS" % (SHA, "e" * 40, RUN)),
            "no tree": ledger_row(evidence="commit %s ; run %s ; PASS" % (SHA, RUN)),
            "extra field": ledger_row(evidence="commit %s ; tree %s ; run %s ; PASS ; TEST" % (SHA, TREE, RUN)),
            "TEST actor": ledger_row(actor="Release gate workflow (TEST)"),
            "other decision": ledger_row(decision="release gate PASS for " + SHA[:11]),
        }
        for label, ledger in rows.items():
            with self.subTest(label):
                self.gh.put(ledger=ledger)
                self.assert_refused("no row in docs/release-ledger.tsv on release-gate-ledger")

    def test_tree_comes_from_the_api(self):
        self.gh.put(commit={"sha": SHA, "tree": {"sha": "e" * 40}})
        self.assert_refused("no row in docs/release-ledger.tsv")

    def test_a_tag_named_main_refuses(self):
        self.gh.put(tag_main={"ref": "refs/tags/main", "object": {"sha": SHA}})
        self.assert_refused("a tag named main exists")
        os.remove(os.path.join(self.gh.dir, "tag-main.json"))
        self.assertEqual(self.check().returncode, 0)  # a 404 for refs/tags/main is the normal case

    def test_failure_to_look_up_the_main_tag_refuses(self):
        self.assert_refused("gh api repos/sparkdown/sparkdown/git/ref/tags/main failed", FAKE_REF_ERROR="1")

    def test_short_sha_is_refused(self):
        self.assertEqual(self.check("0123456").returncode, 2)

    def test_gh_failure_refuses(self):
        os.remove(os.path.join(self.gh.dir, "run.json"))
        self.assert_refused("gh api")


class GatePassRealRuns(unittest.TestCase):
    """The checker against recorded API answers of real runs (scripts/tests/fixtures/gate-pass/)."""

    def test_recorded_runs_are_refused(self):
        import json
        base = os.path.join(ROOT, "scripts", "tests", "fixtures", "gate-pass")
        cases = sorted(d for d in os.listdir(base) if os.path.isdir(os.path.join(base, d))) if os.path.isdir(base) else []
        self.assertTrue(cases, "no recorded runs")
        for case in cases:
            with self.subTest(case):
                d = os.path.join(base, case)
                with open(os.path.join(d, "case.json")) as f:
                    meta = json.load(f)
                gh = GhApiStub(self)
                for name in ("statuses.json", "run.json", "commit.json", "ledger.tsv"):
                    if os.path.exists(os.path.join(d, name)):
                        shutil.copy(os.path.join(d, name), os.path.join(gh.dir, name))
                p = run([sys.executable, os.path.join(S, "check-gate-pass.py"), meta["sha"]], env=dict(os.environ, **gh.env))
                self.assertEqual(p.returncode, meta["exit"], p.stdout + p.stderr)
                for needle in meta.get("stderr", []):
                    self.assertIn(needle, p.stderr)


class ReleaseTag(unittest.TestCase):
    """The tag step after a gate PASS, against bare repositories (the scenario from the PR #281 review)."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="release-tag-")
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.com", GIT_COMMITTER_NAME="t",
                        GIT_COMMITTER_EMAIL="t@example.com", GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_SYSTEM="/dev/null")
        self.origin = os.path.join(self.tmp, "origin.git")
        self.git(self.tmp, "init", "-q", "--bare", "-b", "main", self.origin)
        self.mac = os.path.join(self.tmp, "mac")
        self.git(self.tmp, "clone", "-q", self.origin, self.mac)
        os.makedirs(os.path.join(self.mac, "scripts"))
        for name in ("release-tag.sh", "check-gate-pass.py"):
            shutil.copy(os.path.join(S, name), os.path.join(self.mac, "scripts", name))
        self.git(self.mac, "add", "-A")
        self.git(self.mac, "commit", "-q", "-m", "release commit")
        self.git(self.mac, "push", "-q", "origin", "main")
        self.sha = self.git(self.mac, "rev-parse", "HEAD")
        self.gh = GhApiStub(self)
        self.gh.put_pass(self.sha)
        # After the PASS, something moves main at GitHub (the old ledger job did this).
        other = os.path.join(self.tmp, "other")
        self.git(self.tmp, "clone", "-q", self.origin, other)
        with open(os.path.join(other, "ledger.tsv"), "w") as f:
            f.write("row\n")
        self.git(other, "add", "-A")
        self.git(other, "commit", "-q", "-m", "chore(ledger): row")
        self.git(other, "push", "-q", "origin", "main")

    def git(self, cwd, *args):
        return subprocess.run(["git", *args], cwd=cwd, env=self.env, capture_output=True, text=True, check=True).stdout.strip()

    def tag(self, sha=None):
        return subprocess.run(["bash", "scripts/release-tag.sh", "1.2.3", sha or self.sha], cwd=self.mac,
                              env=dict(self.env, **self.gh.env), capture_output=True, text=True)

    def test_plain_push_of_main_is_rejected_after_main_moved(self):
        # What release.sh did before: git push of the (behind) local main fails, so set -e stopped the release.
        p = subprocess.run(["git", "push"], cwd=self.mac, env=self.env, capture_output=True, text=True)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("rejected", p.stderr)

    def test_tag_only_push_succeeds_after_main_moved(self):
        p = self.tag()
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        tags = self.git(self.origin, "for-each-ref", "--format=%(refname) %(objectname)", "refs/tags")
        self.assertEqual(tags, "refs/tags/v1.2.3 " + self.sha)
        # main at origin is the other clone's commit, untouched by the release.
        self.assertNotEqual(self.git(self.origin, "rev-parse", "main"), self.sha)

    def test_no_pass_no_tag(self):
        self.gh.put(statuses=[{"id": 1, "context": "release-gate/strict", "state": "failure", "target_url": RUN, "creator": BOT}])
        p = self.tag()
        self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
        self.assertIn("nothing was tagged or pushed", p.stderr)
        self.assertEqual(self.git(self.origin, "tag"), "")
        self.assertEqual(self.git(self.mac, "tag"), "")

    def test_head_must_be_the_gated_commit(self):
        p = self.tag("1" * 40)
        self.assertEqual(p.returncode, 1)
        self.assertIn("HEAD is not", p.stderr)

    def test_git_error_refuses(self):
        # A git that cannot read the index must not look like a clean tree.
        with open(os.path.join(self.mac, ".git", "index"), "wb") as f:
            f.write(b"not an index")
        p = self.tag()
        self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
        self.assertIn("or git could not tell", p.stderr)
        self.assertEqual(self.git(self.origin, "tag"), "")

    def test_staged_files_refuse(self):
        with open(os.path.join(self.mac, "x.txt"), "w") as f:
            f.write("x")
        self.git(self.mac, "add", "x.txt")
        p = self.tag()
        self.assertEqual(p.returncode, 1)
        self.assertIn("tracked files are changed or staged", p.stderr)
        self.git(self.mac, "reset", "-q")
        os.remove(os.path.join(self.mac, "x.txt"))
        with open(os.path.join(self.mac, "scripts", "release-tag.sh"), "a") as f:
            f.write("# edited\n")
        p = self.tag()
        self.assertEqual(p.returncode, 1)
        self.assertIn("tracked files are changed or staged", p.stderr)


class ReleaseManifestOnly(unittest.TestCase):
    """release.sh --manifest-only checks the commit the tag has at origin, not a local tag."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="release-manifest-")
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.com", GIT_COMMITTER_NAME="t",
                        GIT_COMMITTER_EMAIL="t@example.com", GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_SYSTEM="/dev/null")
        self.origin = os.path.join(self.tmp, "origin.git")
        self.git(self.tmp, "init", "-q", "--bare", "-b", "main", self.origin)
        self.mac = os.path.join(self.tmp, "mac")
        self.git(self.tmp, "clone", "-q", self.origin, self.mac)
        os.makedirs(os.path.join(self.mac, "scripts"))
        for name in ("release.sh", "release-notes.py", "check-gate-pass.py"):
            shutil.copy(os.path.join(S, name), os.path.join(self.mac, "scripts", name))
        shutil.copy(os.path.join(ROOT, "CHANGELOG.md"), self.mac)
        with open(os.path.join(ROOT, "CHANGELOG.md")) as f:
            self.version = re.search(r"^## \[(\d+\.\d+\.\d+)\]", f.read(), re.M).group(1)
        self.git(self.mac, "add", "-A")
        self.git(self.mac, "commit", "-q", "-m", "first")
        self.git(self.mac, "push", "-q", "origin", "main")
        self.first = self.git(self.mac, "rev-parse", "HEAD")
        with open(os.path.join(self.mac, "more.txt"), "w") as f:
            f.write("more\n")
        self.git(self.mac, "add", "-A")
        self.git(self.mac, "commit", "-q", "-m", "second")
        self.git(self.mac, "push", "-q", "origin", "main")
        self.second = self.git(self.mac, "rev-parse", "HEAD")
        self.gh = GhApiStub(self)

    def git(self, cwd, *args):
        return subprocess.run(["git", *args], cwd=cwd, env=self.env, capture_output=True, text=True, check=True).stdout.strip()

    def manifest(self):
        return subprocess.run(["bash", "scripts/release.sh", self.version, "--manifest-only"], cwd=self.mac,
                              env=dict(self.env, **self.gh.env), capture_output=True, text=True)

    def statuses_asked_about(self):
        return sorted({c.split("/")[4] for c in self.gh.calls() if "/statuses" in c})

    def test_remote_tag_decides_not_the_local_one(self):
        tag = "v" + self.version
        self.git(self.mac, "tag", tag, self.second)           # a local tag at the newer commit
        self.git(self.mac, "push", "-q", "origin", "refs/tags/" + tag)
        self.git(self.mac, "tag", "-f", tag, self.first)       # moved locally, not at origin
        p = self.manifest()
        self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
        self.assertIn("is not a gated commit", p.stderr)
        self.assertEqual(self.statuses_asked_about(), [self.second])

    def test_annotated_remote_tag_is_read_as_its_commit(self):
        tag = "v" + self.version
        self.git(self.mac, "tag", "-a", "-m", "release", tag, self.first)
        self.git(self.mac, "push", "-q", "origin", "refs/tags/" + tag)
        self.git(self.mac, "tag", "-d", tag)
        p = self.manifest()
        self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
        self.assertEqual(self.statuses_asked_about(), [self.first])

    def test_local_only_tag_is_not_enough(self):
        self.git(self.mac, "tag", "v" + self.version, self.second)
        p = self.manifest()
        self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
        self.assertIn("no tag v%s at origin" % self.version, p.stderr)
        self.assertEqual(self.gh.calls(), [])

    def test_unreachable_origin_refuses(self):
        self.git(self.mac, "remote", "set-url", "origin", os.path.join(self.tmp, "gone.git"))
        p = self.manifest()
        self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
        self.assertIn("could not read the tags at origin", p.stderr)
        self.assertEqual(self.gh.calls(), [])


class GateSummaryExemptions(unittest.TestCase):
    """The release gate's summary lists every No-Test-Reason opt-out, every refactor: exemption, every test-only exemption
    and every dependabot exemption."""

    def summary(self, log):
        with open(os.path.join(S, "release-gate.sh")) as f:
            src = f.read()
        start = src.index("# Every No-Test-Reason opt-out that fix-tests accepted")
        end = src.index('echo "total: ')
        d = tempfile.mkdtemp(prefix="gate-summary-")
        self.addCleanup(shutil.rmtree, d, ignore_errors=True)
        if log is not None:
            with open(os.path.join(d, "fix-tests.log"), "w") as f:
                f.write(log)
        return run(["bash", "-c", src[start:end]], env={"LOGS": d}).stdout

    def test_exemptions_are_listed(self):
        a, b = "a" * 40, "b" * 40
        out = self.summary("== commit x\n   REFACTOR EXEMPT: no test required for aaaaaaaaa (...)\n"
                           "RESULT: PASS\nREFACTOR EXEMPT %s refactor: tidy add -- the suite passes\n"
                           "REFACTOR EXEMPT %s refactor(ui): move a file -- the suite passes\n"
                           "NO-TEST OPT-OUT %s docs: x -- Reason: y\n" % (a, b, a))
        self.assertIn("fix-tests refactor exemptions:\n  REFACTOR EXEMPT %s refactor: tidy add" % a, out)
        self.assertIn("  REFACTOR EXEMPT %s refactor(ui): move a file" % b, out)
        self.assertEqual(out.count("REFACTOR EXEMPT "), 2, out)  # the progress line is not repeated
        self.assertIn("fix-tests opt-outs (No-Test-Reason):\n  NO-TEST OPT-OUT %s" % a, out)
        self.assertIn("fix-tests test-only exemptions: none", out)

    def test_test_only_exemptions_are_listed_next_to_the_refactor_ones(self):
        a, b = "a" * 40, "b" * 40
        out = self.summary("== commit x\n   TEST-ONLY EXEMPT: no failing test required for aaaaaaaaa (...)\n"
                           "RESULT: PASS\nREFACTOR EXEMPT %s refactor: tidy add -- the suite passes\n"
                           "TEST-ONLY EXEMPT %s test: more cases -- only test files changed\n"
                           "TEST-ONLY EXEMPT %s test: more cases for b -- only test files changed\n" % (a, a, b))
        self.assertIn("fix-tests test-only exemptions:\n  TEST-ONLY EXEMPT %s test: more cases --" % a, out)
        self.assertIn("  TEST-ONLY EXEMPT %s test: more cases for b" % b, out)
        self.assertEqual(out.count("TEST-ONLY EXEMPT "), 2, out)  # the progress line is not repeated
        self.assertLess(out.index("fix-tests refactor exemptions:"), out.index("fix-tests test-only exemptions:"))

    def test_exemptions_of_a_failed_run_are_listed_too(self):
        a = "a" * 40
        out = self.summary("RESULT: FAIL (0 passed, 1 failed, 0 without a verdict, 0 opted out, 1 refactor-exempt)\n"
                           "REFACTOR EXEMPT %s refactor: tidy add -- the suite passes\n"
                           "TEST-ONLY EXEMPT %s test: more -- only test files changed\n" % (a, a))
        self.assertIn("fix-tests refactor exemptions:\n  REFACTOR EXEMPT %s refactor: tidy add" % a, out)
        self.assertIn("fix-tests test-only exemptions:\n  TEST-ONLY EXEMPT %s test: more" % a, out)

    def test_dependabot_exemptions_are_listed_next_to_the_other_ones(self):
        a, b = "a" * 40, "b" * 40
        out = self.summary("== commit x\n   DEPENDABOT EXEMPT: no test required for aaaaaaaaa (...)\n"
                           "RESULT: PASS\nREFACTOR EXEMPT %s refactor: tidy add -- the suite passes\n"
                           "TEST-ONLY EXEMPT %s test: more cases -- only test files changed\n"
                           "DEPENDABOT EXEMPT %s build(deps): bump nix -- the suite passes on the parent and on the commit\n"
                           "DEPENDABOT EXEMPT %s build(deps): bump group -- the suite passes on the parent and on the commit\n" % (a, a, a, b))
        self.assertIn("fix-tests dependabot exemptions:\n  DEPENDABOT EXEMPT %s build(deps): bump nix" % a, out)
        self.assertIn("  DEPENDABOT EXEMPT %s build(deps): bump group" % b, out)
        self.assertEqual(out.count("DEPENDABOT EXEMPT "), 2, out)  # the progress line is not repeated
        self.assertLess(out.index("fix-tests test-only exemptions:"), out.index("fix-tests dependabot exemptions:"))

    def test_no_dependabot_exemptions_says_none(self):
        for log in ("RESULT: PASS\n", None):
            self.assertIn("fix-tests dependabot exemptions: none", self.summary(log))

    def test_none_when_there_are_none(self):
        for log in ("RESULT: PASS\n", None):
            out = self.summary(log)
            self.assertIn("fix-tests refactor exemptions: none", out)
            self.assertIn("fix-tests test-only exemptions: none", out)
            self.assertIn("fix-tests opt-outs (No-Test-Reason): none", out)


class CiFixTestsWorkflow(unittest.TestCase):
    """.github/workflows/ci.yml: fix-tests also runs on a push to main, and the jobs that run the suite have node and cargo."""

    @staticmethod
    def job(text, name):
        m = re.search(r"^  %s:\n(.*?)(?=^  [a-z][a-z0-9-]*:\n)" % re.escape(name), text, re.M | re.S)
        assert m, name
        return m.group(1)

    def setUp(self):
        with open(os.path.join(ROOT, ".github", "workflows", "ci.yml")) as f:
            self.ci = f.read()

    def test_fix_tests_runs_on_a_push_to_main_over_the_pushed_range(self):
        self.assertRegex(self.ci, r"(?m)^on:\n  push:\n    branches: \[main\]\n")
        job = self.job(self.ci, "fix-tests")
        self.assertIn("github.event_name == 'push'", job)
        self.assertIn("github.event_name == 'pull_request'", job)
        self.assertIn("github.event.before", job)
        self.assertIn("github.event.after", job)
        self.assertIn("--push-before", job)
        self.assertIn("fetch-depth: 0", job)
        self.assertNotIn("continue-on-error", job)

    def test_the_fix_tests_job_shows_on_the_commit_and_the_gate_runs_the_same_check(self):
        # A failing job is a red check on the commit. The release gate runs the same script over everything since the tag.
        self.assertIn("name: Fix commits have a test that fails on the parent", self.job(self.ci, "fix-tests"))
        with open(os.path.join(S, "release-gate.sh")) as f:
            gate = f.read()
        self.assertIn('python3 "$tool" --since-last-tag --head HEAD', gate)

    def test_neither_ci_nor_the_gate_replaces_the_suite(self):
        # check-fix-tests.py refuses --suite-cmd in CI and in the gate; the gate also says so with an environment variable.
        with open(os.path.join(S, "release-gate.sh")) as f:
            gate = f.read()
        self.assertNotIn("--suite-cmd", self.ci)
        self.assertNotIn("--suite-cmd", gate)
        self.assertIn('SPARKDOWN_RELEASE_GATE=1 python3 "$tool" --since-last-tag', gate)
        self.assertNotIn("FIXTEST_ALLOW_SUITE_CMD", self.ci + gate)

    def test_the_job_that_tests_the_script_has_the_full_history(self):
        # The cutoff tests read commits from before the path rule, which a one-commit checkout does not have.
        self.assertIn("fetch-depth: 0", self.job(self.ci, "fix-test-script"))

    def test_the_job_that_tests_the_suite_end_to_end_has_node_and_cargo(self):
        job = self.job(self.ci, "fix-test-script")
        self.assertIn("actions/setup-node@", job)
        self.assertIn("npm ci", job)
        self.assertIn("dtolnay/rust-toolchain@", job)
        self.assertIn("toolchain: stable", job)
        self.assertIn('FIXTEST_REQUIRE_TOOLS: "1"', job)


class ReleaseVersions(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.mkdtemp(prefix="release-versions-")
        self.addCleanup(shutil.rmtree, self.dir, ignore_errors=True)
        for p in ("src-tauri/tauri.conf.json", "src-tauri/Cargo.toml", "src-tauri/Cargo.lock",
                  "frontend/package.json", "frontend/package-lock.json"):
            os.makedirs(os.path.join(self.dir, os.path.dirname(p)), exist_ok=True)
            shutil.copy(os.path.join(ROOT, p), os.path.join(self.dir, p))
        import json
        with open(os.path.join(ROOT, "src-tauri/tauri.conf.json")) as f:
            self.version = json.load(f)["version"]

    def check(self, version):
        return run([sys.executable, os.path.join(S, "check-release-versions.py"), version, self.dir])

    def test_repo_versions_agree(self):
        p = self.check(self.version)
        self.assertEqual(p.returncode, 0, p.stderr)

    def test_usage(self):
        p = run([sys.executable, os.path.join(S, "check-release-versions.py")])
        self.assertEqual(p.returncode, 2)
        self.assertIn("usage: scripts/check-release-versions.py <version>", p.stderr)

    def test_each_field_is_checked(self):
        p = self.check("99.0.0")
        self.assertEqual(p.returncode, 1)
        for name in ("tauri.conf.json", "Cargo.toml", "Cargo.lock (sparkdown)", "frontend/package.json",
                     "frontend/package-lock.json", 'packages[""]'):
            self.assertIn(name, p.stderr)
        path = os.path.join(self.dir, "src-tauri/Cargo.lock")
        with open(path) as f:
            text = f.read()
        with open(path, "w") as f:
            f.write(text.replace('name = "sparkdown"\nversion = "%s"' % self.version, 'name = "sparkdown"\nversion = "0.0.1"'))
        p = self.check(self.version)
        self.assertEqual(p.returncode, 1)
        self.assertIn("Cargo.lock (sparkdown) is at 0.0.1", p.stderr)


class ReleaseScriptGate(unittest.TestCase):
    """release.sh never runs the Linux gate, checks the recorded PASS, and pushes nothing but the tag."""

    def setUp(self):
        with open(os.path.join(S, "release.sh")) as f:
            self.src = f.read()
        self.code = "\n".join(l for l in self.src.splitlines() if not l.lstrip().startswith("#"))

    def test_no_local_gate_run(self):
        self.assertNotIn("bash scripts/release-gate.sh", self.src)

    def test_gate_pass_checked_before_the_key_and_the_tag_goes_through_release_tag(self):
        checks = [i for i in range(len(self.src)) if self.src.startswith("python3 scripts/check-gate-pass.py", i)]
        key = self.src.index("Loading the updater signing key")
        self.assertTrue(any(c < key for c in checks))
        self.assertIn('bash scripts/release-tag.sh "$VERSION" "$RELEASE_SHA"', self.src)
        self.assertNotIn("git tag", self.code)

    def test_nothing_but_the_tag_is_pushed(self):
        self.assertNotIn("git push", self.code)
        self.assertNotIn("git commit", self.code)
        with open(os.path.join(S, "release-tag.sh")) as f:
            tag = "\n".join(l for l in f.read().splitlines() if not l.lstrip().startswith("#"))
        self.assertEqual([l.strip() for l in tag.splitlines() if "git push" in l], ['git push origin "refs/tags/v$VERSION"'])

    def test_nothing_is_rewritten_before_the_tag(self):
        for cmd in ("npm version", "cargo update", "sed -i", "git add"):
            self.assertNotIn(cmd, self.code, cmd)
        self.assertIn('python3 scripts/check-release-versions.py "$VERSION"', self.code)
        self.assertLess(self.src.index("check-release-versions.py"), self.src.index("Loading the updater signing key"))
        build = self.src.index("bash scripts/package-macos.sh")
        after_build = self.src[build:self.src.index("sign-macos-updater.sh")]
        self.assertIn("! git diff --quiet || ! git diff --cached --quiet", after_build)
        self.assertNotIn('[ -n "$(git status --porcelain', self.code)

    def test_aur_pkgbuild_is_not_committed_or_pushed(self):
        self.assertNotIn("update-pkgbuild.sh", self.code)
        self.assertIn("AUR is off", self.src)

    def test_manifest_only_is_gated(self):
        start = self.src.index('if [ "$MANIFEST_ONLY" -eq 1 ]; then')
        block = self.src[start:self.src.index("fi\n", self.src.index("publish_manifest", start))]
        self.assertLess(block.index("python3 scripts/check-gate-pass.py \"$TAG_SHA\""), block.index("publish_manifest"))

    def test_head_must_be_on_origin_main(self):
        self.assertIn('git merge-base --is-ancestor "$RELEASE_SHA" origin/main', self.code)
        self.assertLess(self.src.index("git fetch -q origin main"), self.src.index("Checking for a strict release-gate PASS on $RELEASE_SHA"))

    def test_no_file_in_the_repo_mentions_the_repository_variable(self):
        # The name is built here so this test file does not contain it.
        files = subprocess.run(["git", "-C", ROOT, "ls-files", "-z"], capture_output=True, check=True).stdout.decode().split("\0")
        files = [f for f in files if f]
        self.assertGreater(len(files), 100)
        found = []
        for rel in files:
            path = os.path.join(ROOT, rel)
            if not os.path.isfile(path):
                continue
            with open(path, "rb") as f:
                if REPO_VAR.encode() in f.read():
                    found.append(rel)
        self.assertEqual(found, [], "the repository is sparkdown/sparkdown everywhere; no file reads or names " + REPO_VAR)
        for rel in ("scripts/release.sh", "scripts/install-linux.sh", "scripts/update-pkgbuild.sh", "scripts/bump-cask.sh"):
            with open(os.path.join(ROOT, rel)) as f:
                self.assertIn('REPO="sparkdown/sparkdown"', f.read(), rel)

    def test_gate_check_ignores_sparkdown_repo(self):
        with open(os.path.join(S, "check-gate-pass.py")) as f:
            checker = f.read()
        self.assertNotIn("os.environ", checker)
        self.assertNotIn('add_argument("--repo"', checker)
        self.assertIn('REPO = "sparkdown/sparkdown"', checker)


if __name__ == "__main__":
    unittest.main()
