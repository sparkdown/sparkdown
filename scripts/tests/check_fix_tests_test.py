"""Tests for scripts/check-fix-tests.py.

The pure parts (commit classification, Rust test discovery, the parent overlay,
the verdicts from vitest and cargo output) run on samples. The end-to-end
tests build small git repositories and run the script on them: shell tests
always, a tiny Rust crate when cargo is installed, a vitest file when
frontend/node_modules exists. FIXTEST_REQUIRE_TOOLS=1 turns a missing tool
into a failure instead of a skip.

Run: bash scripts/tests/check-fix-tests.sh
"""
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock

sys.dont_write_bytecode = True
HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
SCRIPT = os.path.join(ROOT, "scripts", "check-fix-tests.py")
spec = importlib.util.spec_from_file_location("check_fix_tests", SCRIPT)
cft = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cft)
REQUIRE = os.environ.get("FIXTEST_REQUIRE_TOOLS") == "1"


def need(testcase, ok, what):
    if not ok:
        if REQUIRE:
            testcase.fail(f"{what} is required (FIXTEST_REQUIRE_TOOLS=1) but missing")
        testcase.skipTest(f"{what} is not installed")


class ClassifyTest(unittest.TestCase):
    def test_subject_prefixes(self):
        for s in ("fix: a", "Fix: a", "fix(ui): a", "fix!: a", "FIX(core)!: a"):
            self.assertTrue(cft.classify(s)[0], s)
        for s in ("Fixed a thing", "fixes: a", "prefix: a", "Fix the thing", "feat: fix a", "fix:"):
            self.assertFalse(cft.classify(s)[0], s)

    def test_paths_decide_not_the_subject(self):
        C = cft.Change
        for subject in ("chore: x", "feat(release): x (#1)", "docs: x", "refactor: x", "Handle a thing", "test: x", "ci: x"):
            for path in ("scripts/a.py", "scripts/tests/t.sh", "src-tauri/src/a.rs", "frontend/src/a.ts", ".github/workflows/w.yml"):
                self.assertTrue(cft.classify(subject, [C(path)])[0], (subject, path))
            for path in ("docs/a.md", "scripts/README.md", "CHANGELOG.md", "website/whats-new/0.5.0.html", "website/whats-new/index.md"):
                self.assertFalse(cft.classify(subject, [C(path)])[0], (subject, path))
        why = cft.classify("feat: x", [C("docs/a.md"), C("scripts/a.py"), C("scripts/b.py")])[1]
        self.assertEqual(why, "changes scripts/a.py, scripts/b.py")

    CODE_PATHS = (
        "src-tauri/Cargo.toml", "src-tauri/Cargo.lock", "src-tauri/tauri.conf.json", "src-tauri/capabilities/default.json",
        "src-tauri/build.rs", "frontend/package.json", "frontend/package-lock.json", "frontend/vite.config.ts",
        "frontend/tsconfig.json", "frontend/index.html", "e2e/lib/x.py", "worker/src/index.ts", "packaging/aur/PKGBUILD",
        ".github/CODEOWNERS", ".github/dependabot.yml", "src-tauri/resources/a.json", "website/index.html", "LICENSE",
        "docs/release-ledger.tsv", "src-tauri/tests/a.rs", "assets/source-art/icon.svg", ".cursor/rules/a.mdc")

    def test_every_path_is_code_except_markdown_and_whats_new(self):
        C = cft.Change
        for path in self.CODE_PATHS:
            self.assertEqual(cft.code_paths([C(path)]), [path], path)
            self.assertTrue(cft.classify("chore: x", [C(path)])[0], path)
        for path in ("a.md", "docs/a.md", "docs/sub/b.md", "frontend/README.md", "website/whats-new/0.5.0.html"):
            self.assertEqual(cft.code_paths([C(path)]), [], path)
            self.assertFalse(cft.classify("chore: x", [C(path)])[0], path)
        self.assertEqual(cft.classify("chore: x", [C("docs/a.md"), C("website/index.html")])[1], "changes website/index.html")

    def test_the_no_test_reason_allowlist_is_the_same_list(self):
        for path in self.CODE_PATHS + ("docs/link.md", "docs/a\tb.md"):
            for special in (False, True):
                c = cft.Change(path, "M", special)
                self.assertEqual(cft.code_paths([c]) != [], bool(cft.classify("chore: x", [c])[0]), (path, special))

    def test_symlinks_and_control_characters_are_code(self):
        C = cft.Change
        self.assertTrue(cft.classify("chore: x", [C("docs/link.md", "A", True)])[0])
        self.assertTrue(cft.classify("chore: x", [C("docs/a\tb.md")])[0])
        self.assertTrue(cft.classify("chore: x", [C("docs/a\nb.md")])[0])
        self.assertTrue(cft.classify("chore: x", [C("docs/a\x7fb.md")])[0])
        self.assertFalse(cft.classify("chore: x", [C("docs/my notes.md")])[0])
        self.assertEqual(cft.code_paths([C("docs/link.md", "A", True), C("docs/a.md"), "docs/b\x01.md", "docs/c.md"]),
                         ["docs/link.md", "docs/b\x01.md"])

    def test_trailers(self):
        msg = "Reopened windows focus the pane\n\nbody\n\nFixes-Test: layout_focused_pane\n"
        is_fix, why, fixes_test, reason = cft.classify(msg)
        self.assertTrue(is_fix)
        self.assertEqual((fixes_test, reason), ("layout_focused_pane", None))
        self.assertEqual(cft.classify("fix: x\n\n* No-Test-Reason: docs only")[3], "docs only")
        self.assertEqual(cft.classify("fix: x\n\nNo-Test-Reason:")[3], "")
        self.assertTrue(cft.classify("anything", forced=True)[0])


RUST_OLD = textwrap.dedent('''\
    pub enum Layout {
        Pane { session: String },
    }

    fn helper() -> String {
        "{ not a brace".to_string() // } nor this
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn pane(s: &str) -> Layout {
            Layout::Pane { session: s.to_string() }
        }

        #[test]
        fn old_test() {
            assert_eq!(helper(), "{ not a brace");
            let _ = pane("a");
        }
    }
''')

RUST_NEW = textwrap.dedent('''\
    pub enum Layout {
        Pane { session: String, focused: Option<bool> },
    }

    fn helper() -> String {
        "{ not a brace".to_string() // } nor this
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn pane(s: &str) -> Layout {
            Layout::Pane { session: s.to_string(), focused: None }
        }

        #[test]
        fn old_test() {
            assert_eq!(helper(), "{ not a brace");
            let _ = pane("a");
        }

        #[test]
        fn new_test() {
            let l = Layout::Pane { session: "x".into(), focused: Some(true) };
            let Layout::Pane { focused, .. } = l;
            assert_eq!(focused, Some(true));
        }
    }
''')


class RustTest(unittest.TestCase):
    def test_discovery_ignores_braces_in_strings_and_comments(self):
        fns, regions = cft.rust_tests(RUST_NEW)
        self.assertEqual(sorted(fns), ["new_test", "old_test"])
        first, last = regions[0]
        self.assertEqual(RUST_NEW.splitlines()[first - 1], "#[cfg(test)]")
        self.assertEqual(last, len(RUST_NEW.splitlines()))

    def test_cfg_conditions_that_need_test_open_a_test_region(self):
        for cond in ("test", " test ", "all(test, unix)", "all(unix, test)", "all(unix, not(windows), test)",
                     "all(any(test, test), unix)", "any(test, all(test, unix))", "all(any(test, all(unix, test)), unix)",
                     "all(test)", "any(test)"):
            src = "#[cfg(%s)]\nmod t {\n    #[test]\n    fn inner() { assert!(true); }\n}\n" % cond
            _, regions = cft.rust_tests(src)
            self.assertEqual(len(regions), 2, cond)
            src = "pub fn f() {}\n#[cfg(%s)]\n#[allow(dead_code)]\npub mod t {\n    fn helper() {}\n}\n" % cond
            _, regions = cft.rust_tests(src)
            self.assertEqual(regions, [(2, 6)], cond)

    def test_cfg_conditions_that_also_build_outside_tests_do_not(self):
        # any(test, X) builds whenever X holds, so a module under it can hold code that ships
        for cond in ("any(test, unix)", "any(unix, test)", "any(test, feature = \"x\")", "any(test, not(unix))",
                     "all(any(test, windows), unix)", "any(all(test, unix), windows)", "any(test, all(unix, windows))"):
            src = "#[cfg(%s)]\nmod t {\n    fn helper() {}\n}\n" % cond
            _, regions = cft.rust_tests(src)
            self.assertEqual(regions, [], cond)

    def test_cfg_conditions_without_the_test_word_do_not(self):
        for cond in ("not(test)", "all(testing, unix)", "all(unix, not(test))", "any(not(test), unix)",
                     "all(feature = \"test\", unix)", "feature = \"test\"", "test = \"x\"", "unix",
                     "all(unix, windows)", "all(my_test, unix)", "all(test_support, unix)", "all(unix, test_ok)",
                     "all(not(test), test_x)", "any()", "all()"):
            src = "#[cfg(%s)]\nmod t {\n    fn helper() {}\n}\n" % cond
            _, regions = cft.rust_tests(src)
            self.assertEqual(regions, [], cond)

    def test_tests_in_a_unix_only_test_module_are_found(self):
        src = textwrap.dedent('''\
            fn f() {}

            #[cfg(all(test, unix))]
            mod exec_tests {
                #[test]
                fn a() { assert_eq!(1, 1); }
            }
            ''')
        fns, regions = cft.rust_tests(src)
        self.assertEqual(list(fns), ["a"])
        self.assertIn((3, 7), regions)

    def test_cfg_matching_stays_fast_on_long_inputs(self):
        import time
        for unit in ("#[cfg(all(test, ", "#[cfg(any(", "#[cfg(", "#[cfg(all(unix, ", "#[cfg(all(not(test), "):
            src = unit * 20000
            t0 = time.monotonic()
            cft.rust_tests(src)
            self.assertLess(time.monotonic() - t0, 5, unit)
        t0 = time.monotonic()
        self.assertTrue(cft.cfg_requires_test("all(" * 50000 + "test" + ")" * 50000))
        self.assertLess(time.monotonic() - t0, 5)

    def test_raw_strings_chars_and_lifetimes(self):
        src = 'fn f<\'a>(x: &\'a str) -> char { let _ = r#"}{"#; \'}\' }\n#[test]\nfn t() { let _ = "}"; }\n'
        fns, _ = cft.rust_tests(src)
        self.assertEqual(list(fns), ["t"])

    def test_overlay_applies_only_the_test_hunks(self):
        with tempfile.TemporaryDirectory() as d:
            for name, text in (("old.rs", RUST_OLD), ("new.rs", RUST_NEW)):
                with open(os.path.join(d, name), "w") as f:
                    f.write(text)
            diff = subprocess.run(["git", "diff", "--no-index", "-U0", "--no-color", "old.rs", "new.rs"], cwd=d,
                                  capture_output=True, text=True).stdout
        patched, names = cft.rust_overlay(RUST_OLD, RUST_NEW, diff)
        self.assertEqual(names, ["new_test"])
        self.assertIn("Pane { session: String },", patched)         # the production change is not applied
        self.assertNotIn("session: String, focused", patched)
        self.assertIn("focused: None", patched)                     # the test helper change is
        self.assertIn("fn new_test()", patched)

    def test_new_file_is_taken_whole(self):
        patched, names = cft.rust_overlay(None, RUST_NEW, "")
        self.assertEqual(patched, RUST_NEW)
        self.assertEqual(names, ["new_test", "old_test"])


class RustTestModChangeTest(unittest.TestCase):
    """rust_changes_only_in_test_mods: a modified .rs file counts as test code when every changed line is inside a
    module under a cfg that needs test (the rule of rust_tests). The code outside the modules must be unchanged."""

    @staticmethod
    def src(cond="test", prod="1", body="assert_eq!(f(), 1);", extra=""):
        return ("fn f() -> i32 { %s }\n\n#[cfg(%s)]\nmod tests {\n    use super::*;%s\n\n    #[test]\n"
                "    fn a() { %s }\n}\n" % (prod, cond, extra, body))

    def test_a_change_inside_a_test_module_counts(self):
        for cond in ("test", "all(test, unix)", "all(unix, any(test, test))"):
            self.assertTrue(cft.rust_changes_only_in_test_mods(self.src(cond), self.src(cond, body="assert_eq!(f(), 2);")), cond)

    def test_an_added_or_removed_use_line_inside_a_test_module_counts(self):
        plain, with_use = self.src(), self.src(extra="\n    use std::fs;")
        self.assertTrue(cft.rust_changes_only_in_test_mods(plain, with_use))
        self.assertTrue(cft.rust_changes_only_in_test_mods(with_use, plain))

    def test_a_change_outside_the_module_does_not_count(self):
        self.assertFalse(cft.rust_changes_only_in_test_mods(self.src(), self.src(prod="2")))
        self.assertFalse(cft.rust_changes_only_in_test_mods(self.src(), self.src() + "fn g() {}\n"))
        self.assertFalse(cft.rust_changes_only_in_test_mods(self.src(), "use std::fs;\n" + self.src()))

    def test_a_hunk_inside_and_a_hunk_outside_do_not_count(self):
        self.assertFalse(cft.rust_changes_only_in_test_mods(self.src(), self.src(prod="2", body="assert_eq!(f(), 2);")))

    def test_modules_that_also_build_outside_tests_do_not_count(self):
        for cond in ("any(test, unix)", "not(test)", "feature = \"test\"", "all(testing, unix)", "unix"):
            self.assertFalse(cft.rust_changes_only_in_test_mods(self.src(cond), self.src(cond, body="assert_eq!(f(), 2);")), cond)

    def test_changing_the_cfg_of_a_module_does_not_count(self):
        old = self.src()
        for cond in ("not(test)", "any(test, unix)", "unix"):
            self.assertFalse(cft.rust_changes_only_in_test_mods(old, self.src(cond)), cond)
            self.assertFalse(cft.rust_changes_only_in_test_mods(self.src(cond), old), cond)
        self.assertFalse(cft.rust_changes_only_in_test_mods(old, old.replace("#[cfg(test)]\n", "")))
        self.assertFalse(cft.rust_changes_only_in_test_mods(old.replace("#[cfg(test)]\n", ""), old))
        self.assertTrue(cft.rust_changes_only_in_test_mods(old, self.src("all(test, unix)")))

    def test_moving_a_brace_so_the_module_swallows_code_does_not_count(self):
        old = self.src() + "fn g() -> i32 { 3 }\n"
        self.assertFalse(cft.rust_changes_only_in_test_mods(old, old.replace("}\nfn g", "\nfn g", 1).replace("1); }", "1); }\n}", 1)))
        self.assertFalse(cft.rust_changes_only_in_test_mods(old, old.replace("fn a() { assert_eq!(f(), 1); }\n}\n", "fn a() { assert_eq!(f(), 1); }\n")))

    def test_a_module_that_shares_its_line_with_code_is_not_test_code(self):
        old = "fn f() {} #[cfg(test)] mod t { fn a() {} }\n"
        self.assertFalse(cft.rust_changes_only_in_test_mods(old, old.replace("fn a() {}", "fn b() {}")))

    def test_braces_in_strings_and_comments_do_not_move_the_module(self):
        old = self.src(body='let _ = "}{"; // }\n        assert_eq!(f(), 1);')
        self.assertTrue(cft.rust_changes_only_in_test_mods(old, old.replace("f(), 1", "f(), 2")))
        self.assertFalse(cft.rust_changes_only_in_test_mods(old, old.replace("1 }", "2 }")))

    def test_files_that_are_new_deleted_or_unchanged_do_not_count(self):
        self.assertFalse(cft.rust_changes_only_in_test_mods(None, self.src()))
        self.assertFalse(cft.rust_changes_only_in_test_mods(self.src(), None))
        self.assertFalse(cft.rust_changes_only_in_test_mods(self.src(), self.src()))

    def test_it_stays_fast_on_many_modules(self):
        import time
        for unit in ("#[cfg(test)]\nmod t {\n}\n", "#[cfg(test)]\nmod t {\n", "#[cfg(all(test, "):
            src = unit * 20000
            t0 = time.monotonic()
            cft.rust_changes_only_in_test_mods(src, src + "x\n")
            self.assertLess(time.monotonic() - t0, 5, unit)

    def test_the_blocker_list_takes_a_module_only_change_as_a_test_file(self):
        changes = [cft.Change("src-tauri/src/git_write.rs"), cft.Change("src-tauri/src/other.rs")]
        got = dict(cft.test_only_blockers(changes, lambda path: path.endswith("git_write.rs")))
        self.assertEqual(got, {"src-tauri/src/other.rs": "not a test file"})
        self.assertEqual(dict(cft.test_only_blockers(changes)), {c.path: "not a test file" for c in changes})
        added = [cft.Change("src-tauri/src/new.rs", "A"), cft.Change("src-tauri/src/gone.rs", "D"),
                 cft.Change("src-tauri/src/helpers/x.rs"), cft.Change("src-tauri/src/mod.rs")]
        got = dict(cft.test_only_blockers(added, lambda path: True))
        self.assertEqual(sorted(got), sorted(c.path for c in added))
        self.assertEqual(got["src-tauri/src/helpers/x.rs"], "a fixture or helper")


class VerdictTest(unittest.TestCase):
    def report(self, failed=0, passed=1, suites=0, results=None):
        return {"numFailedTests": failed, "numPassedTests": passed, "numTotalTests": failed + passed,
                "numFailedTestSuites": suites, "testResults": results or []}

    def test_vitest(self):
        self.assertEqual(cft.eval_vitest(self.report(), 0)[0], "passed")
        status, failing, _ = cft.eval_vitest(self.report(1, 2, results=[
            {"name": "a.test.ts", "status": "failed", "assertionResults": [{"status": "failed", "fullName": "quit works"}, {"status": "passed", "fullName": "ok"}]}]), 1)
        self.assertEqual((status, failing), ("failed", ["quit works"]))
        status, failing, _ = cft.eval_vitest(self.report(0, 0, suites=1, results=[{"name": "b.test.ts", "status": "failed", "assertionResults": []}]), 1)
        self.assertEqual(status, "failed")
        self.assertIn("b.test.ts", failing[0])
        self.assertEqual(cft.eval_vitest(None, 1)[0], "error")
        self.assertEqual(cft.eval_vitest(self.report(0, 0), 0)[0], "error")  # no tests ran

    def test_cargo(self):
        ok = "running 1 test\ntest config::tests::t ... ok\n"
        bad = "test config::tests::t ... FAILED\n"
        compile_err = "error[E0559]: variant has no field named focused\n  --> src/config.rs:99:9\n\nerror: could not compile 'sparkdown' (lib test)\n"
        env_err = "error: failed to run custom build command for 'x'\n  --> build.rs:1\n"
        self.assertEqual(cft.eval_cargo(ok, 0, ["t"])[0], "passed")
        self.assertEqual(cft.eval_cargo(bad, 101, ["t"])[0], "failed")
        self.assertEqual(cft.eval_cargo(compile_err, 101, ["t"]), ("failed", ["t"], "does not compile"))
        coloured = "\x1b[0m\x1b[1m\x1b[38;5;9merror[E0425]\x1b[0m\x1b[1m: cannot find function\x1b[0m\n  \x1b[0m\x1b[34m--> \x1b[0msrc/lib.rs:11:31\n"
        self.assertEqual(cft.eval_cargo(coloured, 101, ["t"])[0], "failed")
        self.assertEqual(cft.eval_cargo(env_err, 101, ["t"])[0], "error")
        self.assertEqual(cft.eval_cargo("running 0 tests\n", 0, ["t"])[0], "error")        # filter matched nothing
        self.assertEqual(cft.eval_cargo("test a::t ... ignored\n", 0, ["t"])[0], "error")  # ignored does not count

    def test_cargo_ran_failures_need_an_assertion(self):
        def out(msg_new, msg_old=None):
            first = "thread 'a::t' panicked at " + ("'" + msg_old + "', src/a.rs:3:5" if msg_old else "src/a.rs:3:5:\n" + msg_new)
            return "test a::t ... FAILED\n\nfailures:\n\n---- a::t stdout ----\n" + first + "\n\nfailures:\n    a::t\n"
        for label, text in (("assert_eq", out("assertion `left == right` failed\n  left: 1\n right: 2")),
                            ("assert_ne", out("assertion `left != right` failed")),
                            ("assert", out("assertion failed: x > 1")),
                            ("debug_assert", out("assertion failed: x > 1")),
                            ("assert_eq with a message", out("assertion `left == right` failed: the sum\n  left: 1")),
                            ("older cargo assert", out("", "assertion failed: x > 1")),
                            ("older cargo assert_eq", out("", "assertion failed: `(left == right)`\n  left: `1`")),
                            ("coloured", out("\x1b[1massertion `left == right` failed\x1b[0m"))):
            with self.subTest(label):
                self.assertEqual(cft.cargo_ran_failures(text, ["t"]), ["t"])
        for label, text in (("unwrap on None", out("called `Option::unwrap()` on a `None` value")),
                            ("unwrap on Err", out("called `Result::unwrap()` on an `Err` value: ParseIntError")),
                            ("expect", out("no such value: Os")),
                            ("index", out("index out of bounds: the len is 1 but the index is 5")),
                            ("todo", out("not yet implemented")),
                            ("unimplemented", out("not implemented")),
                            ("panic", out("something went wrong")),
                            ("assert with its own message", out("the sum is wrong")),
                            ("a later line says assertion", out("something went wrong\nassertion: not a failed assert")),
                            ("old cargo, unwrap", out("", "called `Option::unwrap()` on a `None` value"))):
            with self.subTest(label):
                self.assertEqual(cft.cargo_ran_failures(text, ["t"]), [])
        no_panic = "test a::t ... FAILED\n\nfailures:\n\n---- a::t stdout ----\nsome output\n\nfailures:\n    a::t\n"
        self.assertEqual(cft.cargo_ran_failures(no_panic, ["t"]), [])
        self.assertEqual(cft.cargo_ran_failures("error[E0425]: cannot find function\n  --> src/lib.rs:1:1\n", ["t"]), [])

    def test_vitest_ran_failures_need_an_assertion_error(self):
        def rep(msg):
            return {"testResults": [{"assertionResults": [{"status": "failed", "fullName": "t", "failureMessages": [msg]}]}]}
        self.assertEqual(cft.vitest_ran_failures(rep("AssertionError: expected 3 to be 4 // Object.is equality")), ["t"])
        self.assertEqual(cft.vitest_ran_failures(rep("TypeError: twice is not a function")), [])
        self.assertEqual(cft.vitest_ran_failures({"testResults": [{"status": "failed", "assertionResults": []}]}), [])

    def test_script_ran_failure(self):
        self.assertTrue(cft.script_ran_failure("t.sh", 1, ""))
        self.assertFalse(cft.script_ran_failure("t.sh", 2, ""))
        self.assertFalse(cft.script_ran_failure("t.sh", 1, "t.sh: line 1: foo: command not found\n"))
        self.assertTrue(cft.script_ran_failure("t.py", 1, "...\nFAILED (failures=1)\n"))
        self.assertTrue(cft.script_ran_failure("t.py", 1, "...\nFAILED (failures=1, errors=1)\n"))
        self.assertFalse(cft.script_ran_failure("t.py", 1, "...\nFAILED (errors=1)\n"))
        self.assertFalse(cft.script_ran_failure("t.py", 1, "ModuleNotFoundError: No module named 'x'\n"))
        self.assertTrue(cft.script_ran_failure("t.py", 1, "Traceback ...\nAssertionError\n"))


# ------------------------------------------------------------ end to end

ENV = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.com", GIT_COMMITTER_NAME="t",
           GIT_COMMITTER_EMAIL="t@example.com", GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_SYSTEM="/dev/null")
# The script under test runs outside CI and the gate, with the test-only switch for --suite-cmd on. The tests that
# check the refusals set these back.
for _name in ("CI", "GITHUB_ACTIONS", "SPARKDOWN_RELEASE_GATE"):
    ENV.pop(_name, None)
ENV["FIXTEST_ALLOW_SUITE_CMD"] = "1"


class Repo:
    def __init__(self):
        self.dir = tempfile.mkdtemp(prefix="fixtest-unit-")
        self.work = tempfile.mkdtemp(prefix="fixtest-unit-work-")
        self.sh("git", "init", "-q", "-b", "main")

    def sh(self, *argv):
        return subprocess.run(argv, cwd=self.dir, env=ENV, capture_output=True, text=True, check=True).stdout.strip()

    def write(self, path, text):
        full = os.path.join(self.dir, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w") as f:
            f.write(textwrap.dedent(text))

    def commit(self, message):
        self.sh("git", "add", "-A")
        self.sh("git", "commit", "-q", "-m", message)
        return self.sh("git", "rev-parse", "HEAD")

    def check(self, *args, env=None):
        p = subprocess.run([sys.executable, SCRIPT, *args, "--workdir", self.work], cwd=self.dir, env=dict(ENV, **(env or {})),
                           capture_output=True, text=True, timeout=900)
        return p.returncode, p.stdout + p.stderr

    def close(self):
        shutil.rmtree(self.dir, ignore_errors=True)
        shutil.rmtree(self.work, ignore_errors=True)


class ShellRepoTest(unittest.TestCase):
    """A one-function shell library with shell tests: no toolchain needed."""

    LIB_FIXED = 'add() { echo $(( 10#$1 + 10#$2 )); }\n'
    TEST_FAILS_BEFORE = '. scripts/lib.sh\n[ "$(add 08 1)" = 9 ] || exit 1\n'

    def setUp(self):
        self.r = Repo()
        self.addCleanup(self.r.close)
        self.r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); }\n')
        self.r.write("scripts/tests/t_add.sh", '. scripts/lib.sh\n[ "$(add 1 2)" = 3 ] || exit 1\n')
        self.base = self.r.commit("base")
        self.r.sh("git", "tag", "v1.0.0")

    def fix(self, message="fix: accept leading zeros", lib=None, test=None):
        self.r.write("scripts/lib.sh", lib or self.LIB_FIXED)
        if test is not False:
            self.r.write("scripts/tests/t_plus.sh", test or self.TEST_FAILS_BEFORE)
        return self.r.commit(message)

    def run_range(self, *extra):
        return self.r.check("--range", f"{self.base}..HEAD", *extra)

    def test_fix_with_a_test_that_fails_on_the_parent_passes(self):
        self.fix()
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("script scripts/tests/t_plus.sh: FAILED", out)
        self.assertIn("script scripts/tests/t_plus.sh: PASSED", out)
        self.assertIn("RESULT: PASS (1 passed", out)

    def test_fix_without_a_test_fails(self):
        self.fix(test=False)
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("adds or changes no test", out)
        self.assertIn("RESULT: FAIL", out)

    def test_test_that_already_passes_on_the_parent_fails(self):
        self.fix(test='. scripts/lib.sh\n[ "$(add 1 2)" = 3 ] || exit 1\n')
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("already pass on the parent", out)

    def test_test_that_fails_on_the_fix_fails(self):
        self.fix(lib='add() { echo wrong; }\n')
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("do not all pass on the fix commit", out)

    def test_changed_existing_test_counts(self):
        self.r.write("scripts/lib.sh", self.LIB_FIXED)
        self.r.write("scripts/tests/t_add.sh", self.TEST_FAILS_BEFORE)
        self.r.commit("fix: accept leading zeros")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)

    def test_opt_out_is_allowed_without_code_and_listed_at_the_end(self):
        self.r.write("docs/notes.md", "fixed wording\n")
        self.r.write("README.md", "readme\n")
        sha = self.r.commit("fix: wording in the docs\n\nNo-Test-Reason: docs-only change")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("NO-TEST OPT-OUT", out)
        self.assertIn(f"NO-TEST OPT-OUT {sha} fix: wording in the docs -- Reason: docs-only change", out.splitlines()[-1])

    def test_opt_out_with_a_change_that_is_not_documentation_fails(self):
        for path in ("scripts/lib.sh", "src-tauri/src/main.rs", "frontend/src/a.ts", "worker/src/index.ts",
                     ".github/workflows/x.yml", "packaging/linux/build.sh", "frontend/package.json",
                     "frontend/package-lock.json", "frontend/vite.config.ts", "frontend/index.html", "website/index.html",
                     "e2e/lib/flow.py", ".cursor/skills/verify-sparkdown/scripts/verify.py", ".github/dependabot.yml",
                     "docs/release-ledger.tsv", "docs/x.png"):
            with self.subTest(path=path):
                self.r.write(path, "changed %s\n" % path)
                self.r.write("docs/notes.md", "and docs %s\n" % path)
                self.r.commit("fix: change %s\n\nNo-Test-Reason: says it is not code" % path)
                code, out = self.run_range()
                self.assertEqual(code, 1, out)
                self.assertIn("No-Test-Reason is allowed only when every changed path is a Markdown file", out)
                self.assertIn(path, out)
                self.r.sh("git", "reset", "-q", "--hard", self.base)

    def test_opt_out_is_allowed_for_every_documentation_path(self):
        for path in ("docs/a/b.md", "docs/notes.md", "README.md", "CHANGELOG.md", "frontend/NOTES.md",
                     "website/whats-new/index.html"):
            with self.subTest(path=path):
                self.r.write(path, "changed %s\n" % path)
                self.r.commit("fix: wording in %s\n\nNo-Test-Reason: documentation only" % path)
                code, out = self.run_range()
                self.assertEqual(code, 0, out)
                self.assertIn("NO-TEST OPT-OUT", out)
                self.r.sh("git", "reset", "-q", "--hard", self.base)

    def test_opt_out_for_a_markdown_path_with_a_space(self):
        self.r.write("docs/my notes.md", "changed wording\n")
        self.r.commit("fix: wording in docs\n\nNo-Test-Reason: documentation only")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("NO-TEST OPT-OUT", out)

    SUITE = "bash scripts/tests/t_add.sh"

    def test_a_chore_commit_that_changes_a_python_script_needs_a_failing_test(self):
        self.r.write("scripts/tool.py", "print(1)\n")
        self.r.commit("chore: tidy the tool")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("changes scripts/tool.py", out)
        self.assertIn("adds or changes no test", out)

    def test_a_chore_commit_with_a_test_that_fails_on_the_parent_passes(self):
        self.fix(message="chore: accept leading zeros")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("changes scripts/lib.sh", out)
        self.assertIn("fails on the parent, passes on the fix", out)

    def test_a_chore_commit_with_a_test_that_already_passes_fails(self):
        self.fix(message="chore: accept leading zeros", test='. scripts/lib.sh\n[ "$(add 1 2)" = 3 ] || exit 1\n')
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("already pass on the parent", out)

    def test_a_squash_commit_with_a_feat_title_is_checked_since_the_last_tag(self):
        # What main gets from a squashed pull request: one commit, the title as its subject.
        self.fix(message="feat(release): accept leading zeros (#12)", test=False)
        code, out = self.r.check("--since-last-tag")
        self.assertEqual(code, 1, out)
        self.assertIn("feat(release): accept leading zeros (#12)", out)
        self.assertIn("adds or changes no test", out)
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.fix(message="feat(release): accept leading zeros (#12)")
        code, out = self.r.check("--since-last-tag")
        self.assertEqual(code, 0, out)
        self.assertIn("RESULT: PASS (1 passed", out)

    def test_no_test_reason_cannot_hide_a_code_commit_under_another_label(self):
        self.r.write("scripts/tool.py", "print(1)\n")
        self.r.commit("chore: tidy\n\nNo-Test-Reason: just tidying")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("Needs a test: scripts/tool.py", out)

    def test_pull_request_is_checked_as_one_change_whatever_its_title(self):
        self.r.sh("git", "checkout", "-q", "-b", "topic")
        self.r.write("scripts/lib.sh", self.LIB_FIXED)
        self.r.commit("refactor: tidy")  # no test, and the suite is not run here: refused below
        code, out = self.r.check("--base-ref", "main", "--pr-title", "feat: accept leading zeros",
                                 "--suite-cmd", "exit 1")
        self.assertEqual(code, 1, out)
        self.assertIn("== pull request", out)
        self.assertIn("feat: accept leading zeros", out)

    def refactor(self, lib=None, tests=None, message="refactor: tidy add"):
        self.r.write("scripts/lib.sh", lib or 'add() { echo $(( $1 + $2 )); }  # tidy\n')
        for path, text in (tests or {}).items():
            self.r.write(path, text)
        return self.r.commit(message)

    def test_refactor_commit_is_exempt_when_the_suite_passes_on_both_sides(self):
        sha = self.refactor()
        code, out = self.run_range("--suite-cmd", self.SUITE)
        self.assertEqual(code, 0, out)
        self.assertIn("REFACTOR EXEMPT: no test required", out)
        self.assertIn("RESULT: PASS (0 passed, 0 failed, 0 without a verdict, 0 opted out, 1 refactor-exempt)", out)
        self.assertEqual(out.splitlines()[-1], f"REFACTOR EXEMPT {sha} refactor: tidy add -- the suite passes on the parent and on the commit")

    def test_refactor_exemption_with_the_default_suite(self):
        self.refactor(message="refactor(scripts)!: tidy add")
        code, out = self.run_range()  # scripts/tests/*.sh
        self.assertEqual(code, 0, out)
        self.assertIn("1 refactor-exempt", out)

    def test_refactor_that_changes_a_test_file_is_not_exempt(self):
        self.refactor(tests={"scripts/tests/t_add.sh": '. scripts/lib.sh\n[ "$(add 1 2)" = 3 ] || exit 1\n# edited\n'})
        code, out = self.run_range("--suite-cmd", self.SUITE)
        self.assertEqual(code, 1, out)
        self.assertIn("refactor exemption refused: the commit changes test files (scripts/tests/t_add.sh)", out)
        self.assertIn("already pass on the parent", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_refactor_with_a_test_that_fails_on_the_parent_goes_by_the_normal_rule(self):
        self.refactor(lib=self.LIB_FIXED, tests={"scripts/tests/t_plus.sh": self.TEST_FAILS_BEFORE})
        code, out = self.run_range("--suite-cmd", self.SUITE)
        self.assertEqual(code, 0, out)
        self.assertIn("refactor exemption refused", out)
        self.assertIn("fails on the parent, passes on the fix", out)
        self.assertNotIn("refactor-exempt", out)

    def test_refactor_is_not_exempt_when_the_suite_fails_on_the_commit(self):
        self.refactor(lib='add() { echo broken; }\n')
        code, out = self.run_range("--suite-cmd", self.SUITE)
        self.assertEqual(code, 1, out)
        self.assertIn("refactor exemption refused: the suite did not pass on the commit", out)
        self.assertIn("adds or changes no test", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_refactor_is_not_exempt_when_the_suite_fails_on_the_parent(self):
        self.r.write("scripts/lib.sh", 'add() { echo broken; }\n')
        broken = self.r.commit("chore: break add")           # not part of the range below
        self.refactor(lib=self.LIB_FIXED)
        code, out = self.r.check("--range", f"{broken}..HEAD", "--suite-cmd", self.SUITE)
        self.assertEqual(code, 1, out)
        self.assertIn("refactor exemption refused: the suite did not pass on the parent", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_refactor_exemption_does_not_cover_a_no_test_reason_or_a_fixes_test_trailer(self):
        self.refactor(message="refactor: tidy add\n\nNo-Test-Reason: refactor")
        code, out = self.run_range("--suite-cmd", self.SUITE)
        self.assertEqual(code, 1, out)
        self.assertIn("Needs a test: scripts/lib.sh", out)

    def test_other_labels_get_no_exemption(self):
        for label in ("chore", "feat", "perf", "docs", "style"):
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.refactor(message=label + ": tidy add")
                code, out = self.run_range("--suite-cmd", self.SUITE)
                self.assertEqual(code, 1, out)
                self.assertNotIn("REFACTOR", out)

    def test_symlink_named_markdown_is_code(self):
        os.makedirs(os.path.join(self.r.dir, "docs"), exist_ok=True)
        self.r.sh("ln", "-s", "../scripts/lib.sh", "docs/link.md")
        self.r.commit("chore: add a link")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("changes docs/link.md", out)
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        os.makedirs(os.path.join(self.r.dir, "docs"), exist_ok=True)
        self.r.sh("ln", "-s", "../scripts/lib.sh", "docs/link.md")
        self.r.commit("fix: add a link\n\nNo-Test-Reason: it is only a document")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("Needs a test: docs/link.md", out)

    def test_paths_with_control_characters_are_code(self):
        for name in ("docs/tab\there.md", "docs/new\nline.md"):
            with self.subTest(name=name):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.r.write(name, "x\n")
                self.r.commit("chore: a document")
                code, out = self.run_range()
                self.assertEqual(code, 1, out)
                self.assertIn("changes ", out)
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.r.write(name, "x\n")
                self.r.commit("fix: a document\n\nNo-Test-Reason: documentation only")
                code, out = self.run_range()
                self.assertEqual(code, 1, out)
                self.assertIn("Needs a test:", out)

    def test_changed_files_keeps_odd_paths_whole(self):
        names = ["docs/my notes.md", "docs/new\nline.md", 'docs/quo"te.md', "docs/caf\u00e9.md", "docs/back\\slash.md"]
        for n in names:
            self.r.write(n, "x\n")
        self.r.commit("docs: odd names")
        changes = cft.changed_files(self.r.dir, self.base, "HEAD")
        self.assertEqual(sorted(c.path for c in changes), sorted(names))
        self.assertEqual({c.status for c in changes}, {"A"})
        self.assertFalse(any(c.special for c in changes))

    def test_opt_out_on_an_older_commit_keeps_the_earlier_rule(self):
        sha = self.fix(message="fix: wording in a comment\n\nNo-Test-Reason: comment-only change", test=False)
        code, out = self.run_range("--run-failure-since", sha)
        self.assertEqual(code, 0, out)
        self.assertIn("NO-TEST OPT-OUT", out)

    NEEDS_A_TEST = ["src-tauri/src/a.rs", "frontend/src/a.ts", "worker/src/i.ts", "scripts/a.py", ".github/workflows/w.yml",
                    "packaging/linux/build.sh", "packaging/aur/PKGBUILD", "frontend/package.json", "frontend/package-lock.json",
                    "frontend/vite.config.ts", "frontend/index.html", "website/index.html", "website/download.js",
                    "e2e/lib/flow.py", ".cursor/skills/verify-sparkdown/scripts/verify.py", ".cursor/rules/x.mdc",
                    ".github/CODEOWNERS", ".github/dependabot.yml", "Cargo.toml", "package.json", "LICENSE",
                    "docs/x.tsv", "docs/sub/dir/y.png", "docs/release-ledger.tsv", "docs/x.png", "docs/a/b.txt", "docs/md", "docs/a.md.bak"]
    NO_CODE = ["docs/a.md", "docs/a/b.md", "docs/sub/dir/c.md", "README.md", "scripts/README.md", "CHANGELOG.md",
               "frontend/README.md", "website/whats-new/index.html", "website/whats-new/a/b.json"]

    def test_code_paths(self):
        self.assertEqual(cft.code_paths(self.NO_CODE + self.NEEDS_A_TEST), self.NEEDS_A_TEST)
        self.assertEqual(cft.code_paths(self.NO_CODE), [])
        self.assertEqual(cft.code_paths(["website/whats-newer/x.html", "website/whats-new", "docs", "mydocs/a.txt", "a.md.txt"]),
                         ["website/whats-newer/x.html", "website/whats-new", "docs", "mydocs/a.txt", "a.md.txt"])
        # Markdown outside docs/ still opts out; non-Markdown under docs/ does not.
        self.assertEqual(cft.code_paths(["e2e/README.md", "docs/release-ledger.tsv", "docs/x.png"]),
                         ["docs/release-ledger.tsv", "docs/x.png"])

    def test_script_test_that_crashes_on_the_parent_does_not_count(self):
        cases = {
            "scripts/tests/t_syntax.sh": 'if then\n',                       # syntax error
            "scripts/tests/t_missing.sh": 'no_such_command_here\nexit 1\n',  # command not found
            "scripts/tests/t_exit2.sh": 'exit 2\n',                         # exit status other than 1
            "scripts/tests/t_import.py": 'import no_such_module_here\n',    # ImportError
            "scripts/tests/t_errors.py": ('import unittest\nclass T(unittest.TestCase):\n    def test_x(self):\n'
                                          '        raise RuntimeError("boom")\nunittest.main()\n'),  # an error, not a failure
        }
        for path, text in cases.items():
            with self.subTest(path=path):
                self.r.write("scripts/lib.sh", self.LIB_FIXED)
                # Passes on the fix (the fix commit's version of the file is the one that runs on both).
                self.r.write(path, text)
                self.r.commit("fix: accept leading zeros")
                code, out = self.run_range()
                self.assertEqual(code, 1, out)
                self.r.sh("git", "reset", "-q", "--hard", self.base)

    def test_python_test_that_fails_an_assertion_counts(self):
        self.r.write("scripts/lib.sh", self.LIB_FIXED)
        self.r.write("scripts/tests/t_plus.py", (
            "import subprocess, unittest\nclass T(unittest.TestCase):\n    def test_leading_zero(self):\n"
            "        out = subprocess.run(['bash', '-c', '. scripts/lib.sh; add 08 1'], capture_output=True, text=True).stdout\n"
            "        self.assertEqual(out.strip(), '9')\nunittest.main()\n"))
        self.r.commit("fix: accept leading zeros")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("PASS  fails on the parent, passes on the fix", out)

    def test_opt_out_needs_a_reason(self):
        self.fix(message="fix: x\n\nNo-Test-Reason:", test=False)
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("no text", out)

    def test_commits_that_change_no_code_path_are_not_checked(self):
        for path in ("docs/a.md", "docs/my notes.md", "scripts/README.md", "CHANGELOG.md", "website/whats-new/0.5.0.html",
                     "website/whats-new/notes.md"):
            self.r.write(path, "x\n")
            self.r.commit("chore: change " + path)
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("no commits to check", out)

    def test_a_chore_commit_without_a_test_fails_for_every_path_that_was_not_guarded_before(self):
        paths = [p for p in ClassifyTest.CODE_PATHS if not p.startswith('src-tauri/tests/')]  # a test-only path is exempt
        for path in paths:
            self.r.write(path, "x\n")
            self.r.commit("chore: change " + path)
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn(f"RESULT: FAIL (0 passed, {len(paths)} failed", out)
        self.assertEqual(out.count("adds or changes no test"), len(paths), out)
        for path in paths:
            self.assertIn("chore: change " + path, out)

    def test_commit_flag_checks_an_unlabelled_commit(self):
        sha = self.fix(message="Leading zeros are accepted now", test=False)
        code, out = self.r.check("--commit", sha)
        self.assertEqual(code, 1, out)
        self.assertIn("named with --commit", out)
        code, out = self.run_range()
        self.assertEqual(code, 1, out)  # by range it is checked too: it changes scripts/lib.sh
        self.assertIn("changes scripts/lib.sh", out)

    def test_fixes_test_trailer_marks_a_fix_and_names_the_test(self):
        self.fix(message="Leading zeros are accepted\n\nFixes-Test: t_plus.sh")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("has a Fixes-Test trailer", out)
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.fix(message="Leading zeros are accepted\n\nFixes-Test: something_else")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("not among the tests that fail on the parent", out)

    def test_since_last_tag(self):
        self.fix()
        code, out = self.r.check("--since-last-tag")
        self.assertEqual(code, 0, out)
        self.assertIn("v1.0.0..HEAD", out)
        self.assertIn("1 commit(s) to check", out)

    def test_pull_request_with_a_fix_title_is_checked_as_one_change(self):
        self.r.sh("git", "checkout", "-q", "-b", "topic")
        self.r.write("scripts/lib.sh", self.LIB_FIXED)
        self.r.commit("work in progress")
        code, out = self.r.check("--base-ref", "main", "--pr-title", "fix: accept leading zeros")
        self.assertEqual(code, 1, out)
        self.assertIn("pull request", out)
        self.assertIn("adds or changes no test", out)
        # Each commit is checked by what it changes, so the work and its test go in one commit.
        self.r.sh("git", "reset", "-q", "--hard", "main")
        self.r.write("scripts/lib.sh", self.LIB_FIXED)
        self.r.write("scripts/tests/t_plus.sh", self.TEST_FAILS_BEFORE)
        self.r.commit("work with its test")
        code, out = self.r.check("--base-ref", "main", "--pr-title", "fix: accept leading zeros")
        self.assertEqual(code, 0, out)
        code, out = self.r.check("--base-ref", "main", "--pr-title", "Handle a plus sign")
        self.assertEqual(code, 0, out)
        self.assertIn("== pull request", out)  # the whole change touches scripts/, whatever the title says

    def test_repository_checkout_is_left_alone(self):
        self.fix()
        head = self.r.sh("git", "rev-parse", "HEAD")
        self.run_range()
        self.assertEqual(self.r.sh("git", "rev-parse", "HEAD"), head)
        self.assertEqual(self.r.sh("git", "status", "--porcelain"), "")
        self.assertEqual(self.r.sh("git", "worktree", "list").count("\n"), 0)
        self.assertEqual(os.listdir(self.r.work), [])


class TestOnlyPathsTest(unittest.TestCase):
    """Which changed paths keep a commit from being test-only."""

    @staticmethod
    def blockers(*paths):
        return {p: w for p, w in cft.test_only_blockers([cft.Change(x) for x in paths])}

    def test_test_files_are_test_only(self):
        for path in ("scripts/tests/t_add.sh", "scripts/tests/other_test.py", "frontend/src/a.test.ts", "frontend/src/ui/a.spec.ts",
                     "src-tauri/tests/cli_flags.rs", "src-tauri/tests/sub/x.rs"):
            self.assertEqual(self.blockers(path), {}, path)

    def test_test_files_the_default_suite_does_not_run_are_not_test_only(self):
        for path in ("worker/src/index.test.ts", "e2e/open-file.spec.ts", "website/a.test.ts", "tools/x_test.py", "scripts/x_test.py"):
            self.assertEqual(self.blockers(path), {path: "not a test file"}, path)

    def test_fixtures_and_helpers_the_gate_uses_are_excluded(self):
        got = self.blockers("scripts/tests/fixtures/gate-pass/run.json", "scripts/tests/fixtures/ci-rerun/a/jobs.json",
                            "scripts/tests/helper.py", "scripts/tests/data.json", "scripts/tests/sub/a.sh",
                            "frontend/src/__fixtures__/a.test.ts", "frontend/src/helpers/a.test.ts", "src-tauri/tests/common/mod.rs",
                            "frontend/src/setup.ts", "src-tauri/tests/data.json")
        self.assertEqual(len(got), 10, got)
        self.assertIn("fixture or helper", got["scripts/tests/fixtures/gate-pass/run.json"])
        self.assertIn("fixture or helper", got["scripts/tests/helper.py"])
        self.assertIn("fixture or helper", got["scripts/tests/sub/a.sh"])

    def test_tests_of_the_gates_own_scripts_are_excluded(self):
        for name in ("check-fix-tests.sh", "check_fix_tests_test.py", "rules.sh", "rules_test.py", "ledger.sh", "ledger_test.py"):
            self.assertIn("gate's own scripts", self.blockers("scripts/tests/" + name)["scripts/tests/" + name], name)

    def test_other_files_symlinks_and_odd_paths_are_not_test_only(self):
        self.assertEqual(self.blockers("scripts/lib.sh", "frontend/src/a.ts", "frontend/src/a.test.tsx")["scripts/lib.sh"], "not a test file")
        self.assertEqual(len(self.blockers("frontend/src/a.ts", "frontend/src/a.test.tsx")), 2)
        got = cft.test_only_blockers([cft.Change("scripts/tests/link_test.py", "A", True), cft.Change("scripts/tests/a\nb.sh")])
        self.assertEqual(len(got), 2, got)
        self.assertIn("symlink", got[0][1])


class TestOnlyExemptionTest(unittest.TestCase):
    """A commit that changes only test files is exempt when the suite passes on it; a fixture or helper the gate
    uses, another kind of file, or a failing suite takes the exemption away."""

    SUITE = "bash scripts/tests/t_add.sh"
    PASSING = '. scripts/lib.sh\n[ "$(add 2 2)" = 4 ] || exit 1\n'

    def setUp(self):
        self.r = Repo()
        self.addCleanup(self.r.close)
        self.r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); }\n')
        self.r.write("scripts/tests/t_add.sh", '. scripts/lib.sh\n[ "$(add 1 2)" = 3 ] || exit 1\n')
        self.base = self.r.commit("base")

    def commit_files(self, files, message="test: more cases for add"):
        for path, text in files.items():
            self.r.write(path, text)
        return self.r.commit(message)

    def run_range(self, *extra):
        return self.r.check("--range", f"{self.base}..HEAD", *extra)

    def test_a_commit_that_changes_only_test_files_is_exempt_when_the_suite_passes(self):
        sha = self.commit_files({"scripts/tests/t_more.sh": self.PASSING})
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("TEST-ONLY EXEMPT: no failing test required", out)
        self.assertIn("suite on the commit", out)
        self.assertIn("RESULT: PASS (0 passed, 0 failed, 0 without a verdict, 0 opted out, 1 test-only-exempt)", out)
        self.assertEqual(out.splitlines()[-1], f"TEST-ONLY EXEMPT {sha} test: more cases for add -- only test files changed and the suite passes on the commit")

    def test_any_label_but_fix_gets_the_exemption_with_a_suite_command(self):
        for label in ("test", "chore", "ci", "refactor"):
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.commit_files({"scripts/tests/t_more.sh": self.PASSING}, message=label + ": more cases for add")
                code, out = self.run_range("--suite-cmd", self.SUITE)
                self.assertEqual(code, 0, out)
                self.assertIn("1 test-only-exempt", out)

    def test_a_fix_commit_with_only_a_passing_test_is_not_exempt(self):
        self.commit_files({"scripts/tests/t_more.sh": self.PASSING}, message="fix: more cases for add")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("already pass on the parent", out)
        self.assertNotIn("TEST-ONLY", out)

    def assert_refused(self, files, reason, message="test: more cases for add"):
        self.commit_files(files, message)
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("test-only exemption refused: " + reason, out)
        self.assertIn("already pass on the parent", out)
        self.assertNotIn("TEST-ONLY EXEMPT", out)
        self.assertNotIn("test-only-exempt", out)

    def test_rejected_when_a_gate_fixture_changed(self):
        self.assert_refused({"scripts/tests/t_more.sh": self.PASSING, "scripts/tests/fixtures/gate-pass/run.json": "{}\n"},
                            "scripts/tests/fixtures/gate-pass/run.json is a fixture or helper")

    def test_rejected_when_a_helper_changed(self):
        self.assert_refused({"scripts/tests/t_more.sh": self.PASSING, "scripts/tests/helper.py": "X = 1\n"},
                            "scripts/tests/helper.py is a fixture or helper the gate uses")

    def test_rejected_when_a_test_of_the_gates_own_scripts_changed(self):
        self.assert_refused({"scripts/tests/rules_test.py": "import unittest\n"},
                            "scripts/tests/rules_test.py is a test of the gate's own scripts")

    def test_rejected_when_a_source_file_changed_too(self):
        self.assert_refused({"scripts/tests/t_more.sh": self.PASSING, "scripts/lib.sh": 'add() { echo $(( $1 + $2 )); } # tidy\n'},
                            "scripts/lib.sh is not a test file")

    def test_rejected_when_a_test_file_is_a_symlink(self):
        os.symlink("t_add.sh", os.path.join(self.r.dir, "scripts", "tests", "t_link.sh"))
        self.assert_refused({"scripts/tests/t_more.sh": self.PASSING},
                            "scripts/tests/t_link.sh is a symlink, a submodule or a path with a control character")

    def test_rejected_when_the_suite_fails_on_the_commit(self):
        self.commit_files({"scripts/tests/t_bad.sh": "exit 1\n"})
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("test-only exemption refused: the suite did not pass on the commit", out)
        self.assertIn("do not all pass on the fix commit", out)
        self.assertNotIn("TEST-ONLY EXEMPT", out)

    def test_rejected_when_the_suite_command_fails(self):
        self.commit_files({"scripts/tests/t_more.sh": self.PASSING})
        code, out = self.run_range("--suite-cmd", "exit 1")
        self.assertEqual(code, 1, out)
        self.assertIn("test-only exemption refused: the suite did not pass on the commit", out)

    def test_no_test_reason_does_not_cover_a_test_only_commit(self):
        self.commit_files({"scripts/tests/t_more.sh": self.PASSING}, message="test: more cases\n\nNo-Test-Reason: only tests")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("Needs a test: scripts/tests/t_more.sh", out)

    def test_a_test_that_fails_on_the_parent_goes_by_the_normal_rule(self):
        # A commit that adds a failing-on-the-parent test and the code for it is not test-only; it passes as before.
        self.r.write("scripts/lib.sh", 'add() { echo $(( 10#$1 + 10#$2 )); }\n')
        self.r.write("scripts/tests/t_plus.sh", '. scripts/lib.sh\n[ "$(add 08 1)" = 9 ] || exit 1\n')
        self.r.commit("fix: accept leading zeros")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertNotIn("TEST-ONLY", out)

    LIB = "src-tauri/src/lib.rs"

    @staticmethod
    def rs(cond="test", prod="a + b", body="assert_eq!(add(1, 2), 3);", extra=""):
        return ("pub fn add(a: i32, b: i32) -> i32 { %s }\n\n#[cfg(%s)]\nmod tests {\n    use super::*;%s\n\n"
                "    #[test]\n    fn adds() { %s }\n}\n" % (prod, cond, extra, body))

    def rs_commit(self, text, message="test: more cases for add", extra_files=None, base_text=None, path=None):
        path = path or self.LIB
        self.r.write(path, base_text if base_text is not None else self.rs())
        self.r.write("scripts/tests/t_keep.sh", "exit 0\n")
        base = self.r.commit("base with a Rust file")
        self.r.write(path, text)
        for p, t in (extra_files or {}).items():
            self.r.write(p, t)
        self.r.commit(message)
        return self.r.check("--range", f"{base}..HEAD")

    def assert_rs_exempt(self, text, **kw):
        code, out = self.rs_commit(text, **kw)
        self.assertEqual(code, 0, out)
        self.assertIn("test-only: these .rs files change only inside test-only cfg modules: " + kw.get("path", self.LIB), out)
        self.assertIn("TEST-ONLY EXEMPT: no failing test required", out)
        self.assertIn("1 test-only-exempt", out)

    def assert_rs_refused(self, text, **kw):
        code, out = self.rs_commit(text, **kw)
        self.assertEqual(code, 1, out)
        self.assertIn("test-only exemption refused: " + kw.get("path", self.LIB) + " is not a test file", out)
        self.assertNotIn("TEST-ONLY EXEMPT", out)
        self.assertNotIn("test-only-exempt", out)

    def test_a_change_only_inside_a_cfg_test_module_is_test_only(self):
        self.assert_rs_exempt(self.rs(body="assert_eq!(add(2, 2), 4);"))

    def test_a_change_only_inside_a_cfg_all_test_module_is_test_only(self):
        self.assert_rs_exempt(self.rs("all(test, unix)", body="assert_eq!(add(2, 2), 4);"),
                              base_text=self.rs("all(test, unix)"))

    def test_an_added_use_line_inside_the_test_module_is_test_only(self):
        self.assert_rs_exempt(self.rs(extra="\n    use std::fs;"))

    def test_a_removed_use_line_inside_the_test_module_is_test_only(self):
        self.assert_rs_exempt(self.rs(), base_text=self.rs(extra="\n    use std::fs;"))

    def test_a_change_outside_the_test_module_goes_by_the_normal_rule(self):
        self.assert_rs_refused(self.rs(prod="b + a"))

    def test_one_hunk_inside_and_one_outside_go_by_the_normal_rule(self):
        self.assert_rs_refused(self.rs(prod="b + a", body="assert_eq!(add(2, 2), 4);"))

    def test_a_module_under_cfg_any_test_is_not_test_code(self):
        self.assert_rs_refused(self.rs("any(test, unix)", body="assert_eq!(add(2, 2), 4);"), base_text=self.rs("any(test, unix)"))

    def test_a_module_under_cfg_not_test_is_not_test_code(self):
        self.assert_rs_refused(self.rs("not(test)", body="assert_eq!(add(2, 2), 4);"), base_text=self.rs("not(test)"))

    def test_changing_the_cfg_of_the_module_goes_by_the_normal_rule(self):
        self.assert_rs_refused(self.rs("not(test)"))

    def test_a_test_module_change_and_a_source_file_go_by_the_normal_rule(self):
        code, out = self.rs_commit(self.rs(body="assert_eq!(add(2, 2), 4);"),
                                   extra_files={"scripts/lib.sh": 'add() { echo $(( $1 + $2 )); } # tidy\n'})
        self.assertEqual(code, 1, out)
        self.assertIn("test-only exemption refused: scripts/lib.sh is not a test file", out)
        self.assertNotIn("TEST-ONLY EXEMPT", out)

    def test_a_helper_module_file_goes_by_the_normal_rule(self):
        code, out = self.rs_commit(self.rs(body="assert_eq!(add(2, 2), 4);"), path="src-tauri/src/helpers/lib.rs")
        self.assertEqual(code, 1, out)
        self.assertIn("test-only exemption refused: src-tauri/src/helpers/lib.rs is a fixture or helper", out)
        self.assertNotIn("TEST-ONLY EXEMPT", out)

    def test_a_fix_commit_that_changes_only_a_test_module_is_not_exempt(self):
        code, out = self.rs_commit(self.rs(body="assert_eq!(add(2, 2), 4);"), message="fix: more cases for add")
        self.assertEqual(code, 1, out)
        self.assertNotIn("TEST-ONLY", out)

    def test_a_new_rust_file_is_not_a_test_file(self):
        self.r.write("src-tauri/src/more.rs", self.rs())
        self.r.commit("test: a file with a test module")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("test-only exemption refused: src-tauri/src/more.rs is not a test file", out)
        self.assertNotIn("TEST-ONLY EXEMPT", out)


class PushRangeTest(unittest.TestCase):
    """--push-before: the range of a push event, with the fallbacks for a new branch and a force-push."""

    def setUp(self):
        self.r = Repo()
        self.addCleanup(self.r.close)
        self.r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); }\n')
        self.r.write("scripts/tests/t_add.sh", '. scripts/lib.sh\n[ "$(add 1 2)" = 3 ] || exit 1\n')
        self.base = self.r.commit("base")
        self.r.sh("git", "tag", "v1.0.0")
        # A squash commit with a feat: title and no test, then a documentation commit on top.
        self.r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); } # more\n')
        self.bad = self.r.commit("feat(release): tidy add (#9)")
        self.r.write("docs/note.md", "note\n")
        self.after = self.r.commit("docs: note")

    def push(self, before, after=None):
        return self.r.check("--push-before", before, "--head", after or self.after)

    def test_the_range_is_before_to_after(self):
        code, out = self.push(self.bad)
        self.assertEqual(code, 0, out)
        self.assertIn(f"range {self.bad}..", out)
        self.assertIn("RESULT: PASS (no commits to check)", out)
        code, out = self.push(self.base)
        self.assertEqual(code, 1, out)
        self.assertIn("feat(release): tidy add (#9)", out)
        self.assertIn("adds or changes no test", out)

    def test_a_zero_before_checks_everything_since_the_last_tag(self):
        code, out = self.push("0" * 40)
        self.assertEqual(code, 1, out)
        self.assertIn("push range: the before sha is zero (a new branch); checking everything since the last tag v1.0.0", out)
        self.assertIn("feat(release): tidy add (#9)", out)

    def test_a_before_that_is_not_in_the_clone_checks_everything_since_the_last_tag(self):
        code, out = self.push("1234567890abcdef1234567890abcdef12345678")
        self.assertEqual(code, 1, out)
        self.assertIn("is not in this clone; checking everything since the last tag v1.0.0", out)

    def test_a_force_push_before_that_is_not_an_ancestor_checks_everything_since_the_last_tag(self):
        self.r.sh("git", "checkout", "-q", "-b", "other", self.base)
        self.r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); } # other\n')
        self.r.commit("feat: other change")
        self.r.write("docs/other.md", "other\n")
        head = self.r.commit("docs: other note")
        code, out = self.push(self.after, head)   # the old tip (self.after) is not an ancestor of the new one
        self.assertEqual(code, 1, out)
        self.assertIn("(a force-push); checking everything since the last tag v1.0.0", out)
        self.assertIn("feat: other change", out)

    def test_the_release_gate_command_sees_what_the_push_check_failed(self):
        code, push_out = self.push(self.base)
        self.assertEqual(code, 1, push_out)
        code, gate_out = self.r.check("--since-last-tag", "--head", self.after)
        self.assertEqual(code, 1, gate_out)
        for out in (push_out, gate_out):
            self.assertIn("feat(release): tidy add (#9)", out)
            self.assertIn("RESULT: FAIL", out)

    def test_plan_accepts_a_push_range(self):
        code, out = self.r.check("--push-before", self.base, "--head", self.after, "--plan")
        self.assertEqual(code, 0, out)
        self.assertIn("feat(release): tidy add (#9)", out)


class TestListTest(unittest.TestCase):
    OUT = ("   Running unittests src/lib.rs (target/debug/deps/tiny-abc)\nadds: test\n\n1 test, 0 benchmarks\n"
           "   Doc-tests tiny\nsrc/lib.rs - add (line 4): test\n\n1 test, 0 benchmarks\n")

    def listing(self, cargo_output):
        """Runner.list_tests on a checkout whose cargo gives the output above."""
        runner = object.__new__(cft.Runner)
        runner.wt = tempfile.mkdtemp(prefix="fixtest-list-")
        self.addCleanup(shutil.rmtree, runner.wt, True)
        os.makedirs(os.path.join(runner.wt, "src-tauri"))
        open(os.path.join(runner.wt, "src-tauri", "Cargo.toml"), "w").close()
        runner.run = lambda argv, cwd, env=None: (0, "" if "--ignored" in argv else cargo_output, "log")
        return runner.list_tests()

    def test_a_doctest_that_moved_is_not_a_removed_test(self):
        before, after = self.listing(self.OUT), self.listing(self.OUT.replace("(line 4)", "(line 6)"))
        self.assertEqual(cft.removed_tests(before, after), [])
        self.assertEqual(cft.removed_tests(after, before), [])

    def test_a_listed_test_that_is_gone_is_removed(self):
        gone = self.OUT.replace("adds: test\n", "")
        self.assertEqual([n for _, n in cft.removed_tests(self.listing(self.OUT), self.listing(gone))], ["unittests src/lib.rs: adds"])

    def test_doctest_line_numbers_do_not_count(self):
        out = ("   Running unittests src/lib.rs (target/debug/deps/tiny-abc)\nadds: test\ntests::adds_more: test\n\n2 tests, 0 benchmarks\n"
               "   Doc-tests tiny\nsrc/lib.rs - add (line 4): test\nsrc/lib.rs - add (line 9): test\nsrc/lib.rs - sub (line 20): test\n")
        moved = out.replace("(line 4)", "(line 6)").replace("(line 9)", "(line 11)").replace("(line 20)", "(line 22)")
        before, after = cft.parse_cargo_list(out), cft.parse_cargo_list(moved)
        self.assertEqual(before, after)
        self.assertEqual(before[("rust", "tiny: src/lib.rs - add")], 2)
        self.assertEqual(cft.removed_tests(before, after), [])

    def test_a_removed_test_is_found_also_when_its_name_is_listed_twice(self):
        before = cft.parse_cargo_list("   Doc-tests tiny\nsrc/lib.rs - add (line 4): test\nsrc/lib.rs - add (line 9): test\n"
                                      "   Running unittests src/lib.rs (x)\nadds: test\n")
        after = cft.parse_cargo_list("   Doc-tests tiny\nsrc/lib.rs - add (line 4): test\n   Running unittests src/lib.rs (x)\nadds: test\n")
        self.assertEqual(cft.removed_tests(before, after), [("rust", "tiny: src/lib.rs - add")])
        self.assertEqual(cft.removed_tests(after, before), [])
        gone = cft.parse_cargo_list("   Running unittests src/lib.rs (x)\n")
        self.assertEqual(cft.removed_tests(after, gone), [("rust", "tiny: src/lib.rs - add"), ("rust", "unittests src/lib.rs: adds")])


class DependencyBumpTest(unittest.TestCase):
    """A dependency bump (lockfiles, and manifests that differ only in versions) goes through the refactor exemption
    whatever its subject says; anything else in a manifest needs a test."""

    PKG = ('{"name": "pkg", "version": "1.0.0", "scripts": {"test": "vitest"},\n'
           ' "dependencies": {"left-pad": "^1.0.0"}, "devDependencies": {"vitest": "~1.2.3"}}\n')
    TOML = ('[package]\nname = "demo"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\nserde = "1.0.100"\n'
            'tokio = { version = "1.2", features = ["rt"] }\n\n[dev-dependencies]\ntempfile = "3.1"\n')
    SUITE = "exit 0"
    NPM_A = {'lockfileVersion': 3, 'packages': {'': {'name': 'pkg', 'version': '1.0.0', 'dependencies': {'left-pad': '^1.0.0'}}, 'node_modules/left-pad': {'version': '1.0.0', 'resolved': 'https://registry.npmjs.org/left-pad/-/left-pad-1.0.0.tgz', 'integrity': 'sha512-aaa', 'license': 'MIT'}}}
    NPM_B = {'lockfileVersion': 3, 'packages': {'': {'name': 'pkg', 'version': '1.0.0', 'dependencies': {'left-pad': '^1.0.0'}}, 'node_modules/left-pad': {'version': '1.1.0', 'resolved': 'https://registry.npmjs.org/left-pad/-/left-pad-1.1.0.tgz', 'integrity': 'sha512-bbb', 'license': 'MIT'}}}
    CARGO_A = 'version = 3\n\n[[package]]\nname = "demo"\nversion = "0.1.0"\ndependencies = ["serde"]\n\n[[package]]\nname = "serde"\nversion = "1.0.100"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "aaa"\n'
    CARGO_B = 'version = 3\n\n[[package]]\nname = "demo"\nversion = "0.1.0"\ndependencies = ["serde"]\n\n[[package]]\nname = "serde"\nversion = "1.0.200"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "bbb"\n'

    def setUp(self):
        self.r = Repo()
        self.addCleanup(self.r.close)
        self.r.write("pkg/package.json", self.PKG)
        self.r.write("pkg/package-lock.json", json.dumps(self.NPM_A) + "\n")
        self.r.write("crate/Cargo.toml", self.TOML)
        self.r.write("crate/Cargo.lock", self.CARGO_A)
        self.r.write("crate/src/lib.rs", "pub fn f() {}\n")
        self.base = self.r.commit("base")

    def run_range(self, *extra, suite=None):
        return self.r.check("--range", f"{self.base}..HEAD", "--suite-cmd", suite or self.SUITE, *extra)

    def bump(self, message="chore(deps): bump dependencies", pkg=None, toml=None, lock=True, extra=None):
        if pkg:
            self.r.write("pkg/package.json", pkg)
        if toml:
            self.r.write("crate/Cargo.toml", toml)
        if lock:
            self.r.write("pkg/package-lock.json", json.dumps(self.NPM_B) + "\n")
            self.r.write("crate/Cargo.lock", self.CARGO_B)
        for path, text in (extra or {}).items():
            self.r.write(path, text)
        return self.r.commit(message)

    def assert_exempt(self, out):
        self.assertIn("REFACTOR EXEMPT: no test required", out)
        self.assertIn("dependency bump: running the full suite", out)
        self.assertIn("1 refactor-exempt", out)

    def test_pure_version_bumps_and_lockfiles_pass_through_the_refactor_exemption(self):
        sha = self.bump(pkg=self.PKG.replace("^1.0.0", "^1.4.0").replace("~1.2.3", "~1.3.0").replace('"1.0.0"', '"1.0.1"'),
                        toml=self.TOML.replace("1.0.100", "1.0.200").replace('version = "1.2"', 'version = "1.3"').replace("3.1", "3.2"))
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out)
        self.assertEqual(out.splitlines()[-1], f"REFACTOR EXEMPT {sha} chore(deps): bump dependencies -- the suite passes on the parent and on the commit")

    def test_a_lockfile_only_commit_is_a_dependency_bump(self):
        self.bump()
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out)

    def test_any_subject_but_a_trailer_gets_the_dependency_bump_path(self):
        for message in ("build(deps): bump serde", "fix(deps): bump left-pad", "Bump the lockfile", "feat: newer serde"):
            with self.subTest(message):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.bump(message, toml=self.TOML.replace("1.0.100", "1.0.200"))
                code, out = self.run_range()
                self.assertEqual(code, 0, out)
                self.assertIn("1 refactor-exempt", out)
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.bump("fix(deps): bump left-pad\n\nFixes-Test: whatever")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertNotIn("dependency bump", out)

    def assert_needs_a_test(self, **kw):
        self.bump(**kw)
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("adds or changes no test", out)
        self.assertNotIn("REFACTOR EXEMPT", out)
        return out

    def test_a_manifest_change_that_is_more_than_a_version_needs_a_test(self):
        for label, kw in (
            ("a new dependency", {"pkg": self.PKG.replace('"left-pad": "^1.0.0"', '"left-pad": "^1.0.0", "evil": "^1.0.0"')}),
            ("a script", {"pkg": self.PKG.replace('"vitest"}', '"vitest run --coverage"}')}),
            ("a version turned into a git source", {"pkg": self.PKG.replace('"^1.0.0"', '"git+https://example.com/x.git"')}),
            ("a package name", {"pkg": self.PKG.replace('"name": "pkg"', '"name": "other"')}),
            ("a Cargo feature", {"toml": self.TOML.replace('["rt"]', '["rt", "fs"]')}),
            ("a Cargo dependency removed", {"toml": self.TOML.replace('tempfile = "3.1"\n', "")}),
            ("a Cargo path source", {"toml": self.TOML.replace('serde = "1.0.100"', 'serde = { path = "../serde" }')}),
            ("a Cargo edition", {"toml": self.TOML.replace("2021", "2024")}),
            ("an unreadable manifest", {"pkg": "{not json"}),
        ):
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.assert_needs_a_test(**kw)

    def test_a_bump_that_touches_anything_else_needs_a_test(self):
        self.assert_needs_a_test(toml=self.TOML.replace("1.0.100", "1.0.200"), extra={"crate/src/lib.rs": "pub fn f() {} // x\n"})
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.assert_needs_a_test(extra={"pkg/new-package.json": "{}\n"})

    def test_a_bump_is_refused_when_the_suite_fails(self):
        self.bump()
        code, out = self.run_range(suite="exit 1")
        self.assertEqual(code, 1, out)
        self.assertIn("refactor exemption refused: the suite did not pass on the parent", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_a_bump_is_refused_when_a_test_file_changed(self):
        self.bump(extra={"scripts/tests/t_new.sh": "exit 0\n"})
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_masked_manifests_differ_only_in_versions(self):
        m = cft.mask_versions
        self.assertEqual(m("package.json", self.PKG), m("package.json", self.PKG.replace("^1.0.0", ">=2 <3").replace('"1.0.0"', '"3.0.0-beta.1"')))
        self.assertNotEqual(m("package.json", self.PKG), m("package.json", self.PKG.replace("^1.0.0", "file:../x")))
        self.assertEqual(m("Cargo.toml", self.TOML), m("Cargo.toml", self.TOML.replace("1.0.100", "=1.0.101").replace("0.1.0", "0.2.0")))
        self.assertNotEqual(m("Cargo.toml", self.TOML), m("Cargo.toml", self.TOML.replace("1.0.100", "git")))
        self.assertIsNone(m("Cargo.toml", "[x"))
        self.assertIsNone(m("package.json", "[1]"))

    def test_the_plan_installs_the_tools_for_a_bump(self):
        self.r.write("frontend/package.json", self.PKG)
        self.r.write("frontend/package-lock.json", json.dumps(self.NPM_A) + "\n")
        self.base = self.r.commit("base 2")
        self.r.write("frontend/package.json", self.PKG.replace("^1.0.0", "^1.1.0"))
        self.r.write("frontend/package-lock.json", json.dumps(self.NPM_B) + "\n")
        self.r.commit("chore(deps): bump left-pad")
        out_file = os.path.join(self.r.work, "gha-output")
        code, out = self.r.check("--range", f"{self.base}..HEAD", "--plan", env={"GITHUB_OUTPUT": out_file})
        self.assertEqual(code, 0, out)
        with open(out_file) as f:
            self.assertIn("node_dirs=frontend", f.read())


class BumpInstallTest(unittest.TestCase):
    """A change to an npm lockfile is tested against what the lockfile installs: npm ci in the worktree on the parent
    and on the commit, not the node_modules of the checkout. npm and npx are small scripts here: npm ci writes
    node_modules/.installed-from (the checksum of the lockfile it read), and vitest run fails when that does not
    match the lockfile next to it."""

    FAKE_NPM = """#!/bin/sh
echo "npm $* in $PWD" >> "$FAKE_LOG"
[ "$1" = ci ] || exit 2
[ -f package-lock.json ] || { echo "npm ci: no package-lock.json" >&2; exit 1; }
if [ -n "$FAKE_NPM_FAILS_ON" ] && grep -q "$FAKE_NPM_FAILS_ON" package-lock.json; then echo "npm ci: cannot install" >&2; exit 1; fi
rm -rf node_modules
mkdir node_modules
[ -z "$FAKE_NPM_PARTIAL" ] || { echo partial > node_modules/leftover; exit 1; }
cksum < package-lock.json > node_modules/.installed-from
"""
    FAKE_NPX = """#!/bin/sh
echo "npx $* in $PWD" >> "$FAKE_LOG"
[ "$3" = run ] || exit 0
[ "$(cat node_modules/.installed-from)" = "$(cksum < package-lock.json)" ] || { echo "node_modules do not match package-lock.json"; exit 1; }
"""
    PKG = '{"name": "tiny-frontend", "private": true, "version": "0.0.1", "dependencies": {"left-pad": "^1.0.0"}}\n'

    def setUp(self):
        self.r = Repo()
        self.addCleanup(self.r.close)
        self.bin = tempfile.mkdtemp(prefix="fixtest-unit-bin-")
        self.addCleanup(shutil.rmtree, self.bin, True)
        for name, text in (("npm", self.FAKE_NPM), ("npx", self.FAKE_NPX)):
            path = os.path.join(self.bin, name)
            with open(path, "w") as f:
                f.write(text)
            os.chmod(path, 0o755)
        self.log = os.path.join(self.r.work, "fake-tools.log")
        self.r.write(".gitignore", "node_modules\n")
        self.r.write("scripts/tests/ok.sh", "exit 0\n")
        self.r.write("frontend/package.json", self.PKG)
        self.r.write("frontend/package-lock.json", json.dumps(DependencyBumpTest.NPM_A) + "\n")
        # The checkout's own node_modules, as an earlier npm ci in it left them: they match the lockfile of the base.
        self.host = os.path.join(self.r.dir, "frontend", "node_modules")
        os.makedirs(self.host)
        with open(os.path.join(self.host, ".installed-from"), "w") as f:
            f.write(subprocess.run("cksum < frontend/package-lock.json", shell=True, cwd=self.r.dir, capture_output=True, text=True).stdout)
        self.base = self.r.commit("base")

    def tool_env(self, **extra):
        return dict({"PATH": self.bin + os.pathsep + os.environ["PATH"], "FAKE_LOG": self.log}, **extra)

    def calls(self, prefix):
        if not os.path.exists(self.log):
            return []
        with open(self.log) as f:
            return [line.strip() for line in f if line.startswith(prefix)]

    def bump(self, message="chore(deps): bump left-pad", manifest=None):
        if manifest:
            self.r.write("frontend/package.json", manifest)
        else:
            self.r.write("frontend/package-lock.json", json.dumps(DependencyBumpTest.NPM_B) + "\n")
        return self.r.commit(message)

    def run_range(self, **env):
        return self.r.check("--range", f"{self.base}..HEAD", env=self.tool_env(**env))

    def test_a_lockfile_bump_installs_from_its_own_lockfile_on_both_sides(self):
        sha = self.bump()
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn(f"suite on the parent {self.base[:9]}: PASSED (2 step(s))", out)
        self.assertIn(f"suite on the commit {sha[:9]}: PASSED (2 step(s))", out)
        self.assertIn("1 refactor-exempt", out)
        installs = self.calls("npm ci")
        self.assertEqual(len(installs), 2, installs)
        for line in installs:
            self.assertTrue(line.endswith(os.path.join("wt", "frontend")), line)
            self.assertNotIn(self.r.dir, line)
            self.assertIn("--ignore-scripts", line.split(), line)

    def test_the_install_does_not_run_the_install_scripts_of_the_packages(self):
        self.bump()
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        installs = self.calls("npm ci")
        self.assertEqual(len(installs), 2, installs)
        for line in installs:
            self.assertEqual(line.split(" in ")[0].split(), ["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"], line)

    def test_the_checkouts_own_node_modules_are_left_as_they_were(self):
        self.bump()
        before = sorted(os.listdir(self.host))
        with open(os.path.join(self.host, ".installed-from")) as f:
            marker = f.read()
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertEqual(sorted(os.listdir(self.host)), before)
        with open(os.path.join(self.host, ".installed-from")) as f:
            self.assertEqual(f.read(), marker)

    def test_a_bump_is_refused_when_the_install_fails_on_the_commit(self):
        self.bump()
        code, out = self.run_range(FAKE_NPM_FAILS_ON="sha512-bbb")
        self.assertEqual(code, 1, out)
        self.assertIn("npm ci failed in frontend for", out)
        self.assertIn("refactor exemption refused: the suite could not run on the commit", out)
        self.assertIn("adds or changes no test", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_a_bump_is_refused_when_the_install_fails_on_the_parent(self):
        self.bump()
        code, out = self.run_range(FAKE_NPM_FAILS_ON="sha512-aaa")
        self.assertEqual(code, 1, out)
        self.assertIn("refactor exemption refused: the suite could not run on the parent", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_every_changed_lockfile_is_installed_not_only_the_one_the_suite_uses(self):
        self.r.write("worker/package.json", self.PKG)
        self.r.write("worker/package-lock.json", json.dumps(DependencyBumpTest.NPM_A) + "\n")
        self.base = self.r.commit("worker packages")
        self.r.write("worker/package-lock.json", json.dumps(DependencyBumpTest.NPM_B) + "\n")
        self.r.commit("chore(deps): bump left-pad in worker")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        installs = self.calls("npm ci")
        self.assertEqual(len(installs), 2, installs)
        for line in installs:
            self.assertTrue(line.endswith(os.path.join("wt", "worker")), line)
        code, out = self.run_range(FAKE_NPM_FAILS_ON="sha512-bbb")
        self.assertEqual(code, 1, out)
        self.assertIn("npm ci failed in worker for", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_a_lockfile_the_commit_adds_is_installed_on_the_commit_only(self):
        self.r.write("worker/package.json", self.PKG)
        self.r.write("worker/package-lock.json", json.dumps(DependencyBumpTest.NPM_A) + "\n")
        self.r.commit("refactor: add the worker packages")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("1 refactor-exempt", out)
        installs = self.calls("npm ci")
        self.assertEqual(len(installs), 1, installs)
        self.assertTrue(installs[0].endswith(os.path.join("wt", "worker")), installs)

    def test_a_lockfile_the_commit_deletes_is_installed_on_the_parent_only(self):
        self.r.write("worker/package.json", self.PKG)
        self.r.write("worker/package-lock.json", json.dumps(DependencyBumpTest.NPM_A) + "\n")
        self.base = self.r.commit("worker packages")
        self.r.sh("git", "rm", "-q", "worker/package-lock.json")
        self.r.commit("refactor: drop the worker lockfile")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("1 refactor-exempt", out)
        installs = self.calls("npm ci")
        self.assertEqual(len(installs), 1, installs)
        self.assertTrue(installs[0].endswith(os.path.join("wt", "worker")), installs)

    def test_a_side_without_a_lockfile_links_the_checkouts_node_modules_again(self):
        parent = self.r.sh("git", "rev-parse", "HEAD")
        self.r.sh("git", "rm", "-q", "frontend/package-lock.json")
        child = self.r.commit("refactor: drop the frontend lockfile")
        with mock.patch.dict(os.environ, self.tool_env()):
            runner = cft.Runner(self.r.dir, self.r.work, 60)
            self.addCleanup(runner.close)
            modules = os.path.join(runner.wt, "frontend", "node_modules")
            with runner.installing(["frontend"]):
                runner.checkout(parent)
                runner.install_all()
                self.assertTrue(os.path.isdir(modules) and not os.path.islink(modules))
                runner.checkout(child)
                runner.install_all()
                self.assertFalse(os.path.lexists(modules))
                runner.link_node_modules("frontend")
            self.assertTrue(os.path.islink(modules))
            self.assertEqual(os.path.realpath(modules), os.path.realpath(self.host))

    def test_a_custom_suite_installs_nothing(self):
        self.bump()
        code, out = self.r.check("--range", f"{self.base}..HEAD", "--suite-cmd", "true", env=self.tool_env(FAKE_NPM_FAILS_ON="sha512"))
        self.assertEqual(code, 0, out)
        self.assertIn("1 refactor-exempt", out)
        self.assertEqual(self.calls("npm"), [])

    def test_a_failed_install_leaves_nothing_for_the_next_commit(self):
        self.bump()
        with mock.patch.dict(os.environ, self.tool_env(FAKE_NPM_PARTIAL="1")):
            runner = cft.Runner(self.r.dir, self.r.work, 60)
            self.addCleanup(runner.close)
            runner.checkout(self.r.sh("git", "rev-parse", "HEAD"))
            with runner.installing(["frontend"]):
                with self.assertRaises(RuntimeError):
                    runner.link_node_modules("frontend")
            modules = os.path.join(runner.wt, "frontend", "node_modules")
            self.assertFalse(os.path.exists(os.path.join(modules, "leftover")))
            runner.link_node_modules("frontend")
            self.assertTrue(os.path.islink(modules))
            self.assertEqual(os.path.realpath(modules), os.path.realpath(self.host))

    def test_a_manifest_only_bump_keeps_the_checkouts_node_modules(self):
        self.bump(message="chore(deps): newer range", manifest=self.PKG.replace("^1.0.0", "^1.1.0"))
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("1 refactor-exempt", out)
        self.assertEqual(self.calls("npm"), [])

    def test_a_refactor_after_a_bump_goes_back_to_the_checkouts_node_modules(self):
        self.bump()
        with mock.patch.dict(os.environ, self.tool_env()):
            runner = cft.Runner(self.r.dir, self.r.work, 60)
            self.addCleanup(runner.close)
            runner.checkout(self.r.sh("git", "rev-parse", "HEAD"))
            with runner.installing(["frontend"]):
                runner.link_node_modules("frontend")
            modules = os.path.join(runner.wt, "frontend", "node_modules")
            self.assertFalse(os.path.islink(modules))
            self.assertEqual(cft.npm_lock_dirs([cft.Change("frontend/package-lock.json"), cft.Change("a/package-lock.json", "D"),
                                                cft.Change("frontend/package.json")]), ["a", "frontend"])
            runner.link_node_modules("frontend")
            self.assertTrue(os.path.islink(modules))
            self.assertEqual(os.path.realpath(modules), os.path.realpath(self.host))


# Lockfiles that npm install --package-lock-only wrote, kept verbatim so that the tests need no network. They sit in
# this file, not beside it, because the check runs a changed test file on the parent without the other files of the commit.
NPM_LOCKS = {
    "minor-old": """{
  "name": "probe",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "probe",
      "version": "1.0.0",
      "dependencies": {
        "left-pad": "1.3.0",
        "ms": "2.0.0"
      }
    },
    "node_modules/left-pad": {
      "version": "1.3.0",
      "resolved": "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz",
      "integrity": "sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQGinBN9yTQT3bFlCBy/aVx2HrNcqQGsdot8ghrjyrvMCoEA==",
      "deprecated": "use String.prototype.padStart()",
      "license": "WTFPL"
    },
    "node_modules/ms": {
      "version": "2.0.0",
      "resolved": "https://registry.npmjs.org/ms/-/ms-2.0.0.tgz",
      "integrity": "sha512-Tpp60P6IUJDTuOq/5Z8cdskzJujfwqfOTkrwIwj7IRISpnkJnT6SyJ4PCPnGMoFjC9ddhal5KVIYtAt97ix05A==",
      "license": "MIT"
    }
  }
}
""",
    "minor-new": """{
  "name": "probe",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "probe",
      "version": "1.0.0",
      "dependencies": {
        "left-pad": "1.3.0",
        "ms": "^2.1.0"
      }
    },
    "node_modules/left-pad": {
      "version": "1.3.0",
      "resolved": "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz",
      "integrity": "sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQGinBN9yTQT3bFlCBy/aVx2HrNcqQGsdot8ghrjyrvMCoEA==",
      "deprecated": "use String.prototype.padStart()",
      "license": "WTFPL"
    },
    "node_modules/ms": {
      "version": "2.1.3",
      "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz",
      "integrity": "sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA==",
      "license": "MIT"
    }
  }
}
""",
    "major-old": """{
  "name": "probe",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "probe",
      "version": "1.0.0",
      "dependencies": {
        "is-odd": "^2.0.0",
        "left-pad": "1.3.0"
      }
    },
    "node_modules/is-number": {
      "version": "4.0.0",
      "resolved": "https://registry.npmjs.org/is-number/-/is-number-4.0.0.tgz",
      "integrity": "sha512-rSklcAIlf1OmFdyAqbnWTLVelsQ58uvZ66S/ZyawjWqIviTWCjg2PzVGw8WUA+nNuPTqb4wgA+NszrJ+08LlgQ==",
      "license": "MIT",
      "engines": {
        "node": ">=0.10.0"
      }
    },
    "node_modules/is-odd": {
      "version": "2.0.0",
      "resolved": "https://registry.npmjs.org/is-odd/-/is-odd-2.0.0.tgz",
      "integrity": "sha512-OTiixgpZAT1M4NHgS5IguFp/Vz2VI3U7Goh4/HA1adtwyLtSBrxYlcSYkhpAE07s4fKEcjrFxyvtQBND4vFQyQ==",
      "license": "MIT",
      "dependencies": {
        "is-number": "^4.0.0"
      },
      "engines": {
        "node": ">=0.10.0"
      }
    },
    "node_modules/left-pad": {
      "version": "1.3.0",
      "resolved": "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz",
      "integrity": "sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQGinBN9yTQT3bFlCBy/aVx2HrNcqQGsdot8ghrjyrvMCoEA==",
      "deprecated": "use String.prototype.padStart()",
      "license": "WTFPL"
    }
  }
}
""",
    "major-new": """{
  "name": "probe",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "probe",
      "version": "1.0.0",
      "dependencies": {
        "is-odd": "^3.0.1",
        "left-pad": "1.3.0"
      }
    },
    "node_modules/is-number": {
      "version": "6.0.0",
      "resolved": "https://registry.npmjs.org/is-number/-/is-number-6.0.0.tgz",
      "integrity": "sha512-Wu1VHeILBK8KAWJUAiSZQX94GmOE45Rg6/538fKwiloUu21KncEkYGPqob2oSZ5mUT73vLGrHQjKw3KMPwfDzg==",
      "license": "MIT",
      "engines": {
        "node": ">=0.10.0"
      }
    },
    "node_modules/is-odd": {
      "version": "3.0.1",
      "resolved": "https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz",
      "integrity": "sha512-CQpnWPrDwmP1+SMHXZhtLtJv90yiyVfluGsX5iNCVkrhQtU3TQHsUWPG9wkdk9Lgd5yNpAg9jQEo90CBaXgWMA==",
      "license": "MIT",
      "dependencies": {
        "is-number": "^6.0.0"
      },
      "engines": {
        "node": ">=4"
      }
    },
    "node_modules/left-pad": {
      "version": "1.3.0",
      "resolved": "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz",
      "integrity": "sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQGinBN9yTQT3bFlCBy/aVx2HrNcqQGsdot8ghrjyrvMCoEA==",
      "deprecated": "use String.prototype.padStart()",
      "license": "WTFPL"
    }
  }
}
""",
    "transitive-old": """{
  "name": "probe",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "probe",
      "version": "1.0.0",
      "dependencies": {
        "debug": "^4.1.1"
      }
    },
    "node_modules/debug": {
      "version": "4.4.3",
      "resolved": "https://registry.npmjs.org/debug/-/debug-4.4.3.tgz",
      "integrity": "sha512-RGwwWnwQvkVfavKVt22FGLw+xYSdzARwm0ru6DhTVA3umU5hZc28V3kO4stgYryrTlLpuvgI9GiijltAjNbcqA==",
      "license": "MIT",
      "dependencies": {
        "ms": "^2.1.3"
      },
      "engines": {
        "node": ">=6.0"
      },
      "peerDependenciesMeta": {
        "supports-color": {
          "optional": true
        }
      }
    },
    "node_modules/ms": {
      "version": "2.1.1",
      "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.1.tgz",
      "integrity": "sha512-tgp+dl5cGk28utYktBsrFqA7HKgrhgPsg6Z/EfhWI4gl1Hwq8B/GmY/0oXZ6nF8hDVesS/FpnYaD/kOWhYQvyg==",
      "license": "MIT"
    }
  }
}
""",
    "nested-old": """{
  "name": "probe",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "probe",
      "version": "1.0.0",
      "dependencies": {
        "debug": "^4.1.1",
        "ms": "2.0.0"
      }
    },
    "node_modules/debug": {
      "version": "4.4.3",
      "resolved": "https://registry.npmjs.org/debug/-/debug-4.4.3.tgz",
      "integrity": "sha512-RGwwWnwQvkVfavKVt22FGLw+xYSdzARwm0ru6DhTVA3umU5hZc28V3kO4stgYryrTlLpuvgI9GiijltAjNbcqA==",
      "license": "MIT",
      "dependencies": {
        "ms": "^2.1.3"
      },
      "engines": {
        "node": ">=6.0"
      },
      "peerDependenciesMeta": {
        "supports-color": {
          "optional": true
        }
      }
    },
    "node_modules/debug/node_modules/ms": {
      "version": "2.1.1",
      "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.1.tgz",
      "integrity": "sha512-tgp+dl5cGk28utYktBsrFqA7HKgrhgPsg6Z/EfhWI4gl1Hwq8B/GmY/0oXZ6nF8hDVesS/FpnYaD/kOWhYQvyg==",
      "license": "MIT"
    },
    "node_modules/ms": {
      "version": "2.0.0",
      "resolved": "https://registry.npmjs.org/ms/-/ms-2.0.0.tgz",
      "integrity": "sha512-Tpp60P6IUJDTuOq/5Z8cdskzJujfwqfOTkrwIwj7IRISpnkJnT6SyJ4PCPnGMoFjC9ddhal5KVIYtAt97ix05A==",
      "license": "MIT"
    }
  }
}
""",
    "nested-new": """{
  "name": "probe",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "probe",
      "version": "1.0.0",
      "dependencies": {
        "debug": "^4.1.1",
        "ms": "2.0.0"
      }
    },
    "node_modules/debug": {
      "version": "4.4.3",
      "resolved": "https://registry.npmjs.org/debug/-/debug-4.4.3.tgz",
      "integrity": "sha512-RGwwWnwQvkVfavKVt22FGLw+xYSdzARwm0ru6DhTVA3umU5hZc28V3kO4stgYryrTlLpuvgI9GiijltAjNbcqA==",
      "license": "MIT",
      "dependencies": {
        "ms": "^2.1.3"
      },
      "engines": {
        "node": ">=6.0"
      },
      "peerDependenciesMeta": {
        "supports-color": {
          "optional": true
        }
      }
    },
    "node_modules/debug/node_modules/ms": {
      "version": "2.1.3",
      "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz",
      "integrity": "sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA==",
      "license": "MIT"
    },
    "node_modules/ms": {
      "version": "2.0.0",
      "resolved": "https://registry.npmjs.org/ms/-/ms-2.0.0.tgz",
      "integrity": "sha512-Tpp60P6IUJDTuOq/5Z8cdskzJujfwqfOTkrwIwj7IRISpnkJnT6SyJ4PCPnGMoFjC9ddhal5KVIYtAt97ix05A==",
      "license": "MIT"
    }
  }
}
""",
    "peer-old": """{
  "name": "probe",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "probe",
      "version": "1.0.0",
      "dependencies": {
        "react": "^18.0.0",
        "use-sync-external-store": "1.2.0"
      }
    },
    "node_modules/js-tokens": {
      "version": "4.0.0",
      "resolved": "https://registry.npmjs.org/js-tokens/-/js-tokens-4.0.0.tgz",
      "integrity": "sha512-RdJUflcE3cUzKiMqQgsCu06FPu9UdIJO0beYbPhHN4k6apgJtifcoCtT9bcxOpYBtpD2kCM6Sbzg4CausW/PKQ==",
      "license": "MIT"
    },
    "node_modules/loose-envify": {
      "version": "1.4.0",
      "resolved": "https://registry.npmjs.org/loose-envify/-/loose-envify-1.4.0.tgz",
      "integrity": "sha512-lyuxPGr/Wfhrlem2CL/UcnUc1zcqKAImBDzukY7Y5F/yQiNdko6+fRLevlw1HgMySw7f611UIY408EtxRSoK3Q==",
      "license": "MIT",
      "dependencies": {
        "js-tokens": "^3.0.0 || ^4.0.0"
      },
      "bin": {
        "loose-envify": "cli.js"
      }
    },
    "node_modules/react": {
      "version": "18.3.1",
      "resolved": "https://registry.npmjs.org/react/-/react-18.3.1.tgz",
      "integrity": "sha512-wS+hAgJShR0KhEvPJArfuPVN1+Hz1t0Y6n5jLrGQbkb4urgPE/0Rve+1kMB1v/oWgHgm4WIcV+i7F2pTVj+2iQ==",
      "license": "MIT",
      "dependencies": {
        "loose-envify": "^1.1.0"
      },
      "engines": {
        "node": ">=0.10.0"
      }
    },
    "node_modules/use-sync-external-store": {
      "version": "1.2.0",
      "resolved": "https://registry.npmjs.org/use-sync-external-store/-/use-sync-external-store-1.2.0.tgz",
      "integrity": "sha512-eEgnFxGQ1Ife9bzYs6VLi8/4X6CObHMw9Qr9tPY43iKwsPw8xE8+EFsf/2cFZ5S3esXgpWgtSCtLNS41F+sKPA==",
      "license": "MIT",
      "peerDependencies": {
        "react": "^16.8.0 || ^17.0.0 || ^18.0.0"
      }
    }
  }
}
""",
    "peer-new": """{
  "name": "probe",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "probe",
      "version": "1.0.0",
      "dependencies": {
        "react": "^18.0.0",
        "use-sync-external-store": "^1.4.0"
      }
    },
    "node_modules/js-tokens": {
      "version": "4.0.0",
      "resolved": "https://registry.npmjs.org/js-tokens/-/js-tokens-4.0.0.tgz",
      "integrity": "sha512-RdJUflcE3cUzKiMqQgsCu06FPu9UdIJO0beYbPhHN4k6apgJtifcoCtT9bcxOpYBtpD2kCM6Sbzg4CausW/PKQ==",
      "license": "MIT"
    },
    "node_modules/loose-envify": {
      "version": "1.4.0",
      "resolved": "https://registry.npmjs.org/loose-envify/-/loose-envify-1.4.0.tgz",
      "integrity": "sha512-lyuxPGr/Wfhrlem2CL/UcnUc1zcqKAImBDzukY7Y5F/yQiNdko6+fRLevlw1HgMySw7f611UIY408EtxRSoK3Q==",
      "license": "MIT",
      "dependencies": {
        "js-tokens": "^3.0.0 || ^4.0.0"
      },
      "bin": {
        "loose-envify": "cli.js"
      }
    },
    "node_modules/react": {
      "version": "18.3.1",
      "resolved": "https://registry.npmjs.org/react/-/react-18.3.1.tgz",
      "integrity": "sha512-wS+hAgJShR0KhEvPJArfuPVN1+Hz1t0Y6n5jLrGQbkb4urgPE/0Rve+1kMB1v/oWgHgm4WIcV+i7F2pTVj+2iQ==",
      "license": "MIT",
      "dependencies": {
        "loose-envify": "^1.1.0"
      },
      "engines": {
        "node": ">=0.10.0"
      }
    },
    "node_modules/use-sync-external-store": {
      "version": "1.7.0",
      "resolved": "https://registry.npmjs.org/use-sync-external-store/-/use-sync-external-store-1.7.0.tgz",
      "integrity": "sha512-6L+EeigHMQhdaIPNIFUKwfWJSwWFQ8gJbJ2DLOs5sDIegTwR9fRxvnM3uciHKjIZhFz+KAv2emhWMRvDmMcY8A==",
      "license": "MIT",
      "peerDependencies": {
        "react": "^16.8.0 || ^17.0.0 || ^18.0.0 || ^19.0.0"
      }
    }
  }
}
""",
    "transitive-new": """{
  "name": "probe",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {
      "name": "probe",
      "version": "1.0.0",
      "dependencies": {
        "debug": "^4.1.1"
      }
    },
    "node_modules/debug": {
      "version": "4.4.3",
      "resolved": "https://registry.npmjs.org/debug/-/debug-4.4.3.tgz",
      "integrity": "sha512-RGwwWnwQvkVfavKVt22FGLw+xYSdzARwm0ru6DhTVA3umU5hZc28V3kO4stgYryrTlLpuvgI9GiijltAjNbcqA==",
      "license": "MIT",
      "dependencies": {
        "ms": "^2.1.3"
      },
      "engines": {
        "node": ">=6.0"
      },
      "peerDependenciesMeta": {
        "supports-color": {
          "optional": true
        }
      }
    },
    "node_modules/ms": {
      "version": "2.1.3",
      "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz",
      "integrity": "sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA==",
      "license": "MIT"
    }
  }
}
""",
}


class RealNpmLockfileTest(unittest.TestCase):
    """npm_lock_bump_ok on lockfiles that npm install --package-lock-only wrote (NPM_LOCKS): minor (ms 2.0.0 to 2.1.3, root range changes), major (is-odd 2 to 3: its
    dependency range and engines change, and so does the package it needs) and transitive (ms 2.1.1 to 2.1.3 under
    debug, nothing else changes)."""

    NOT_RANGES = ("git+https://example.com/x.git", "github:user/x", "file:../x", "link:../x", "https://example.com/x.tgz",
                  "npm:other@^1.0.0", "workspace:*", "latest", "next")

    @staticmethod
    def text(fixture):
        return NPM_LOCKS[fixture]

    def pair(self, name):
        return [json.loads(self.text(f"{name}-{side}")) for side in ("old", "new")]

    def ok(self, old, new):
        return cft.npm_lock_bump_ok(json.dumps(old), json.dumps(new))

    def refused(self, name, mutate):
        old, new = self.pair(name)
        self.assertTrue(self.ok(old, new), name)
        mutate(new["packages"])
        self.assertFalse(self.ok(old, new))

    def test_a_minor_bump_is_a_bump(self):
        self.assertTrue(self.ok(*self.pair("minor")))

    def test_a_major_bump_is_a_bump(self):
        self.assertTrue(self.ok(*self.pair("major")))

    def test_a_transitive_bump_is_a_bump(self):
        self.assertTrue(self.ok(*self.pair("transitive")))

    def test_the_fixtures_change_what_the_tests_say_they_change(self):
        for name, moved in (("minor", {"", "node_modules/ms"}), ("major", {"", "node_modules/is-odd", "node_modules/is-number"}),
                            ("transitive", {"node_modules/ms"})):
            old, new = self.pair(name)
            self.assertEqual({k for k in old["packages"] if old["packages"][k] != new["packages"][k]}, moved, name)
        old, new = self.pair("major")
        self.assertNotEqual(old["packages"]["node_modules/is-odd"]["engines"], new["packages"]["node_modules/is-odd"]["engines"])

    def test_a_range_that_is_not_a_semver_range_must_stay_as_it_is(self):
        for value in self.NOT_RANGES:
            with self.subTest(value):
                self.refused("minor", lambda p: p[""]["dependencies"].update(ms=value))
                self.refused("major", lambda p: p["node_modules/is-odd"]["dependencies"].update({"is-number": value}))
                old, new = self.pair("minor")
                old["packages"][""]["dependencies"]["ms"] = value
                self.assertFalse(self.ok(old, new))

    def test_a_dependency_name_that_is_added_or_removed_is_refused(self):
        self.refused("minor", lambda p: p[""]["dependencies"].update(extra="^1.0.0"))
        self.refused("minor", lambda p: p[""]["dependencies"].pop("left-pad"))
        self.refused("minor", lambda p: p[""].update(devDependencies={"extra": "^1.0.0"}))
        self.refused("major", lambda p: p["node_modules/is-odd"]["dependencies"].update(extra="^1.0.0"))
        self.refused("major", lambda p: p["node_modules/is-odd"]["dependencies"].update({"left-pad": "^1.0.0"}))
        self.refused("major", lambda p: p["node_modules/is-odd"].update(peerDependencies={"extra": "^1.0.0"}))
        self.refused("major", lambda p: p["node_modules/left-pad"].update(dependencies={"is-number": "^6.0.0"}))

    def test_a_root_change_for_a_package_that_does_not_move_is_refused(self):
        self.refused("minor", lambda p: p[""]["dependencies"].update({"left-pad": "^1.3.1"}))
        self.refused("major", lambda p: p[""]["dependencies"].update({"left-pad": "~1.3.0"}))
        self.refused("minor", lambda p: p[""].update(name="other"))

    def test_a_package_that_does_not_move_keeps_its_ranges_and_engines(self):
        self.refused("major", lambda p: p["node_modules/left-pad"].update(engines={"node": ">=4"}))
        self.refused("transitive", lambda p: p["node_modules/debug"]["dependencies"].update(ms="^2.1.2"))

    def test_engines_of_a_package_that_moves_stay_semver_ranges(self):
        self.refused("major", lambda p: p["node_modules/is-odd"]["engines"].update(node="latest"))
        self.refused("major", lambda p: p["node_modules/is-odd"]["engines"].update(npm=">=1"))
        old, new = self.pair("major")
        new["packages"]["node_modules/is-odd"]["engines"]["node"] = "^12.20.0 || ^14.13.1 || >=16.0.0"
        self.assertTrue(self.ok(old, new))

    def test_the_other_checks_still_hold(self):
        self.refused("major", lambda p: p["node_modules/is-odd"].update(hasInstallScript=True))
        self.refused("major", lambda p: p["node_modules/is-odd"].update(license="GPL-3.0"))
        self.refused("major", lambda p: p["node_modules/is-odd"].update(resolved="https://example.com/is-odd-3.0.1.tgz"))
        self.refused("minor", lambda p: p.update({"node_modules/extra": {"version": "1.0.0"}}))

    def test_a_nested_copy_that_moves_is_a_bump_and_changes_nothing_at_the_top(self):
        old, new = self.pair("nested")
        self.assertEqual({k for k in old["packages"] if old["packages"][k] != new["packages"][k]}, {"node_modules/debug/node_modules/ms"})
        self.assertTrue(self.ok(old, new))

    def test_a_root_range_cannot_change_when_only_a_nested_copy_moves(self):
        self.refused("nested", lambda p: p[""]["dependencies"].update(ms="^2.0.0"))
        self.refused("nested", lambda p: p[""]["dependencies"].update(ms=">=0"))
        self.refused("nested", lambda p: p["node_modules/debug"]["dependencies"].update(ms="^2.0.0"))
        self.refused("nested", lambda p: p["node_modules/debug"].update(peerDependencies={"ms": "^2.0.0"}))
        self.refused("nested", lambda p: p["node_modules/ms"]["engines"].update(node=">=1") if "engines" in p["node_modules/ms"] else p["node_modules/ms"].update(engines={"node": ">=1"}))

    def test_a_name_that_is_added_must_resolve_to_a_package_that_moves(self):
        old, new = self.pair("major")
        old["packages"]["node_modules/is-odd"]["dependencies"].pop("is-number")
        self.assertTrue(self.ok(old, new))
        old, new = self.pair("major")
        old["packages"]["node_modules/is-odd"]["dependencies"]["left-pad"] = "^1.0.0"
        self.assertFalse(self.ok(old, new))

    PEER = "node_modules/use-sync-external-store"

    def test_a_peer_range_with_alternatives_that_changes_in_a_real_bump_is_a_bump(self):
        old, new = self.pair("peer")
        self.assertEqual(old["packages"][self.PEER]["peerDependencies"], {"react": "^16.8.0 || ^17.0.0 || ^18.0.0"})
        self.assertEqual(new["packages"][self.PEER]["peerDependencies"], {"react": "^16.8.0 || ^17.0.0 || ^18.0.0 || ^19.0.0"})
        self.assertTrue(self.ok(old, new))

    def test_every_alternative_of_a_range_must_be_a_semver_range(self):
        for tail in ("git+https://example.com/x.git", "file:../x", "github:user/x", "latest", "npm:other@^1.0.0", "workspace:*", ""):
            with self.subTest(tail):
                value = "^16.8.0 || " + tail
                self.refused("peer", lambda p: p[self.PEER].update(peerDependencies={"react": value}))
                self.refused("peer", lambda p: p[""]["dependencies"].update({"use-sync-external-store": "^1.4.0 || " + tail}))
        self.refused("peer", lambda p: p[self.PEER].update(peerDependencies={"react": "|| ^16.8.0"}))

    def test_alternatives_of_a_range_stay_ranges_for_a_package_that_does_not_move(self):
        self.refused("peer", lambda p: p["node_modules/react"].update(peerDependencies={"x": "^1 || ^2"}))

    def test_names_resolve_to_the_nearest_copy(self):
        packages = {"": {}, "node_modules/ms": {}, "node_modules/debug": {}, "node_modules/debug/node_modules/ms": {},
                    "node_modules/a": {}, "node_modules/a/node_modules/b": {}, "node_modules/@s/c": {}}
        r = cft.npm_resolve
        self.assertEqual(r(packages, "", "ms"), "node_modules/ms")
        self.assertEqual(r(packages, "node_modules/debug", "ms"), "node_modules/debug/node_modules/ms")
        self.assertEqual(r(packages, "node_modules/debug/node_modules/ms", "ms"), "node_modules/debug/node_modules/ms")
        self.assertEqual(r(packages, "node_modules/a/node_modules/b", "ms"), "node_modules/ms")
        self.assertEqual(r(packages, "node_modules/a/node_modules/b", "debug"), "node_modules/debug")
        self.assertEqual(r(packages, "node_modules/a", "@s/c"), "node_modules/@s/c")
        self.assertIsNone(r(packages, "node_modules/a", "nothing"))

    def test_a_commit_with_a_real_bump_goes_through_the_dependency_bump_path(self):
        r = Repo()
        self.addCleanup(r.close)
        pkg = '{"name": "probe", "version": "1.0.0", "private": true, "dependencies": {"is-odd": "%s", "left-pad": "1.3.0"}}\n'
        r.write("pkg/package.json", pkg % "^2.0.0")
        r.write("pkg/package-lock.json", self.text("major-old"))
        base = r.commit("base")
        r.write("pkg/package.json", pkg % "^3.0.1")
        r.write("pkg/package-lock.json", self.text("major-new"))
        r.commit("chore(deps): bump is-odd")
        code, out = r.check("--range", f"{base}..HEAD", "--suite-cmd", "exit 0")
        self.assertEqual(code, 0, out)
        self.assertIn("dependency bump: running the full suite", out)
        self.assertIn("1 refactor-exempt", out)


class RangePatternTest(unittest.TestCase):
    """The patterns that decide whether a value is a semver range (SEMVER_RE for manifests and lockfile ranges,
    ALT_RANGE_RE for ranges with "||") match in linear time and refuse a value longer than SEMVER_MAX_LEN."""

    LONG = ["1" + "-a" * 28 + "!", "1.2.3" + "-a" * 28 + "!", "1.2.3" + "-a." * 60 + "!", "1" + " " * 200 + "!", "1" + ".1" * 100 + "!",
            "1 - " * 60 + "!", "1," * 120 + "!", "^" * 200 + "!", "1.2.3+a" * 30 + "!", "1 || " * 45 + "!"]
    TIMER = (
        "import importlib.util, json, sys, time\n"
        "spec = importlib.util.spec_from_file_location('c', sys.argv[1]); m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)\n"
        "rx = getattr(m, sys.argv[2]); worst = 0.0\n"
        "for v in json.load(sys.stdin):\n"
        "    t = time.perf_counter(); got = rx.fullmatch(v); worst = max(worst, time.perf_counter() - t)\n"
        "    assert got is None, v\n"
        "print(worst)\n")

    def worst_time(self, name, values):
        try:
            p = subprocess.run([sys.executable, "-c", self.TIMER, SCRIPT, name], input=json.dumps(values), capture_output=True,
                               text=True, timeout=10)
        except subprocess.TimeoutExpired:
            self.fail(f"{name} was still matching after 10 s: slow matching on long values")
        self.assertEqual(p.returncode, 0, p.stderr)
        return float(p.stdout)

    def test_long_values_are_matched_in_linear_time(self):
        for name in ("SEMVER_RE", "ALT_RANGE_RE"):
            with self.subTest(name):
                worst = self.worst_time(name, self.LONG)
                self.assertLess(worst, 1.0, f"{name}: slowest value took {worst:.2f} s")

    def test_a_value_longer_than_the_limit_is_not_a_range(self):
        at_limit = "1" + " 1" * 127 + "0"
        self.assertEqual(len(at_limit), cft.SEMVER_MAX_LEN)
        for rx in (cft.SEMVER_RE, cft.ALT_RANGE_RE):
            self.assertTrue(rx.fullmatch(at_limit))
            self.assertIsNone(rx.fullmatch(at_limit + " 1"))
            self.assertIsNone(rx.fullmatch("^1.2.3 " * 60))
            self.assertIsNone(rx.fullmatch(None))
        self.assertIsNone(cft.ALT_RANGE_RE.fullmatch("1 || " + at_limit))

    def test_ranges_that_were_ranges_still_are(self):
        for v in ("1.2.3", "^1.2.0", "~1.2", ">=2 <3", "1.x", "*", "x", "v1.2.3", "1.2.3 - 2.0.0", "1.2.3-beta.1+build.5", ">= 1.2.3",
                  ">=1.2.3,<2", "^1.2.3 ~2", "=1", "1.2.x", "1.*.*", "1.2.3-rc.1"):
            self.assertTrue(cft.SEMVER_RE.fullmatch(v), v)
        for v in ("^16 || ^17", "^16.8.0 || ^17.0.0 || >=18", "1 || 2"):
            self.assertTrue(cft.ALT_RANGE_RE.fullmatch(v), v)
            self.assertIsNone(cft.SEMVER_RE.fullmatch(v), v)

    def test_a_pre_release_name_after_a_partial_version_is_not_a_range(self):
        for v in ("1-evil", "1-git+ssh", "1.2-beta", "1.2.3-", "1.2.3-a b", "1..2", "1.2.3.4", "1.2.3 -", "- 1", ""):
            self.assertIsNone(cft.SEMVER_RE.fullmatch(v), v)
            self.assertIsNone(cft.ALT_RANGE_RE.fullmatch(v), v)


class SuiteCmdTest(unittest.TestCase):
    """--suite-cmd replaces the suite, so it needs the test-only switch and is refused in CI and in the release gate."""

    def setUp(self):
        self.r = Repo()
        self.addCleanup(self.r.close)
        self.r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); }\n')
        self.r.write("scripts/tests/t_add.sh", '. scripts/lib.sh\n[ "$(add 1 2)" = 3 ] || exit 1\n')
        self.base = self.r.commit("base")
        self.r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); } # tidy\n')
        self.r.commit("refactor: tidy add")

    def run_with(self, env):
        return self.r.check("--range", f"{self.base}..HEAD", "--suite-cmd", "true", env=env)

    def test_it_works_with_the_test_only_switch(self):
        code, out = self.run_with({})
        self.assertEqual(code, 0, out)
        self.assertIn("1 refactor-exempt", out)

    def test_it_is_refused_without_the_switch(self):
        for value in ("", "0", "yes"):
            code, out = self.run_with({"FIXTEST_ALLOW_SUITE_CMD": value})
            self.assertEqual(code, 2, out)
            self.assertIn("--suite-cmd is only for the script's own tests; it needs FIXTEST_ALLOW_SUITE_CMD=1", out)
            self.assertNotIn("REFACTOR EXEMPT", out)

    def test_it_is_refused_in_ci_and_in_the_release_gate_even_with_the_switch(self):
        for env in ({"CI": "true"}, {"CI": "TRUE"}, {"CI": "1"}, {"CI": "yes"}, {"CI": "on"}, {"GITHUB_ACTIONS": "true"}, {"SPARKDOWN_RELEASE_GATE": "1"}):
            code, out = self.run_with(dict(env, FIXTEST_ALLOW_SUITE_CMD="1"))
            self.assertEqual(code, 2, (env, out))
            self.assertIn("--suite-cmd is refused in CI and in the release gate", out)
            self.assertNotIn("REFACTOR EXEMPT", out)

    def test_the_default_suite_still_runs_in_ci(self):
        code, out = self.r.check("--range", f"{self.base}..HEAD", env={"CI": "true", "GITHUB_ACTIONS": "true", "FIXTEST_ALLOW_SUITE_CMD": ""})
        self.assertEqual(code, 0, out)
        self.assertIn("1 refactor-exempt", out)

    def test_the_decision(self):
        refused = cft.suite_cmd_refused
        self.assertIsNone(refused({"FIXTEST_ALLOW_SUITE_CMD": "1"}))
        self.assertIn("needs FIXTEST_ALLOW_SUITE_CMD=1", refused({}))
        self.assertIn("refused in CI", refused({"FIXTEST_ALLOW_SUITE_CMD": "1", "CI": "true"}))
        self.assertIsNone(refused({"FIXTEST_ALLOW_SUITE_CMD": "1", "CI": "false"}))
        self.assertIsNone(refused({"FIXTEST_ALLOW_SUITE_CMD": "1", "CI": "0"}))
        for value in ("yes", "on", "TRUE", " true "):
            self.assertIn("refused in CI", refused({"FIXTEST_ALLOW_SUITE_CMD": "1", "CI": value}), value)


class ExemptionLinesOnFailureTest(unittest.TestCase):
    """The exemption lines are printed whatever the result, so the gate summary lists them from a failed run too."""

    def setUp(self):
        self.r = Repo()
        self.addCleanup(self.r.close)
        self.r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); }\n')
        self.r.write("scripts/tests/t_add.sh", '. scripts/lib.sh\n[ "$(add 1 2)" = 3 ] || exit 1\n')
        self.base = self.r.commit("base")

    def test_refactor_and_test_only_lines_are_printed_when_another_commit_fails(self):
        self.r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); } # tidy\n')
        refactor = self.r.commit("refactor: tidy add")
        self.r.write("scripts/tests/t_more.sh", '. scripts/lib.sh\n[ "$(add 2 2)" = 4 ] || exit 1\n')
        testonly = self.r.commit("test: more cases for add")
        self.r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); } # more\n')
        self.r.commit("feat: change add without a test")
        code, out = self.r.check("--range", f"{self.base}..HEAD")
        self.assertEqual(code, 1, out)
        lines = out.splitlines()
        self.assertIn("RESULT: FAIL (0 passed, 1 failed, 0 without a verdict, 0 opted out, 1 refactor-exempt, 1 test-only-exempt)", lines)
        self.assertEqual(lines[-2], f"REFACTOR EXEMPT {refactor} refactor: tidy add -- the suite passes on the parent and on the commit")
        self.assertEqual(lines[-1], f"TEST-ONLY EXEMPT {testonly} test: more cases for add -- only test files changed and the suite passes on the commit")

    def test_the_lines_are_printed_when_the_run_has_no_verdict(self):
        self.r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); } # tidy\n')
        refactor = self.r.commit("refactor: tidy add")
        self.r.write("scripts/tests/t_bad.py", "import sys\nsys.exit(3)\n")
        self.r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); } # more\n')
        self.r.commit("fix: change add")
        code, out = self.r.check("--range", f"{self.base}..HEAD")
        self.assertNotEqual(code, 0, out)
        self.assertIn(f"REFACTOR EXEMPT {refactor} ", out.splitlines()[-1])


CRATE_FILES = {
    "src-tauri/Cargo.toml": '[package]\nname = "tiny"\nversion = "0.1.0"\nedition = "2021"\n',
    "frontend/package.json": '{"name": "tiny-frontend", "private": true, "type": "module", "version": "0.0.1"}\n',
    "scripts/tests/ok.sh": "exit 0\n",
    ".gitignore": "node_modules\ntarget\n",
}


class DefaultSuiteEndToEndTest(unittest.TestCase):
    """The refactor exemption through the real default suite (scripts/tests/*.sh, vitest in frontend/, cargo test in
    src-tauri/) on a small repository with a vitest project and a cargo crate. Needs node (frontend/node_modules from
    npm ci) and cargo; FIXTEST_REQUIRE_TOOLS=1 makes a missing tool a failure."""

    @staticmethod
    def rs(body, more=True):
        """The crate: add() with an inline test, and a second inline test unless more is False."""
        return ("/// Adds.\n///\n/// ```\n/// assert_eq!(tiny::add(1, 2), 3);\n/// ```\npub fn add(a: i32, b: i32) -> i32 { %s }\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n"
                "    #[test]\n    fn adds() { assert_eq!(add(1, 2), 3); }\n%s}\n") % (
                    body, "\n    #[test]\n    fn adds_more() { assert_eq!(add(2, 2), 4); }\n" if more else "")

    @staticmethod
    def ts(body, inline=True):
        """add() with an in-source vitest test (includeSource in vitest.config.ts), unless inline is False."""
        return ("export const add = (a: number, b: number): number => %s;\n" % body) + (
            "\nif (import.meta.vitest) {\n  const { test, expect } = import.meta.vitest;\n"
            "  test('inline adds', () => expect(add(1, 2)).toBe(3));\n}\n" if inline else "")

    VITEST_CONFIG = "import { defineConfig } from 'vitest/config';\nexport default defineConfig({ test: { includeSource: ['src/**/*.ts'] } });\n"

    TS_TEST = "import { expect, test } from 'vitest';\nimport { add } from './add';\ntest('adds', () => expect(add(1, 2)).toBe(3));\n"

    def setUp(self):
        nm = os.path.join(ROOT, "frontend", "node_modules")
        need(self, os.path.isdir(os.path.join(nm, "vitest")) and shutil.which("npx"), "frontend/node_modules (npm ci) and npx")
        need(self, shutil.which("cargo"), "cargo")
        self.r = Repo()
        self.addCleanup(self.r.close)
        self.target = tempfile.mkdtemp(prefix="fixtest-unit-target-")
        self.addCleanup(shutil.rmtree, self.target, True)
        for path, text in CRATE_FILES.items():
            self.r.write(path, text)
        self.r.write("src-tauri/src/lib.rs", self.rs("a + b"))
        self.r.write("frontend/src/add.ts", self.ts("a + b"))
        self.r.write("frontend/src/add.test.ts", self.TS_TEST)
        self.r.write("frontend/vitest.config.ts", self.VITEST_CONFIG)
        subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=os.path.join(self.r.dir, "src-tauri"), check=True,
                       capture_output=True, env=dict(os.environ, CARGO_TARGET_DIR=self.target))
        os.symlink(nm, os.path.join(self.r.dir, "frontend", "node_modules"))
        self.base = self.r.commit("base")

    def run_range(self):
        return self.r.check("--range", f"{self.base}..HEAD", env={"CARGO_TARGET_DIR": self.target})

    def test_a_real_refactor_passes_through_all_three_suite_steps(self):
        self.r.write("src-tauri/src/lib.rs", self.rs("b + a"))
        self.r.write("frontend/src/add.ts", self.ts("b + a"))
        sha = self.r.commit("refactor: write the sums the other way round")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn(f"suite on the parent {self.base[:9]}: PASSED (3 step(s))", out)
        self.assertIn(f"suite on the commit {sha[:9]}: PASSED (3 step(s))", out)
        self.assertIn("RESULT: PASS (0 passed, 0 failed, 0 without a verdict, 0 opted out, 1 refactor-exempt)", out)
        self.assertEqual(out.splitlines()[-1], f"REFACTOR EXEMPT {sha} refactor: write the sums the other way round -- the suite passes on the parent and on the commit")

    def test_rejected_when_the_cargo_suite_fails_on_the_commit(self):
        self.r.write("src-tauri/src/lib.rs", self.rs("a - b"))
        self.r.commit("refactor: change the sum")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("suite on the commit", out)
        self.assertIn("FAILED (cargo src-tauri: exit 101)", out)
        self.assertIn("refactor exemption refused: the suite did not pass on the commit", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_rejected_when_the_vitest_suite_fails_on_the_commit(self):
        self.r.write("frontend/src/add.ts", self.ts("a - b"))
        self.r.commit("refactor: change the sum")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("FAILED (vitest frontend: exit 1)", out)
        self.assertIn("refactor exemption refused: the suite did not pass on the commit", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_rejected_when_a_test_file_changed(self):
        self.r.write("src-tauri/src/lib.rs", self.rs("b + a"))
        self.r.write("frontend/src/add.ts", self.ts("b + a"))
        self.r.write("frontend/src/add.test.ts", self.TS_TEST + "// a comment\n")
        self.r.commit("refactor: write the sums the other way round")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("refactor exemption refused: the commit changes test files (frontend/src/add.test.ts)", out)
        self.assertNotIn("suite on the parent", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_moving_code_does_not_look_like_removing_a_doctest(self):
        # A line added above the doctest changes its listed line number; the test is still there.
        self.r.write("src-tauri/src/lib.rs", "// a new first line\n" + self.rs("a + b"))
        self.r.commit("refactor: add a comment")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("1 refactor-exempt", out)

    def test_rejected_when_an_inline_rust_test_was_removed(self):
        # The suite passes on both sides and no test file changed: only the test list shows the test is gone.
        self.r.write("src-tauri/src/lib.rs", self.rs("a + b", more=False))
        self.r.commit("refactor: drop a test")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("suite on the commit", out)
        self.assertNotIn("FAILED (", out)
        self.assertIn("refactor exemption refused: the commit removes tests (rust unittests src/lib.rs: tests::adds_more)", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_rejected_when_an_in_source_vitest_test_was_removed(self):
        self.r.write("frontend/src/add.ts", self.ts("b + a", inline=False))
        self.r.commit("refactor: drop a test")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("refactor exemption refused: the commit removes tests (vitest src/add.ts > inline adds)", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_rejected_when_a_vitest_test_file_was_deleted(self):
        self.r.sh("git", "rm", "-q", "frontend/src/add.test.ts")
        self.r.commit("refactor: drop a test file")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("refactor exemption refused: the commit changes test files (frontend/src/add.test.ts)", out)
        self.assertNotIn("REFACTOR EXEMPT", out)

    def test_a_test_only_commit_is_rejected_when_it_removes_a_test(self):
        two = self.TS_TEST + "test('adds twice', () => expect(add(2, 2)).toBe(4));\n"
        self.r.write("frontend/src/more.test.ts", two)
        added = self.r.commit("test: two more vitest cases")
        self.r.write("frontend/src/more.test.ts", self.TS_TEST)
        self.r.commit("test: drop a vitest case")
        code, out = self.r.check("--range", f"{added}..HEAD", env={"CARGO_TARGET_DIR": self.target})
        self.assertEqual(code, 1, out)
        self.assertIn("test-only exemption refused: the commit removes tests (vitest src/more.test.ts > adds twice)", out)
        self.assertNotIn("TEST-ONLY EXEMPT", out)

    def test_a_test_only_commit_is_rejected_when_it_deletes_a_test_file(self):
        self.r.sh("git", "rm", "-q", "frontend/src/add.test.ts")
        self.r.commit("test: drop a test file")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("test-only exemption refused: the commit deletes test files (frontend/src/add.test.ts)", out)
        self.assertNotIn("TEST-ONLY EXEMPT", out)

    def test_rejected_when_a_rust_test_in_tests_dir_is_newly_ignored(self):
        two = "#[test]\nfn adds() { assert_eq!(tiny::add(1, 2), 3); }\n\n#[test]\nfn adds_more() { assert_eq!(tiny::add(2, 2), 4); }\n"
        self.r.write("src-tauri/tests/more.rs", "use tiny::add;\n\n" + two.replace("tiny::", ""))
        base2 = self.r.commit("test: integration tests")
        self.r.write("src-tauri/tests/more.rs", "use tiny::add;\n\n" + two.replace("tiny::", "").replace("#[test]\nfn adds_more", "#[test]\n#[ignore]\nfn adds_more").replace("4); }\n", "999); }\n"))
        self.r.commit("test: tidy add tests")
        code, out = self.r.check("--range", f"{base2}..HEAD", env={"CARGO_TARGET_DIR": self.target})
        self.assertEqual(code, 1, out)
        self.assertIn("removes tests (rust-ignored", out)
        self.assertNotIn("TEST-ONLY EXEMPT", out)

    def test_rejected_when_a_refactor_newly_ignores_an_inline_rust_test(self):
        self.r.write("src-tauri/src/lib.rs", self.rs("a + b").replace("    #[test]\n    fn adds_more", "    #[test]\n    #[ignore]\n    fn adds_more"))
        self.r.commit("refactor: write the sums the other way round")
        code, out = self.run_range()
        self.assertNotEqual(code, 0, out)
        # The attribute is a change inside a test, so the refactor exemption is refused before the lists are compared.
        self.assertIn("refactor exemption refused: the commit changes test files (a test inside a source file)", out)
        self.assertNotIn("REFACTOR EXEMPT", out)
        self.assertNotIn("TEST-ONLY EXEMPT", out)

    def test_a_dependency_bump_passes_through_all_three_suite_steps(self):
        with open(os.path.join(self.r.dir, "src-tauri", "Cargo.lock"), "a") as f:
            f.write("# bumped\n")
        self.r.write("frontend/package.json", '{"name": "tiny-frontend", "private": true, "type": "module", "version": "0.0.2"}\n')
        sha = self.r.commit("chore(deps): bump the versions")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("dependency bump: running the full suite", out)
        self.assertIn(f"suite on the commit {sha[:9]}: PASSED (3 step(s))", out)
        self.assertIn("1 refactor-exempt", out)

    def test_a_test_only_commit_passes_through_all_three_suite_steps(self):
        self.r.write("frontend/src/more.test.ts", self.TS_TEST.replace("'adds'", "'adds again'"))
        sha = self.r.commit("test: one more vitest case")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn(f"suite on the commit {sha[:9]}: PASSED (3 step(s))", out)
        self.assertNotIn("suite on the parent", out)
        self.assertEqual(out.splitlines()[-1], f"TEST-ONLY EXEMPT {sha} test: one more vitest case -- only test files changed and the suite passes on the commit")

    def test_a_test_only_commit_is_rejected_when_the_suite_fails(self):
        self.r.write("frontend/src/bad.test.ts", self.TS_TEST.replace("toBe(3)", "toBe(4)"))
        self.r.commit("test: a vitest case that fails")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertIn("FAILED (vitest frontend: exit 1)", out)
        self.assertIn("test-only exemption refused: the suite did not pass on the commit", out)
        self.assertNotIn("TEST-ONLY EXEMPT", out)


class LockfileBumpTest(DependencyBumpTest):
    """A lockfile change is a dependency bump only when it moves packages that already exist to other versions."""

    def npm(self, mutate):
        doc = json.loads(json.dumps(self.NPM_B))
        mutate(doc)
        return json.dumps(doc) + "\n"

    def cargo(self, text):
        return text

    def check_lock(self, npm=None, cargo=None):
        if npm is not None:
            self.r.write("pkg/package-lock.json", npm)
        if cargo is not None:
            self.r.write("crate/Cargo.lock", cargo)
        self.r.commit("chore(deps): refresh lockfile")
        return self.run_range()

    def assert_bump(self, **kw):
        code, out = self.check_lock(**kw)
        self.assertEqual(code, 0, out)
        self.assert_exempt(out)

    def assert_not_bump(self, **kw):
        code, out = self.check_lock(**kw)
        self.assertEqual(code, 1, out)
        self.assertNotIn("REFACTOR EXEMPT", out)
        self.assertIn("adds or changes no test", out)

    def test_version_resolved_and_integrity_changes_of_existing_packages_are_a_bump(self):
        self.assert_bump(npm=json.dumps(self.NPM_B) + "\n", cargo=self.CARGO_B)

    def test_a_resolved_url_on_another_host_is_not_a_bump(self):
        self.assert_not_bump(npm=self.npm(lambda d: d["packages"]["node_modules/left-pad"].update(
            {"resolved": "https://evil.example/left-pad/-/left-pad-1.1.0.tgz", "integrity": "sha512-evil"})))

    def test_a_resolved_url_that_names_another_package_or_version_is_not_a_bump(self):
        self.assert_not_bump(npm=self.npm(lambda d: d["packages"]["node_modules/left-pad"].update(
            {"resolved": "https://registry.npmjs.org/other-pkg/-/other-pkg-1.1.0.tgz"})))
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.assert_not_bump(npm=self.npm(lambda d: d["packages"]["node_modules/left-pad"].update(
            {"resolved": "https://registry.npmjs.org/left-pad/-/left-pad-9.9.9.tgz"})))

    def test_a_new_package_is_not_a_bump(self):
        self.assert_not_bump(npm=self.npm(lambda d: d["packages"].update({"node_modules/new-pkg": {
            "version": "1.0.0", "resolved": "https://registry.npmjs.org/new-pkg/-/new-pkg-1.0.0.tgz", "integrity": "sha512-n"}})))
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.assert_not_bump(cargo=self.CARGO_B + '\n[[package]]\nname = "newcrate"\nversion = "1.0.0"\n'
                             'source = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "n"\n')

    def test_a_removed_package_is_not_a_bump(self):
        self.assert_not_bump(npm=self.npm(lambda d: d["packages"].pop("node_modules/left-pad")))

    def test_an_install_script_is_not_a_bump(self):
        self.assert_not_bump(npm=self.npm(lambda d: d["packages"]["node_modules/left-pad"].update({"hasInstallScript": True})))

    def with_install_script_package(self):
        """Put a package with an install script into the base lockfile, as frontend/package-lock.json has with fsevents."""
        fsevents = {"version": "2.3.2", "resolved": "https://registry.npmjs.org/fsevents/-/fsevents-2.3.2.tgz",
                    "integrity": "sha512-fff", "hasInstallScript": True}
        doc = json.loads(json.dumps(self.NPM_A))
        doc["packages"]["node_modules/fsevents"] = fsevents
        self.r.write("pkg/package-lock.json", json.dumps(doc) + "\n")
        self.base = self.r.commit("chore: add a package with an install script")
        after = json.loads(json.dumps(self.NPM_B))
        after["packages"]["node_modules/fsevents"] = dict(fsevents)
        return after

    def test_a_package_with_an_install_script_that_stays_as_it_is_does_not_stop_a_bump(self):
        self.assert_bump(npm=json.dumps(self.with_install_script_package()) + "\n")

    def test_a_changed_package_that_gains_an_install_script_is_not_a_bump(self):
        doc = self.with_install_script_package()
        doc["packages"]["node_modules/left-pad"]["hasInstallScript"] = True
        self.assert_not_bump(npm=json.dumps(doc) + "\n")

    def test_a_changed_package_that_has_an_install_script_is_not_a_bump(self):
        doc = self.with_install_script_package()
        doc["packages"]["node_modules/fsevents"].update({
            "version": "2.3.3", "resolved": "https://registry.npmjs.org/fsevents/-/fsevents-2.3.3.tgz", "integrity": "sha512-ggg"})
        self.assert_not_bump(npm=json.dumps(doc) + "\n")

    def test_another_field_of_a_package_is_not_a_bump(self):
        self.assert_not_bump(npm=self.npm(lambda d: d["packages"]["node_modules/left-pad"].update({"license": "GPL"})))
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.assert_not_bump(npm=self.npm(lambda d: d.update({"lockfileVersion": 2})))

    def test_a_cargo_package_from_another_source_is_not_a_bump(self):
        self.assert_not_bump(cargo=self.CARGO_B.replace(
            'source = "registry+https://github.com/rust-lang/crates.io-index"', 'source = "git+https://example.com/serde"'))

    def test_a_workspace_crate_that_stays_as_it_is_does_not_stop_a_bump(self):
        # demo has no source and does not change; only serde moves.
        self.assertNotIn("source", self.CARGO_B.split('name = "serde"')[0])
        self.assert_bump(cargo=self.CARGO_B)

    def test_a_dependency_list_change_of_a_workspace_crate_is_still_a_bump(self):
        self.assert_bump(cargo=self.CARGO_B.replace('dependencies = ["serde"]', 'dependencies = ["serde 1.0.200"]'))

    def test_a_version_change_of_a_workspace_crate_is_not_a_bump(self):
        self.assert_not_bump(cargo=self.CARGO_B.replace('name = "demo"\nversion = "0.1.0"', 'name = "demo"\nversion = "0.1.1"'))

    def test_a_version_change_of_a_workspace_crate_alone_is_not_a_bump(self):
        self.assert_not_bump(cargo=self.CARGO_A.replace('name = "demo"\nversion = "0.1.0"', 'name = "demo"\nversion = "0.1.1"'))

    def test_a_package_that_loses_its_source_is_not_a_bump(self):
        no_source = self.CARGO_B.replace('source = "registry+https://github.com/rust-lang/crates.io-index"\n', "")
        self.assertNotEqual(no_source, self.CARGO_B)
        self.assert_not_bump(cargo=no_source)

    def test_a_package_with_no_source_before_and_after_is_not_a_bump_when_its_version_moves(self):
        no_source = lambda text: text.replace('source = "registry+https://github.com/rust-lang/crates.io-index"\n', "")
        self.r.write("crate/Cargo.lock", no_source(self.CARGO_A))
        self.base = self.r.commit("chore: vendor serde")
        self.assert_not_bump(cargo=no_source(self.CARGO_B))

    def test_a_package_that_gains_a_source_is_not_a_bump(self):
        self.assert_not_bump(cargo=self.CARGO_B.replace(
            'name = "demo"\nversion = "0.1.0"\n', 'name = "demo"\nversion = "0.1.0"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\n'))

    def test_a_source_that_is_not_text_does_not_crash_the_check(self):
        self.assert_not_bump(cargo=self.CARGO_B.replace(
            'source = "registry+https://github.com/rust-lang/crates.io-index"', 'source = ["registry"]'))

    def test_cargo_lock_bump_ok_answers_for_each_source(self):
        ok = cft.cargo_lock_bump_ok
        self.assertTrue(ok(self.CARGO_A, self.CARGO_B))
        self.assertFalse(ok(self.CARGO_A, self.CARGO_B.replace('name = "demo"\nversion = "0.1.0"', 'name = "demo"\nversion = "0.1.1"')))
        self.assertFalse(ok(self.CARGO_A, self.CARGO_B.replace('source = "registry+https://github.com/rust-lang/crates.io-index"\n', "")))

    def test_an_unreadable_lockfile_is_not_a_bump(self):
        self.assert_not_bump(npm="{not json\n")
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.assert_not_bump(cargo="[[package]\n")

    def test_a_widened_range_in_a_manifest_is_not_a_bump(self):
        self.r.write("pkg/package.json", self.PKG.replace('"^1.0.0"', '"1.0.0 || >=0"'))
        self.r.commit("chore(deps): widen left-pad")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertNotIn("REFACTOR EXEMPT", out)
        m = cft.mask_versions
        self.assertNotEqual(m("package.json", self.PKG), m("package.json", self.PKG.replace('"^1.0.0"', '"1.0.0 || >=0"')))
        self.assertEqual(m("package.json", self.PKG), m("package.json", self.PKG.replace('"^1.0.0"', '"^1.4.0"')))


class GateTestsProtectedTest(unittest.TestCase):
    """The tests of the release pipeline are not covered by the test-only exemption."""

    NAMES = ("verify-release.sh", "verify_release_test.py", "release-checksums.sh", "install-linux-verify.sh",
             "ci-rerun-capacity.sh", "release-notes.sh", "site-dmg-size.sh")

    def test_the_release_pipeline_tests_are_gate_tests(self):
        for name in self.NAMES:
            path = "scripts/tests/" + name
            self.assertIn(path, cft.GATE_TESTS, path)
            self.assertTrue(os.path.isfile(os.path.join(ROOT, path)), path)
            got = dict(cft.test_only_blockers([cft.Change(path)]))
            self.assertIn("gate's own scripts", got[path], path)

    def test_a_test_only_commit_that_changes_a_release_pipeline_test_is_not_exempt(self):
        r = Repo()
        self.addCleanup(r.close)
        r.write("scripts/lib.sh", "add() { echo 1; }\n")
        r.write("scripts/tests/t_add.sh", "exit 0\n")
        base = r.commit("base")
        for name in self.NAMES:
            with self.subTest(name):
                r.sh("git", "reset", "-q", "--hard", base)
                r.write("scripts/tests/" + name, "exit 0\n")
                r.commit("test: adjust " + name)
                code, out = r.check("--range", f"{base}..HEAD")
                self.assertEqual(code, 1, out)
                self.assertIn("is a test of the gate's own scripts", out)
                self.assertNotIn("TEST-ONLY EXEMPT", out)


class PathRuleCutoffTest(unittest.TestCase):
    """Commits at or before PATH_RULE_SINCE (main's head before the path rule) are judged by the earlier rule: only a
    fix: subject or a Fixes-Test trailer selects a commit. Later commits get the path rule. The cutoff is hardcoded, so
    the tests of the earlier rule use this repository's own history (54b73c4, #269, is at or before the cutoff)."""

    SITE = "54b73c45b656dfc6c6c1dd97308159bd3773efd6"

    def setUp(self):
        self.repo = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
        have = subprocess.run(["git", "-C", self.repo, "cat-file", "-e", self.SITE + "^{commit}"], capture_output=True).returncode == 0
        need(self, have, "the commit 54b73c4 of this repository (a full clone)")
        self.work = tempfile.mkdtemp(prefix="fixtest-cutoff-")
        self.addCleanup(shutil.rmtree, self.work, True)

    def real(self, *args):
        p = subprocess.run([sys.executable, SCRIPT, *args, "--workdir", self.work], cwd=self.repo, env=dict(ENV),
                           capture_output=True, text=True, timeout=1800)
        return p.returncode, p.stdout + p.stderr

    def test_the_cutoff_is_mains_head_before_the_path_rule_and_has_no_override(self):
        self.assertEqual(cft.PATH_RULE_SINCE, "efc480d21cf6580895d0054fd65780fa9a0600d9")
        p = subprocess.run([sys.executable, SCRIPT, "--help"], capture_output=True, text=True)
        self.assertNotIn("path-rule-since", p.stdout)
        self.assertTrue(cft.before_path_rule(self.repo, self.SITE))
        self.assertTrue(cft.before_path_rule(self.repo, cft.PATH_RULE_SINCE))
        self.assertFalse(cft.before_path_rule(self.repo, "HEAD"))

    def test_the_website_commit_of_269_passes_under_the_earlier_rule(self):
        code, out = self.real("--range", "54b73c4^..54b73c4", "--plan")
        self.assertEqual(code, 0, out)
        self.assertNotIn("Website: link v0.4.9 downloads", out)
        code, out = self.real("--commit", self.SITE)   # named by hand it is a fix, and it has no test: the check still runs
        self.assertEqual(code, 1, out)

    def test_a_website_commit_after_the_cutoff_fails(self):
        r = Repo()
        self.addCleanup(r.close)
        r.write("website/index.html", "<p>old</p>\n")
        base = r.commit("base")
        r.write("website/index.html", "<p>new</p>\n")
        r.commit("Website: link the downloads")
        code, out = r.check("--range", f"{base}..HEAD")   # this repository does not hold the cutoff commit: the new rule applies
        self.assertEqual(code, 1, out)
        self.assertIn("changes website/index.html", out)
        self.assertIn("adds or changes no test", out)
        self.assertIn("RESULT: FAIL (0 passed, 1 failed", out)

    def test_a_fix_commit_before_the_cutoff_is_still_checked_by_the_earlier_rule(self):
        # db0ab48 is a fix: commit from before the cutoff: the earlier rule still selects it.
        have = subprocess.run(["git", "-C", self.repo, "cat-file", "-e", "db0ab48^{commit}"], capture_output=True).returncode == 0
        need(self, have, "the commit db0ab48 of this repository (a full clone)")
        code, out = self.real("--range", "db0ab48^..db0ab48", "--plan")
        self.assertEqual(code, 0, out)
        self.assertIn("1 commit(s) to check", out)
        self.assertIn("subject starts with fix:", out)

    def test_the_run_failure_grandfather_still_applies(self):
        r = Repo()
        self.addCleanup(r.close)
        r.write("scripts/lib.sh", 'add() { echo $(( $1 + $2 )); }\n')
        r.write("scripts/tests/t_add.sh", '. scripts/lib.sh\n[ "$(add 1 2)" = 3 ] || exit 1\n')
        base = r.commit("base")
        r.write("scripts/lib.sh", 'add() { echo $(( 10#$1 + 10#$2 )); }\n')
        r.write("scripts/tests/t_plus.sh", '. scripts/lib.sh\n[ "$(add 08 1)" = 9 ] || exit 3\n')
        fix = r.commit("fix: accept leading zeros")
        code, out = r.check("--range", f"{base}..HEAD", "--run-failure-since", fix)
        self.assertEqual(code, 0, out)
        self.assertIn("allowed for commits from before the run-failure rule", out)
        code, out = r.check("--range", f"{base}..HEAD", "--run-failure-since", base)
        self.assertEqual(code, 1, out)
        self.assertIn("no test runs and fails on an assertion on the parent", out)


CRATE_TOML = '[package]\nname = "demo"\nversion = "0.1.0"\nedition = "2021"\n'


class RustRepoTest(unittest.TestCase):
    def setUp(self):
        need(self, shutil.which("cargo"), "cargo")
        self.r = Repo()
        self.addCleanup(self.r.close)
        self.target = tempfile.mkdtemp(prefix="fixtest-unit-target-")
        self.addCleanup(shutil.rmtree, self.target, True)
        self.r.write("crate/Cargo.toml", CRATE_TOML)
        self.r.write("crate/src/lib.rs", self.lib("a + b", ""))
        subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=os.path.join(self.r.dir, "crate"), check=True,
                       capture_output=True, env=dict(os.environ, CARGO_TARGET_DIR=self.target))
        self.base = self.r.commit("base")

    @staticmethod
    def lib(body, extra_tests, extra_fns=""):
        return ("pub fn add(a: i32, b: i32) -> i32 { %s }\n%s\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n"
                "    #[test]\n    fn adds() { assert_eq!(add(1, 2), 3); }\n%s}\n") % (body, extra_fns, extra_tests)

    def run_check(self):
        return self.r.check("--range", f"{self.base}..HEAD", env={"CARGO_TARGET_DIR": self.target})

    def test_rust_fix_with_a_failing_test_passes(self):
        # The parent wraps (an assertion fails there); a + b would panic on overflow, which is not an assertion.
        self.r.write("crate/src/lib.rs", self.lib("a.wrapping_add(b)", ""))
        self.base = self.r.commit("feat: wrapping add")
        self.r.write("crate/src/lib.rs", self.lib("a.saturating_add(b)", "\n    #[test]\n    fn saturates() { assert_eq!(add(i32::MAX, 1), i32::MAX); }\n"))
        self.r.commit("fix: adding at the limit saturates")
        code, out = self.run_check()
        self.assertEqual(code, 0, out)
        self.assertIn("rust crate: FAILED", out)
        self.assertIn("failing on the parent: saturates", out)
        self.assertIn("rust crate: PASSED", out)

    DOUBLE_TEST = "\n    #[test]\n    fn doubles() { assert_eq!(double(2), 4); }\n"
    DOUBLE_FN = "pub fn double(a: i32) -> i32 { a * 2 }\n"

    def test_rust_test_that_only_fails_to_compile_on_the_parent_fails_the_check(self):
        self.r.write("crate/src/lib.rs", self.lib("a + b", self.DOUBLE_TEST, self.DOUBLE_FN))
        self.r.commit("fix: add double")
        code, out = self.run_check()
        self.assertEqual(code, 1, out)
        self.assertIn("rust crate: FAILED (does not compile)", out)
        self.assertIn("no test runs and fails on an assertion on the parent", out)

    def test_compile_failure_next_to_a_test_that_runs_and_fails_passes(self):
        # The Rust test does not compile on the parent, and a shell test in the same commit runs there and fails.
        self.r.write("crate/src/lib.rs", self.lib("a + b", self.DOUBLE_TEST, self.DOUBLE_FN))
        self.r.write("scripts/tests/t_double.sh", 'grep -q "pub fn double" crate/src/lib.rs\n')
        self.r.commit("fix: add double, with a script check")
        code, out = self.run_check()
        self.assertEqual(code, 0, out)
        self.assertIn("rust crate: FAILED (does not compile)", out)
        self.assertIn("script scripts/tests/t_double.sh: FAILED", out)
        self.assertIn("PASS  fails on the parent, passes on the fix", out)

    def test_older_commit_with_only_a_compile_failure_keeps_the_earlier_rule(self):
        self.r.write("crate/src/lib.rs", self.lib("a + b", self.DOUBLE_TEST, self.DOUBLE_FN))
        old = self.r.commit("fix: add double")
        code, out = self.r.check("--range", f"{self.base}..HEAD", "--run-failure-since", old,
                                 env={"CARGO_TARGET_DIR": self.target})
        self.assertEqual(code, 0, out)
        self.assertIn("allowed for commits from before the run-failure rule", out)

    def test_rust_test_that_only_panics_in_unwrap_on_the_parent_fails_the_check(self):
        parse = "pub fn parse(s: &str) -> Option<i32> { %s }\n"
        test = "\n    #[test]\n    fn parses() { assert_eq!(parse(\"5\").unwrap(), 5); }\n"
        self.r.write("crate/src/lib.rs", self.lib("a + b", "", parse % "let _ = s; None"))
        self.base = self.r.commit("feat: parse")
        self.r.write("crate/src/lib.rs", self.lib("a + b", test, parse % "s.parse().ok()"))
        self.r.commit("fix: parse numbers")
        code, out = self.run_check()
        self.assertEqual(code, 1, out)
        self.assertIn("rust crate: FAILED", out)
        self.assertIn("no test runs and fails on an assertion on the parent", out)

    def test_rust_test_that_passes_on_the_parent_fails_the_check(self):
        self.r.write("crate/src/lib.rs", self.lib("a + b", "\n    #[test]\n    fn adds_zero() { assert_eq!(add(0, 0), 0); }\n"))
        self.r.commit("fix: zero")
        code, out = self.run_check()
        self.assertEqual(code, 1, out)
        self.assertIn("already pass on the parent", out)


class VitestRepoTest(unittest.TestCase):
    def setUp(self):
        self.nm = os.path.join(ROOT, "frontend", "node_modules")
        need(self, os.path.isdir(os.path.join(self.nm, "vitest")) and shutil.which("npx"), "frontend/node_modules (npm ci) and npx")
        self.r = Repo()
        self.addCleanup(self.r.close)
        self.r.write(".gitignore", "node_modules\n")
        self.r.write("pkg/package.json", '{"name": "pkg", "private": true, "type": "module"}\n')
        self.r.write("pkg/src/add.ts", "export const add = (a: number, b: number) => a + b;\n")
        self.r.write("pkg/src/add.test.ts", "import { expect, test } from 'vitest';\nimport { add } from './add';\ntest('adds', () => expect(add(1, 2)).toBe(3));\n")
        os.symlink(self.nm, os.path.join(self.r.dir, "pkg", "node_modules"))
        self.base = self.r.commit("base")

    def test_vitest_fix(self):
        self.r.write("pkg/src/add.ts", "export const add = (a: number, b: number) => Math.min(a + b, 100);\n")
        self.r.write("pkg/src/cap.test.ts", "import { expect, test } from 'vitest';\nimport { add } from './add';\ntest('caps at 100', () => expect(add(99, 99)).toBe(100));\n")
        self.r.commit("fix: cap the sum")
        code, out = self.r.check("--range", f"{self.base}..HEAD")
        self.assertEqual(code, 0, out)
        self.assertIn("failing on the parent: caps at 100", out)

    def test_vitest_file_that_only_fails_to_load_on_the_parent_fails_the_check(self):
        self.r.write("pkg/src/twice.ts", "export const twice = (a: number) => a * 2;\n")
        self.r.write("pkg/src/twice.test.ts", "import { expect, test } from 'vitest';\nimport { twice } from './twice';\ntest('twice', () => expect(twice(2)).toBe(4));\n")
        self.r.commit("fix: add twice")
        code, out = self.r.check("--range", f"{self.base}..HEAD")
        self.assertEqual(code, 1, out)
        self.assertIn("no test runs and fails on an assertion on the parent", out)

    def test_vitest_test_that_throws_a_type_error_on_the_parent_fails_the_check(self):
        self.r.write("pkg/src/add.ts", "export const add = (a: number, b: number) => a + b;\nexport const half = (a: number) => a / 2;\n")
        self.r.write("pkg/src/half.test.ts", "import { expect, test } from 'vitest';\nimport * as m from './add';\n"
                     "test('halves', () => expect((m as any).half(4)).toBe(2));\n")
        self.r.commit("fix: add half")
        code, out = self.r.check("--range", f"{self.base}..HEAD")
        self.assertEqual(code, 1, out)
        self.assertIn("vitest pkg: FAILED", out)
        self.assertIn("no test runs and fails on an assertion on the parent", out)

    def test_vitest_test_that_passes_on_the_parent_fails_the_check(self):
        self.r.write("pkg/src/add.ts", "export const add = (a: number, b: number) => b + a;\n")
        self.r.write("pkg/src/swap.test.ts", "import { expect, test } from 'vitest';\nimport { add } from './add';\ntest('swaps', () => expect(add(2, 1)).toBe(3));\n")
        self.r.commit("fix: swap")
        code, out = self.r.check("--range", f"{self.base}..HEAD")
        self.assertEqual(code, 1, out)
        self.assertIn("already pass on the parent", out)


class DependabotBumpTest(unittest.TestCase):
    """A commit by dependabot[bot] that changes only dependency versions in a manifest and/or a lockfile (Cargo.toml,
    Cargo.lock, package.json, package-lock.json), whatever the lockfile change is, gets the full suite on both sides
    and is listed as DEPENDABOT EXEMPT. Anything else, or another author, keeps the normal rule."""

    BOT = "49699333+dependabot[bot]@users.noreply.github.com"
    PKG = DependencyBumpTest.PKG
    TOML = DependencyBumpTest.TOML
    NPM_A = DependencyBumpTest.NPM_A
    NPM_B = DependencyBumpTest.NPM_B
    CARGO_A = DependencyBumpTest.CARGO_A
    CARGO_B = DependencyBumpTest.CARGO_B
    CRATES = 'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
    SUITE = "exit 0"
    # A lockfile change that is more than a move: a crate is added and another one dropped (cargo_lock_bump_ok refuses it).
    CARGO_ADD = CARGO_B.replace('dependencies = ["serde"]', 'dependencies = ["serde", "extra"]') + (
        '\n[[package]]\nname = "extra"\nversion = "1.0.0"\n' + CRATES + 'checksum = "ccc"\n')
    CARGO_WITH_GONE = CARGO_A + '\n[[package]]\nname = "gone"\nversion = "1.0.0"\n' + CRATES + 'checksum = "ddd"\n'
    NPM_ADD = json.loads(json.dumps(NPM_B))
    NPM_ADD["packages"]["node_modules/left-pad"]["dependencies"] = {"new-pkg": "^1.0.0"}
    NPM_ADD["packages"]["node_modules/new-pkg"] = {"version": "1.0.0", "resolved": "https://registry.npmjs.org/new-pkg/-/new-pkg-1.0.0.tgz", "integrity": "sha512-n"}
    TOML_BUMP = TOML.replace("1.0.100", "1.0.200")
    PKG_BUMP = PKG.replace("^1.0.0", "^1.4.0").replace("~1.2.3", "~1.3.0")

    def setUp(self):
        self.r = Repo()
        self.addCleanup(self.r.close)
        self.r.write("pkg/package.json", self.PKG)
        self.r.write("pkg/package-lock.json", json.dumps(self.NPM_A) + "\n")
        self.r.write("crate/Cargo.toml", self.TOML)
        self.r.write("crate/Cargo.lock", self.CARGO_A)
        self.r.write("crate/src/lib.rs", "pub fn f() {}\n")
        self.base = self.r.commit("base")

    def commit_as(self, email, message="build(deps): bump the group", name="dependabot[bot]"):
        env = dict(ENV, GIT_AUTHOR_EMAIL=email, GIT_AUTHOR_NAME=name)
        subprocess.run(["git", "add", "-A"], cwd=self.r.dir, env=env, check=True, capture_output=True)
        subprocess.run(["git", "commit", "-q", "-m", message], cwd=self.r.dir, env=env, check=True, capture_output=True)
        return self.r.sh("git", "rev-parse", "HEAD")

    def run_range(self, suite=None, *extra):
        return self.r.check("--range", f"{self.base}..HEAD", "--suite-cmd", suite or self.SUITE, *extra)

    def assert_exempt(self, out, sha, subject="build(deps): bump the group"):
        self.assertIn("dependabot bump: running the full suite", out)
        self.assertIn("DEPENDABOT EXEMPT: no test required", out)
        self.assertIn("1 dependabot-exempt", out)
        self.assertNotIn("REFACTOR EXEMPT", out)
        self.assertEqual(out.splitlines()[-1], f"DEPENDABOT EXEMPT {sha} {subject} -- the suite passes on the parent and on the commit")

    def assert_needs_a_test(self, out, code):
        self.assertEqual(code, 1, out)
        self.assertTrue("adds or changes no test" in out or "already pass on the parent" in out, out)
        self.assertNotIn("DEPENDABOT EXEMPT", out)

    # ---- the author

    def test_author_must_be_exactly_the_dependabot_address(self):
        self.assertEqual(cft.DEPENDABOT_EMAIL, self.BOT)
        ok = cft.dependabot_author
        self.assertTrue(ok((self.BOT,)))
        self.assertTrue(ok((self.BOT, self.BOT)))
        self.assertFalse(ok(()))
        for email in ("t@example.com", "dependabot[bot]@users.noreply.github.com", "49699333+dependabot[bot]@users.noreply.github.com.example.org",
                      "49699333+Dependabot[bot]@users.noreply.github.com", "49699334+dependabot[bot]@users.noreply.github.com",
                      "x49699333+dependabot[bot]@users.noreply.github.com", "49699333+dependabot[bot]@users.noreply.github.com ",
                      "49699333+dependabot[bot]@users.noreply.github.com\n", "support@github.com", ""):
            with self.subTest(email):
                self.assertFalse(ok((email,)))
        self.assertFalse(ok((self.BOT, "t@example.com")))

    def test_the_name_alone_does_not_count_but_the_address_does(self):
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        self.commit_as("t@example.com", "chore: bump the group", name="dependabot[bot]")
        code, out = self.run_range()
        self.assert_needs_a_test(out, code)

    # ---- cargo: exempt

    def test_a_cargo_bump_that_adds_a_crate_is_exempt(self):
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        sha = self.commit_as(self.BOT)
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)

    def test_a_cargo_bump_that_adds_and_drops_crates_is_exempt(self):
        self.r.write("crate/Cargo.lock", self.CARGO_WITH_GONE)
        self.base = self.r.commit("base with a crate")
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        sha = self.commit_as(self.BOT)
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)

    def test_other_dependency_tables_are_exempt(self):
        for label, old, new in (
                ("dev-dependencies", 'tempfile = "3.1"', 'tempfile = "3.9"'),
                ("a table dependency", 'tokio = { version = "1.2", features = ["rt"] }', 'tokio = { version = "1.9", features = ["rt"] }'),
                ("build-dependencies", "[dev-dependencies]", '[build-dependencies]\ncc = "1.0"\n\n[dev-dependencies]'),
                ("a target table", None, None)):
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                if label == "build-dependencies":
                    self.r.write("crate/Cargo.toml", self.TOML.replace(old, new))
                    self.base2 = self.r.commit("add cc")
                    base = self.base2
                    self.r.write("crate/Cargo.toml", self.TOML.replace(old, new).replace('cc = "1.0"', 'cc = "1.1"'))
                elif label == "a target table":
                    text = self.TOML + "\n[target.'cfg(unix)'.dependencies]\nnix = { version = \"0.28\", default-features = false }\n"
                    self.r.write("crate/Cargo.toml", text)
                    base = self.r.commit("add nix")
                    self.r.write("crate/Cargo.toml", text.replace('"0.28"', '"0.32"'))
                else:
                    base = self.base
                    self.r.write("crate/Cargo.toml", self.TOML.replace(old, new))
                self.r.write("crate/Cargo.lock", self.CARGO_ADD)
                sha = self.commit_as(self.BOT)
                code, out = self.r.check("--range", f"{base}..HEAD", "--suite-cmd", self.SUITE)
                self.assertEqual(code, 0, out)
                self.assert_exempt(out, sha)

    def test_a_lockfile_only_cargo_commit_is_exempt(self):
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        sha = self.commit_as(self.BOT)
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)

    # ---- cargo: not exempt

    def test_the_same_cargo_change_by_another_author_needs_a_test(self):
        for email in ("t@example.com", "dependabot[bot]@users.noreply.github.com", "49699333+Dependabot[bot]@users.noreply.github.com",
                      "49699333+dependabot[bot]@users.noreply.github.com.example.org"):
            with self.subTest(email):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.r.write("crate/Cargo.toml", self.TOML_BUMP)
                self.r.write("crate/Cargo.lock", self.CARGO_ADD)
                self.commit_as(email, "chore: bump the group")
                code, out = self.run_range()
                self.assert_needs_a_test(out, code)

    def assert_cargo_change_needs_a_test(self, toml=None, lock=None, extra=None, message="build(deps): bump the group"):
        self.r.write("crate/Cargo.toml", toml if toml is not None else self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", lock if lock is not None else self.CARGO_ADD)
        for path, text in (extra or {}).items():
            self.r.write(path, text)
        self.commit_as(self.BOT, message)
        code, out = self.run_range()
        self.assert_needs_a_test(out, code)

    def test_cargo_changes_that_are_more_than_a_version_need_a_test(self):
        for label, toml in (
                ("a feature", self.TOML_BUMP.replace('["rt"]', '["rt", "fs"]')),
                ("a new dependency", self.TOML_BUMP.replace('tempfile = "3.1"', 'tempfile = "3.1"\nextra = "1.0"')),
                ("a removed dependency", self.TOML_BUMP.replace('tempfile = "3.1"\n', "")),
                ("the package version", self.TOML_BUMP.replace('version = "0.1.0"', 'version = "0.2.0"')),
                ("a path source", self.TOML_BUMP.replace('serde = "1.0.200"', 'serde = { path = "../serde" }')),
                ("a git source", self.TOML_BUMP.replace('serde = "1.0.200"', 'serde = { git = "https://example.com/serde.git" }')),
                ("a version turned into a table with a feature", self.TOML_BUMP.replace('serde = "1.0.200"', 'serde = { version = "1.0.200", features = ["derive"] }')),
                ("a features table", self.TOML_BUMP + '\n[features]\ndefault = []\n'),
                ("a profile", self.TOML_BUMP + '\n[profile.release]\nopt-level = 3\n'),
                ("the edition", self.TOML_BUMP.replace('edition = "2021"', 'edition = "2024"')),
                ("a build script", self.TOML_BUMP.replace('edition = "2021"', 'edition = "2021"\nbuild = "build.rs"')),
                ("an unreadable manifest", "[package\n")):
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.assert_cargo_change_needs_a_test(toml=toml)

    def test_a_cargo_change_with_any_other_file_needs_a_test(self):
        for label, extra in (("a source file", {"crate/src/lib.rs": "pub fn f() { }\n"}),
                             ("a build script", {"crate/build.rs": "fn main() {}\n"}),
                             ("a workflow", {".github/workflows/ci.yml": "name: x\n"}),
                             ("a test file", {"scripts/tests/t.sh": "exit 0\n"}),
                             ("a markdown file", {"CHANGELOG.md": "# x\n"})):
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.assert_cargo_change_needs_a_test(extra=extra)

    def test_a_cargo_file_that_is_added_deleted_or_unreadable_needs_a_test(self):
        self.r.write("crate2/Cargo.toml", self.TOML)
        self.assert_cargo_change_needs_a_test(extra={})
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        os.remove(os.path.join(self.r.dir, "crate", "Cargo.lock"))
        self.commit_as(self.BOT)
        code, out = self.run_range()
        self.assert_needs_a_test(out, code)
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.assert_cargo_change_needs_a_test(lock="version = 3\n[[package\n")

    def test_a_trailer_or_a_named_commit_is_not_exempt(self):
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        sha = self.commit_as(self.BOT, "build(deps): bump the group\n\nFixes-Test: whatever")
        code, out = self.run_range()
        self.assert_needs_a_test(out, code)
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        sha = self.commit_as(self.BOT)
        code, out = self.r.check("--commit", sha, "--suite-cmd", self.SUITE)
        self.assert_needs_a_test(out, code)

    def test_a_failing_suite_refuses_the_exemption(self):
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        self.commit_as(self.BOT)
        code, out = self.run_range("exit 1")
        self.assert_needs_a_test(out, code)
        self.assertIn("refactor exemption refused: the suite did not pass", out)

    def test_a_test_file_in_the_commit_refuses_the_exemption(self):
        self.assert_cargo_change_needs_a_test(extra={"scripts/tests/t_new.sh": "exit 0\n"})

    # ---- npm: exempt

    def test_an_npm_bump_that_adds_a_package_is_exempt(self):
        self.r.write("pkg/package.json", self.PKG_BUMP)
        self.r.write("pkg/package-lock.json", json.dumps(self.NPM_ADD) + "\n")
        sha = self.commit_as(self.BOT)
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)

    def test_an_npm_bump_that_rewrites_dependency_lists_is_exempt(self):
        lock = json.loads(json.dumps(self.NPM_ADD))
        lock["packages"][""]["dependencies"] = {"left-pad": "^1.4.0", "extra": "^2.0.0"}
        lock["packages"]["node_modules/left-pad"]["peerDependencies"] = {"other": ">=1"}
        self.r.write("pkg/package.json", self.PKG_BUMP.replace('"vitest": "~1.3.0"', '"vitest": "~1.3.0", "extra-dev": "^1.0.0"'))
        self.base_before = self.base
        # a new name in package.json is refused (see the tests below); here only versions move in the manifest
        self.r.sh("git", "checkout", "-q", "--", "pkg/package.json")
        self.r.write("pkg/package.json", self.PKG_BUMP)
        self.r.write("pkg/package-lock.json", json.dumps(lock) + "\n")
        sha = self.commit_as(self.BOT)
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)

    def test_a_lockfile_only_npm_commit_is_exempt(self):
        self.r.write("pkg/package-lock.json", json.dumps(self.NPM_ADD) + "\n")
        sha = self.commit_as(self.BOT)
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)

    def test_an_npm_and_a_cargo_bump_together_are_exempt(self):
        self.r.write("pkg/package.json", self.PKG_BUMP)
        self.r.write("pkg/package-lock.json", json.dumps(self.NPM_ADD) + "\n")
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        sha = self.commit_as(self.BOT)
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)

    def test_a_dependabot_bump_the_stricter_rule_takes_stays_a_refactor_exempt_bump(self):
        self.r.write("pkg/package.json", self.PKG_BUMP)
        self.r.write("pkg/package-lock.json", json.dumps(self.NPM_B) + "\n")
        sha = self.commit_as(self.BOT)
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("dependency bump: running the full suite", out)
        self.assertIn("1 refactor-exempt", out)
        self.assertNotIn("DEPENDABOT EXEMPT", out)
        self.assertEqual(out.splitlines()[-1], f"REFACTOR EXEMPT {sha} build(deps): bump the group -- the suite passes on the parent and on the commit")

    def test_the_same_bump_by_a_person_keeps_the_stricter_rule(self):
        self.r.write("pkg/package.json", self.PKG_BUMP)
        self.r.write("pkg/package-lock.json", json.dumps(self.NPM_B) + "\n")
        self.commit_as("t@example.com", name="t")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assertIn("1 refactor-exempt", out)
        self.assertNotIn("dependabot", out)

    # ---- npm: not exempt

    def assert_npm_change_needs_a_test(self, pkg=None, lock=None, extra=None, email=None, message="chore: bump the group"):
        self.r.write("pkg/package.json", pkg if pkg is not None else self.PKG_BUMP)
        self.r.write("pkg/package-lock.json", json.dumps(lock if lock is not None else self.NPM_ADD) + "\n")
        for path, text in (extra or {}).items():
            self.r.write(path, text)
        self.commit_as(email or self.BOT, message)
        code, out = self.run_range()
        self.assert_needs_a_test(out, code)

    def test_npm_changes_that_are_more_than_a_version_need_a_test(self):
        for label, pkg in (
                ("a script", self.PKG_BUMP.replace('"vitest"}', '"vitest run --coverage"}')),
                ("a new dependency name", self.PKG_BUMP.replace('"left-pad": "^1.4.0"', '"left-pad": "^1.4.0", "extra": "^1.0.0"')),
                ("a removed dependency name", self.PKG_BUMP.replace('"left-pad": "^1.4.0"', "")),
                ("a git source", self.PKG_BUMP.replace('"^1.4.0"', '"git+https://example.com/x.git"')),
                ("an alias", self.PKG_BUMP.replace('"^1.4.0"', '"npm:other@^1.0.0"')),
                ("a range with alternatives", self.PKG_BUMP.replace('"^1.4.0"', '"^1.0.0 || >=0"')),
                ("the package version", self.PKG_BUMP.replace('"version": "1.0.0"', '"version": "1.0.1"')),
                ("the package name", self.PKG_BUMP.replace('"name": "pkg"', '"name": "other"')),
                ("a new top-level field", self.PKG_BUMP.replace('"scripts"', '"overrides": {"left-pad": "^1.0.0"}, "scripts"')),
                ("a section moved", self.PKG_BUMP.replace('"devDependencies": {"vitest": "~1.3.0"}', '"optionalDependencies": {"vitest": "~1.3.0"}')),
                ("an unreadable manifest", "{")):
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.assert_npm_change_needs_a_test(pkg=pkg)

    def test_the_same_npm_change_by_another_author_needs_a_test(self):
        for email in ("t@example.com", "dependabot[bot]@users.noreply.github.com", "49699333+DEPENDABOT[bot]@users.noreply.github.com",
                      "49699333+dependabot[bot]@users.noreply.github.com.example.org", "paulovitorjp@users.noreply.github.com"):
            with self.subTest(email):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.assert_npm_change_needs_a_test(email=email)

    def test_an_npm_change_with_any_other_file_needs_a_test(self):
        for label, extra in (("a source file", {"pkg/src/index.ts": "export const a = 1;\n"}),
                             ("a config file", {"pkg/vite.config.ts": "export default {};\n"}),
                             ("a workflow", {".github/workflows/ci.yml": "name: x\n"}),
                             ("a script", {"scripts/tool.py": "print(1)\n"}),
                             ("an npmrc", {"pkg/.npmrc": "ignore-scripts=false\n"})):
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.assert_npm_change_needs_a_test(extra=extra)

    def test_an_unreadable_npm_lockfile_needs_a_test(self):
        self.r.write("pkg/package.json", self.PKG_BUMP)
        self.r.write("pkg/package-lock.json", "{ not json\n")
        self.commit_as(self.BOT)
        code, out = self.run_range()
        self.assert_needs_a_test(out, code)

    def test_a_deleted_or_added_npm_file_needs_a_test(self):
        os.remove(os.path.join(self.r.dir, "pkg", "package-lock.json"))
        self.commit_as(self.BOT)
        code, out = self.run_range()
        self.assert_needs_a_test(out, code)
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.r.write("pkg2/package.json", self.PKG)
        self.r.write("pkg2/package-lock.json", json.dumps(self.NPM_A) + "\n")
        self.commit_as(self.BOT)
        code, out = self.run_range()
        self.assert_needs_a_test(out, code)

    # ---- pull requests

    def pull_request(self, *args):
        return self.r.check("--base-ref", "main", "--head", "HEAD", "--pr-title", "build(deps): bump the group", "--suite-cmd", self.SUITE, *args)

    def test_a_pull_request_of_dependabot_commits_is_exempt_as_a_whole(self):
        self.r.sh("git", "checkout", "-q", "-b", "topic")
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        self.commit_as(self.BOT, "build(deps): bump serde")
        self.r.write("pkg/package.json", self.PKG_BUMP)
        self.r.write("pkg/package-lock.json", json.dumps(self.NPM_ADD) + "\n")
        self.commit_as(self.BOT, "build(deps): bump left-pad")
        code, out = self.pull_request()
        self.assertEqual(code, 0, out)
        self.assertIn("3 dependabot-exempt", out)
        self.assertEqual(out.count("DEPENDABOT EXEMPT: no test required"), 3)
        self.assertIn("== pull request", out)

    def test_a_pull_request_with_a_commit_by_another_author_keeps_that_commit_checked(self):
        # The pull request as a whole is a manifest and lockfile change only, so it is exempt as a whole. The commit
        # by the other author has a build(deps): subject and adds a crate, so it is exempt on its own too.
        self.r.sh("git", "checkout", "-q", "-b", "topic")
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        self.commit_as(self.BOT, "build(deps): bump serde")
        self.r.write("crate/Cargo.lock", self.CARGO_ADD.replace('"ccc"', '"eee"') + '\n[[package]]\nname = "more"\nversion = "1.0.0"\n' + self.CRATES)
        self.commit_as("t@example.com", "build(deps): keep a crate", name="t")
        code, out = self.pull_request()
        self.assertEqual(code, 0, out)
        first, _, rest = out.partition("== pull request")
        self.assertIn("DEPENDABOT EXEMPT: no test required", first)
        self.assertIn("== commit", first)
        self.assertIn("dependency bump commit: running the full suite", first.split("== commit", 2)[2])
        self.assertNotIn("DEPENDABOT EXEMPT: no test required", rest)
        self.assertIn("REFACTOR EXEMPT: no test required", rest)
        self.assertNotIn("adds or changes no test", out)


class PullRequestBumpTest(DependabotBumpTest):
    """The pull request is checked as one change (the squash). When that whole change is a modified manifest
    (dependency versions only) and/or a modified lockfile, it gets the full suite on both sides even when its commits
    are not all by dependabot[bot]. A single commit by another author, a manifest change that is more than a
    dependency version, any other file, a failing suite or a removed test keeps the normal rule."""

    # A later lockfile-only commit by a person that moves an existing crate back (a dependency bump on its own).
    CARGO_ADD_BACK = DependabotBumpTest.CARGO_ADD.replace('"ccc"', '"ddd"')

    def mixed_pull_request(self, follow_lock=None, follow_extra=None, follow_toml=None, title=None, suite=None):
        self.r.sh("git", "checkout", "-q", "-b", "topic")
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        self.commit_as(self.BOT, "build(deps): bump serde")
        self.r.write("crate/Cargo.lock", follow_lock if follow_lock is not None else self.CARGO_ADD_BACK)
        if follow_toml is not None:
            self.r.write("crate/Cargo.toml", follow_toml)
        for path, text in (follow_extra or {}).items():
            self.r.write(path, text)
        head = self.commit_as("t@example.com", "build(deps): regenerate the lockfile", name="t")
        extra = ("--pr-title", title) if title else ()
        code, out = self.r.check("--base-ref", "main", "--head", "HEAD", "--pr-title", title or "build(deps): bump the group",
                                 "--suite-cmd", suite or self.SUITE)
        return code, out, head

    def assert_pr_exempt(self, out, head):
        first, _, rest = out.partition("== pull request")
        self.assertIn("DEPENDABOT EXEMPT: no test required", first)
        self.assertIn("REFACTOR EXEMPT: no test required", first)
        self.assertTrue(rest, out)
        self.assertIn("pull request dependency bump: running the full suite", rest)
        self.assertIn(f"REFACTOR EXEMPT: no test required for {head[:9]}", rest)
        self.assertNotIn("adds or changes no test", out)

    # ---- exempt as a whole

    def test_a_follow_up_lockfile_commit_by_a_person_is_exempt_as_a_whole(self):
        code, out, head = self.mixed_pull_request()
        self.assertEqual(code, 0, out)
        self.assert_pr_exempt(out, head)
        self.assertIn("RESULT: PASS", out)

    def test_a_follow_up_that_adds_a_crate_is_exempt_as_a_whole_when_that_commit_is_exempt_too(self):
        # The follow-up only moves existing crates here; the crate is added by the dependabot commit.
        code, out, head = self.mixed_pull_request(follow_lock=self.CARGO_ADD.replace('"ccc"', '"eee"'))
        self.assertEqual(code, 0, out)
        self.assert_pr_exempt(out, head)

    def test_a_pull_request_by_a_person_only_is_exempt_as_a_whole(self):
        self.r.sh("git", "checkout", "-q", "-b", "topic")
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        head = self.commit_as("t@example.com", "build(deps): bump serde", name="t")
        code, out = self.pull_request()
        _, _, rest = out.partition("== pull request")
        self.assertIn(f"REFACTOR EXEMPT: no test required for {head[:9]}", rest)
        # The single commit by the person has a build(deps): subject, so it is exempt on its own too.
        self.assertEqual(code, 0, out)
        self.assertIn("dependency bump commit: running the full suite", out.partition("== pull request")[0])

    def test_an_npm_pull_request_with_a_follow_up_by_a_person_is_exempt_as_a_whole(self):
        self.r.sh("git", "checkout", "-q", "-b", "topic")
        self.r.write("pkg/package.json", self.PKG_BUMP)
        self.r.write("pkg/package-lock.json", json.dumps(self.NPM_ADD) + "\n")
        self.commit_as(self.BOT, "build(deps): bump left-pad")
        lock = json.loads(json.dumps(self.NPM_ADD))
        lock["packages"]["node_modules/left-pad"]["integrity"] = "sha512-z"
        self.r.write("pkg/package-lock.json", json.dumps(lock) + "\n")
        head = self.commit_as("t@example.com", "build(deps): refresh the lockfile", name="t")
        code, out = self.pull_request()
        self.assertEqual(code, 0, out)
        self.assert_pr_exempt(out, head)

    def test_the_plan_installs_the_tools_for_the_pull_request(self):
        self.mixed_pull_request()
        code, out = self.r.check("--base-ref", "main", "--head", "HEAD", "--pr-title", "build(deps): bump the group", "--plan")
        self.assertEqual(code, 0, out)

    # ---- not exempt as a whole

    def assert_pr_needs_a_test(self, code, out):
        self.assertEqual(code, 1, out)
        _, _, rest = out.partition("== pull request")
        self.assertTrue(rest, out)
        self.assertNotIn("pull request dependency bump", rest)
        self.assertNotIn("EXEMPT: no test required", rest)

    def test_a_code_change_in_the_pull_request_needs_a_test(self):
        for label, extra in (("a source file", {"crate/src/lib.rs": "pub fn f() { }\n"}),
                             ("a build script", {"crate/build.rs": "fn main() {}\n"}),
                             ("a workflow", {".github/workflows/ci.yml": "name: x\n"}),
                             ("an npmrc", {"pkg/.npmrc": "ignore-scripts=false\n"})):
            with self.subTest(label):
                self.r.sh("git", "checkout", "-q", "--detach", self.base)
                for b in self.r.sh("git", "branch", "--list", "topic").split():
                    self.r.sh("git", "branch", "-D", "topic")
                code, out, _ = self.mixed_pull_request(follow_extra=extra)
                self.assert_pr_needs_a_test(code, out)

    def test_a_manifest_change_that_is_more_than_a_version_needs_a_test_as_a_whole(self):
        for label, toml in (
                ("a feature", self.TOML_BUMP.replace('["rt"]', '["rt", "fs"]')),
                ("a new dependency", self.TOML_BUMP.replace('tempfile = "3.1"', 'tempfile = "3.1"\nextra = "1.0"')),
                ("the package version", self.TOML_BUMP.replace('version = "0.1.0"', 'version = "0.2.0"')),
                ("a profile", self.TOML_BUMP + '\n[profile.release]\nopt-level = 3\n')):
            with self.subTest(label):
                self.r.sh("git", "checkout", "-q", "--detach", self.base)
                for b in self.r.sh("git", "branch", "--list", "topic").split():
                    self.r.sh("git", "branch", "-D", "topic")
                code, out, _ = self.mixed_pull_request(follow_toml=toml)
                self.assert_pr_needs_a_test(code, out)

    def test_a_failing_suite_refuses_the_pull_request_exemption(self):
        code, out, _ = self.mixed_pull_request(suite="exit 1")
        self.assertEqual(code, 1, out)
        _, _, rest = out.partition("== pull request")
        self.assertIn("refactor exemption refused: the suite did not pass", rest)
        self.assertNotIn("EXEMPT: no test required", rest)

    def test_a_test_file_change_in_the_pull_request_needs_a_test(self):
        code, out, _ = self.mixed_pull_request(follow_extra={"scripts/tests/t_new.sh": "exit 0\n"})
        self.assert_pr_needs_a_test(code, out)

    def test_a_deleted_test_file_in_the_pull_request_needs_a_test(self):
        self.r.write("scripts/tests/t_old.sh", "exit 0\n")
        self.base = self.r.commit("base with a test")
        self.r.sh("git", "checkout", "-q", "-b", "topic")
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        self.commit_as(self.BOT, "build(deps): bump serde")
        self.r.write("crate/Cargo.lock", self.CARGO_ADD_BACK)
        os.remove(os.path.join(self.r.dir, "scripts", "tests", "t_old.sh"))
        self.commit_as("t@example.com", "build(deps): regenerate the lockfile", name="t")
        code, out = self.pull_request()
        self.assert_pr_needs_a_test(code, out)

    def test_a_single_commit_by_a_person_with_another_subject_still_needs_a_test(self):
        self.r.write("crate/Cargo.toml", self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        self.commit_as("t@example.com", "chore: bump serde", name="t")
        code, out = self.run_range()
        self.assert_needs_a_test(out, code)

    def test_manifest_versions_only(self):
        f = cft.manifest_versions_only
        self.assertTrue(f("Cargo.toml", self.TOML, self.TOML_BUMP))
        self.assertTrue(f("package.json", self.PKG, self.PKG_BUMP))
        self.assertFalse(f("Cargo.toml", self.TOML, self.TOML.replace('version = "0.1.0"', 'version = "0.1.1"')))
        self.assertFalse(f("package.json", self.PKG, self.PKG.replace('"version": "1.0.0"', '"version": "1.0.1"')))
        self.assertFalse(f("Cargo.toml", self.TOML, "["))
        self.assertFalse(f("package.json", self.PKG, "[]"))
        self.assertFalse(f("package.json", "[]", "[]"))


class DepsSubjectCommitTest(PullRequestBumpTest):
    """A single commit by a person whose subject is build(deps): or build(deps-dev): (for example the squash commit
    of such a pull request on main) and whose every changed path is a modified manifest (dependency versions only)
    or a modified lockfile gets the full suite on both sides. Any other subject, a manifest change that is more than
    a dependency version, any other file, a failing suite or a changed or deleted test file keeps the normal rule."""

    PERSON = "t@example.com"

    def person_commit(self, message, toml=None, lock=None, extra=None, remove=()):
        self.r.write("crate/Cargo.toml", toml if toml is not None else self.TOML_BUMP)
        self.r.write("crate/Cargo.lock", lock if lock is not None else self.CARGO_ADD)
        for path, text in (extra or {}).items():
            self.r.write(path, text)
        for path in remove:
            os.remove(os.path.join(self.r.dir, path))
        return self.commit_as(self.PERSON, message, name="t")

    def assert_commit_exempt(self, out, sha):
        self.assertIn("dependency bump commit: running the full suite", out)
        self.assertIn(f"REFACTOR EXEMPT: no test required for {sha[:9]}", out)
        self.assertNotIn("DEPENDABOT EXEMPT", out)

    # ---- exempt

    def test_a_squash_commit_by_a_person_with_a_build_deps_subject_is_exempt(self):
        for subject in ("build(deps): bump serde", "build(deps-dev): bump serde"):
            with self.subTest(subject):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                sha = self.person_commit(subject)
                code, out = self.run_range()
                self.assertEqual(code, 0, out)
                self.assert_commit_exempt(out, sha)

    def test_a_lockfile_only_build_deps_commit_by_a_person_is_exempt(self):
        self.r.write("crate/Cargo.lock", self.CARGO_ADD)
        sha = self.commit_as(self.PERSON, "build(deps): regenerate the lockfile", name="t")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_commit_exempt(out, sha)

    def test_an_npm_build_deps_commit_by_a_person_is_exempt(self):
        self.r.write("pkg/package.json", self.PKG_BUMP)
        self.r.write("pkg/package-lock.json", json.dumps(self.NPM_ADD) + "\n")
        sha = self.commit_as(self.PERSON, "build(deps-dev): bump left-pad", name="t")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_commit_exempt(out, sha)

    def test_the_squash_of_a_mixed_pull_request_is_exempt_on_main(self):
        # The squash commit has the pull request title as its subject and the tree of the pull request head.
        code, out, head = self.mixed_pull_request()
        self.assertEqual(code, 0, out)
        tree = self.r.sh("git", "rev-parse", "HEAD^{tree}")
        self.r.sh("git", "checkout", "-q", "main")
        self.r.sh("git", "read-tree", "-u", "--reset", tree)
        sha = self.commit_as(self.PERSON, "build(deps): bump the group", name="t")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_commit_exempt(out, sha)

    # ---- not exempt

    def test_other_subjects_by_a_person_need_a_test(self):
        for subject in ("fix: bump serde", "fix(deps): bump serde", "chore: bump serde", "chore(deps): bump serde",
                        "build: bump serde", "build(depsx): bump serde", "build(deps-dev2): bump serde"):
            with self.subTest(subject):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.person_commit(subject)
                code, out = self.run_range()
                self.assert_needs_a_test(out, code)
                self.assertNotIn("dependency bump commit", out)

    def test_a_fix_commit_with_a_code_change_needs_a_test(self):
        self.person_commit("fix: bump serde", extra={"crate/src/lib.rs": "pub fn f() { }\n"})
        code, out = self.run_range()
        self.assert_needs_a_test(out, code)

    def test_manifest_changes_that_are_more_than_a_version_need_a_test(self):
        for label, toml in (
                ("a feature", self.TOML_BUMP.replace('["rt"]', '["rt", "fs"]')),
                ("a new dependency", self.TOML_BUMP.replace('tempfile = "3.1"', 'tempfile = "3.1"\nextra = "1.0"')),
                ("a removed dependency", self.TOML_BUMP.replace('tempfile = "3.1"\n', "")),
                ("the package version", self.TOML_BUMP.replace('version = "0.1.0"', 'version = "0.2.0"')),
                ("a profile", self.TOML_BUMP + '\n[profile.release]\nopt-level = 3\n')):
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.person_commit("build(deps): bump serde", toml=toml)
                code, out = self.run_range()
                self.assert_needs_a_test(out, code)

    def test_a_build_deps_commit_with_any_other_file_needs_a_test(self):
        for label, extra in (("a source file", {"crate/src/lib.rs": "pub fn f() { }\n"}),
                             ("a build script", {"crate/build.rs": "fn main() {}\n"}),
                             ("a workflow", {".github/workflows/ci.yml": "name: x\n"}),
                             ("a script", {"scripts/tool.py": "print(1)\n"})):
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.person_commit("build(deps): bump serde", extra=extra)
                code, out = self.run_range()
                self.assert_needs_a_test(out, code)

    def test_a_failing_suite_refuses_the_build_deps_commit(self):
        self.person_commit("build(deps): bump serde")
        code, out = self.run_range("exit 1")
        self.assert_needs_a_test(out, code)
        self.assertIn("refactor exemption refused: the suite did not pass", out)

    def test_a_changed_or_deleted_test_file_refuses_the_build_deps_commit(self):
        self.r.write("scripts/tests/t_old.sh", "exit 0\n")
        self.base = self.r.commit("base with a test")
        self.person_commit("build(deps): bump serde", extra={"scripts/tests/t_old.sh": "# a comment\nexit 0\n"})
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertNotIn("EXEMPT: no test required", out)
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.person_commit("build(deps): bump serde", remove=("scripts/tests/t_old.sh",))
        code, out = self.run_range()
        self.assert_needs_a_test(out, code)

    def test_a_named_commit_or_a_fixes_test_trailer_is_not_exempt(self):
        sha = self.person_commit("build(deps): bump serde\n\nFixes-Test: whatever")
        code, out = self.run_range()
        self.assert_needs_a_test(out, code)
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        sha = self.person_commit("build(deps): bump serde")
        code, out = self.r.check("--commit", sha, "--suite-cmd", self.SUITE)
        self.assert_needs_a_test(out, code)

    def test_a_pull_request_titled_fix_with_a_code_change_needs_a_test_as_a_whole(self):
        code, out, _ = self.mixed_pull_request(follow_extra={"crate/src/lib.rs": "pub fn f() { }\n"}, title="fix: bump serde")
        self.assertEqual(code, 1, out)
        _, _, rest = out.partition("== pull request")
        self.assertTrue(rest, out)
        self.assertNotIn("EXEMPT: no test required", rest)


class WorkflowPinUpdateTest(unittest.TestCase):
    """A change whose every changed path is a modified workflow file under .github/workflows/ and whose every changed
    line is a "uses:" line pinned to a 40-hex commit SHA, naming the same action before and after, with only the SHA
    and the optional trailing comment changed, gets the full suite on the parent and on the commit. Any other changed
    line, a line added or removed, another file, a new or deleted workflow, or a failing suite keeps the normal rule."""

    SHA_A = "683b588c487a69d01f6c6ddf40f036ff682cc2c8"
    SHA_B = "d915a31d3cb64096b97269d1c7dd6373c82e7d31"
    NODE_A = "949feb2413d6458794dcd2491c4babbbce0c15c1"
    NODE_B = "8fccf151e3ba8038c300f83b40c8fd1e94f9c5ce"
    SUITE = "exit 0"
    CI = """\
        name: CI
        on:
          push:
            branches: [main]
          pull_request:
        permissions:
          contents: read
        jobs:
          test:
            runs-on: ubuntu-latest
            steps:
              - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
                with:
                  persist-credentials: false
              - uses: dtolnay/rust-toolchain@SHA_A # master
                with:
                  toolchain: stable
              - uses: dtolnay/rust-toolchain@SHA_A # stable
              - run: cargo test
                env:
                  RUST_BACKTRACE: 1
        """
    E2E = """\
        name: E2E
        on: [push]
        jobs:
          e2e:
            runs-on: ubuntu-latest
            steps:
              - uses: actions/setup-node@NODE_A # v7.1.0
                with:
                  node-version: "22.22.2"
              - run: npm test
        """
    RELEASE = """\
        name: Release
        on: [push]
        jobs:
          release:
            runs-on: ubuntu-latest
            steps:
              - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
              - name: Release
                uses: softprops/action-gh-release@8a0cd651e5b2365bd640854a3fa5dfc70e4875f3 # v3.0.4
                with:
                  draft: false
        """

    def setUp(self):
        self.r = Repo()
        self.addCleanup(self.r.close)
        self.ci = self.CI.replace("SHA_A", self.SHA_A)
        self.e2e = self.E2E.replace("NODE_A", self.NODE_A)
        self.r.write(".github/workflows/ci.yml", self.ci)
        self.r.write(".github/workflows/e2e.yml", self.e2e)
        self.r.write(".github/workflows/release.yaml", self.RELEASE)
        self.r.write("scripts/lib.sh", "add() { echo $(( $1 + $2 )); }\n")
        self.base = self.r.commit("base")

    def run_range(self, suite=None, *extra):
        return self.r.check("--range", f"{self.base}..HEAD", "--suite-cmd", suite or self.SUITE, *extra)

    def bump_ci(self, message="build(deps): bump dtolnay/rust-toolchain", text=None, extra=None):
        self.r.write(".github/workflows/ci.yml", text if text is not None else self.ci.replace(self.SHA_A, self.SHA_B))
        for path, body in (extra or {}).items():
            self.r.write(path, body)
        return self.r.commit(message)

    def assert_exempt(self, out, sha):
        self.assertIn("workflow action pin update: running the full suite", out)
        self.assertIn(f"REFACTOR EXEMPT: no test required for {sha[:9]}", out)
        self.assertIn("refactor-exempt", out)
        self.assertNotIn("adds or changes no test", out)

    def assert_needs_a_test(self, suite=None):
        code, out = self.run_range(suite=suite)
        self.assertEqual(code, 1, out)
        self.assertIn("adds or changes no test", out)
        self.assertNotIn("EXEMPT: no test required", out)
        self.assertNotIn("workflow action pin update", out)
        return out

    # ---- exempt

    def test_a_pin_update_in_one_workflow_is_exempt(self):
        sha = self.bump_ci()
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)
        self.assertEqual(out.splitlines()[-1], f"REFACTOR EXEMPT {sha} build(deps): bump dtolnay/rust-toolchain -- the suite passes on the parent and on the commit")

    def test_the_same_action_in_several_workflows_and_lines_is_exempt(self):
        self.r.write(".github/workflows/ci.yml", self.ci.replace(self.SHA_A, self.SHA_B))
        self.r.write(".github/workflows/e2e.yml", self.e2e + f"      - uses: dtolnay/rust-toolchain@{self.SHA_A} # master\n")
        self.base = self.r.commit("base 2")
        self.r.write(".github/workflows/e2e.yml", self.e2e + f"      - uses: dtolnay/rust-toolchain@{self.SHA_B} # master\n")
        sha = self.r.commit("build(deps): bump dtolnay/rust-toolchain")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)

    def test_a_changed_version_comment_is_exempt(self):
        self.r.write(".github/workflows/e2e.yml", self.e2e.replace(self.NODE_A + " # v7.1.0", self.NODE_B + " # v7.2.0"))
        sha = self.r.commit("build(deps): bump actions/setup-node from 7.1.0 to 7.2.0")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)

    def test_a_comment_that_stays_while_the_sha_moves_is_exempt(self):
        # One workflow names the same action with a comment that does not follow the version.
        self.r.write(".github/workflows/e2e.yml", self.e2e.replace("# v7.1.0", "# v6.4.0"))
        self.base = self.r.commit("base 2")
        self.r.write(".github/workflows/e2e.yml", self.e2e.replace("# v7.1.0", "# v6.4.0").replace(self.NODE_A, self.NODE_B))
        sha = self.r.commit("build(deps): bump actions/setup-node")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)

    def test_a_uses_line_without_a_dash_is_exempt(self):
        self.r.write(".github/workflows/release.yaml", self.RELEASE.replace(
            "8a0cd651e5b2365bd640854a3fa5dfc70e4875f3 # v3.0.4", "4b16ca36ffa01f3b44351ceb81325d21f48602d5 # v3.1.1"))
        sha = self.r.commit("build(deps): bump softprops/action-gh-release from 3.0.4 to 3.1.1")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)

    def test_a_subpath_action_is_exempt(self):
        old = self.ci + "      - uses: github/codeql-action/init@0123456789abcdef0123456789abcdef01234567 # v3\n"
        self.r.write(".github/workflows/ci.yml", old)
        self.base = self.r.commit("base 2")
        self.r.write(".github/workflows/ci.yml", old.replace("0123456789abcdef0123456789abcdef01234567 # v3", "89abcdef0123456789abcdef0123456789abcdef # v3.1"))
        sha = self.r.commit("build(deps): bump github/codeql-action/init")
        code, out = self.run_range()
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, sha)

    def test_any_subject_but_a_trailer_gets_the_pin_update_path(self):
        for message in ("ci: update the toolchain pin", "chore(deps): bump the toolchain", "fix(ci): bump the toolchain"):
            with self.subTest(message):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                sha = self.bump_ci(message)
                code, out = self.run_range()
                self.assertEqual(code, 0, out)
                self.assert_exempt(out, sha)
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        self.bump_ci("build(deps): bump the toolchain\n\nFixes-Test: whatever")
        self.assert_needs_a_test()

    def test_a_named_commit_is_not_exempt(self):
        sha = self.bump_ci()
        code, out = self.r.check("--commit", sha, "--suite-cmd", self.SUITE)
        self.assertEqual(code, 1, out)
        self.assertNotIn("workflow action pin update", out)

    def test_a_pull_request_of_pin_updates_is_exempt_as_a_whole(self):
        self.r.sh("git", "checkout", "-q", "-b", "topic")
        self.r.write(".github/workflows/ci.yml", self.ci.replace(self.SHA_A, self.SHA_B))
        self.r.commit("build(deps): bump dtolnay/rust-toolchain")
        self.r.write(".github/workflows/e2e.yml", self.e2e.replace(self.NODE_A + " # v7.1.0", self.NODE_B + " # v7.2.0"))
        head = self.r.commit("build(deps): bump actions/setup-node")
        code, out = self.r.check("--base-ref", "main", "--head", "HEAD", "--pr-title", "build(deps): bump the actions",
                                 "--suite-cmd", self.SUITE)
        self.assertEqual(code, 0, out)
        _, _, rest = out.partition("== pull request")
        self.assertTrue(rest, out)
        self.assertIn(f"REFACTOR EXEMPT: no test required for {head[:9]}", rest)
        self.assertNotIn("adds or changes no test", out)

    def test_the_plan_installs_the_tools_for_a_pin_update(self):
        self.r.write("frontend/package.json", '{"name": "f", "version": "1.0.0"}\n')
        self.base = self.r.commit("base 2")
        self.bump_ci()
        out_file = os.path.join(self.r.work, "gha-output")
        code, out = self.r.check("--range", f"{self.base}..HEAD", "--plan", env={"GITHUB_OUTPUT": out_file})
        self.assertEqual(code, 0, out)
        with open(out_file) as f:
            self.assertIn("node_dirs=frontend", f.read())

    # ---- refused: the suite

    def test_a_pin_update_is_refused_when_the_suite_fails_on_the_parent(self):
        self.bump_ci()
        code, out = self.run_range(suite="exit 1")
        self.assertEqual(code, 1, out)
        self.assertIn("refactor exemption refused: the suite did not pass on the parent", out)
        self.assertNotIn("EXEMPT: no test required", out)

    def test_a_pin_update_is_refused_when_the_suite_fails_on_the_commit(self):
        self.bump_ci()
        # Passes on the parent (the old pin), fails on the commit (the new pin).
        suite = "! grep -q " + self.SHA_B + " .github/workflows/ci.yml"
        code, out = self.run_range(suite=suite)
        self.assertEqual(code, 1, out)
        self.assertIn("suite on the parent", out)
        self.assertIn("refactor exemption refused: the suite did not pass on the commit", out)
        self.assertNotIn("EXEMPT: no test required", out)

    # ---- refused: another changed line

    def assert_ci_edit_needs_a_test(self, cases):
        for label, text in cases:
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.assertNotEqual(text, self.ci, label)
                self.bump_ci(text=text)
                self.assert_needs_a_test()

    def test_a_pin_update_with_a_changed_run_line_needs_a_test(self):
        bumped = self.ci.replace(self.SHA_A, self.SHA_B)
        self.assert_ci_edit_needs_a_test([
            ("run", bumped.replace("- run: cargo test", "- run: cargo test --all")),
        ])

    def test_a_pin_update_with_a_changed_env_line_needs_a_test(self):
        bumped = self.ci.replace(self.SHA_A, self.SHA_B)
        self.assert_ci_edit_needs_a_test([
            ("env", bumped.replace("RUST_BACKTRACE: 1", "RUST_BACKTRACE: full")),
        ])

    def test_a_pin_update_with_changed_permissions_needs_a_test(self):
        bumped = self.ci.replace(self.SHA_A, self.SHA_B)
        self.assert_ci_edit_needs_a_test([
            ("permissions", bumped.replace("contents: read", "contents: write")),
        ])

    def test_a_pin_update_with_a_changed_name_trigger_or_input_needs_a_test(self):
        bumped = self.ci.replace(self.SHA_A, self.SHA_B)
        self.assert_ci_edit_needs_a_test([
            ("name", bumped.replace("name: CI", "name: CI 2")),
            ("trigger", bumped.replace("branches: [main]", "branches: [main, dev]")),
            ("with", bumped.replace("toolchain: stable", "toolchain: beta")),
            ("with of the pinned step", bumped.replace("persist-credentials: false", "persist-credentials: true")),
        ])

    def test_an_added_or_removed_line_needs_a_test(self):
        bumped = self.ci.replace(self.SHA_A, self.SHA_B)
        self.assert_ci_edit_needs_a_test([
            ("added step", bumped.replace("              - run: cargo test\n", "              - run: cargo test\n              - run: cargo fmt --check\n")),
            ("added blank line", bumped + "\n"),
            ("removed line", bumped.replace("                  persist-credentials: false\n", "")),
            ("removed comment line", bumped.replace("        permissions:\n", "")),
        ])

    def test_a_ref_that_is_not_a_40_hex_sha_needs_a_test(self):
        bumped = self.ci.replace(self.SHA_A, self.SHA_B)
        self.assert_ci_edit_needs_a_test([
            ("tag before", self.ci.replace("dtolnay/rust-toolchain@" + self.SHA_A + " # master", "dtolnay/rust-toolchain@master # master").replace(self.SHA_A, self.SHA_B)),
            ("tag after", bumped.replace("dtolnay/rust-toolchain@" + self.SHA_B + " # stable", "dtolnay/rust-toolchain@stable # stable")),
            ("short sha after", bumped.replace("dtolnay/rust-toolchain@" + self.SHA_B + " # stable", "dtolnay/rust-toolchain@" + self.SHA_B[:12] + " # stable")),
            ("41 hex after", bumped.replace("dtolnay/rust-toolchain@" + self.SHA_B + " # stable", "dtolnay/rust-toolchain@" + self.SHA_B + "a # stable")),
            ("uppercase sha after", bumped.replace("dtolnay/rust-toolchain@" + self.SHA_B + " # stable", "dtolnay/rust-toolchain@" + self.SHA_B.upper() + " # stable")),
            ("major tag before and after", self.ci.replace("@" + self.SHA_A, "@v1").replace("dtolnay/rust-toolchain@v1 # stable", "dtolnay/rust-toolchain@v2 # stable")),
        ])

    def test_a_changed_action_needs_a_test(self):
        bumped = self.ci.replace(self.SHA_A, self.SHA_B)
        self.assert_ci_edit_needs_a_test([
            ("another action", bumped.replace("dtolnay/rust-toolchain@" + self.SHA_B + " # stable", "actions/checkout@" + self.SHA_B + " # stable")),
            ("a subpath added", bumped.replace("dtolnay/rust-toolchain@" + self.SHA_B + " # stable", "dtolnay/rust-toolchain/setup@" + self.SHA_B + " # stable")),
            ("quoted", bumped.replace("uses: dtolnay/rust-toolchain@" + self.SHA_B + " # stable", 'uses: "dtolnay/rust-toolchain@' + self.SHA_B + '" # stable')),
            ("local action", bumped.replace("uses: dtolnay/rust-toolchain@" + self.SHA_B + " # stable", "uses: ./.github/actions/toolchain # stable")),
        ])

    def test_changed_indentation_or_spacing_needs_a_test(self):
        bumped = self.ci.replace(self.SHA_A, self.SHA_B)
        self.assert_ci_edit_needs_a_test([
            ("indentation", bumped.replace("      - uses: dtolnay/rust-toolchain@" + self.SHA_B + " # stable", "        - uses: dtolnay/rust-toolchain@" + self.SHA_B + " # stable")),
            ("spacing after uses:", bumped.replace("uses: dtolnay/rust-toolchain@" + self.SHA_B + " # stable", "uses:  dtolnay/rust-toolchain@" + self.SHA_B + " # stable")),
            ("dash removed", bumped.replace("      - uses: dtolnay/rust-toolchain@" + self.SHA_B + " # stable", "        uses: dtolnay/rust-toolchain@" + self.SHA_B + " # stable")),
        ])

    def test_a_comment_only_change_needs_a_test(self):
        self.bump_ci(text=self.ci.replace(self.SHA_A + " # master", self.SHA_A + " # stable"))
        self.assert_needs_a_test()

    def test_another_file_next_to_a_pin_update_needs_a_test(self):
        for path, body in (
            ("scripts/lib.sh", "add() { echo x; }\n"),
            (".github/dependabot.yml", "version: 2\n"),
            (".github/workflows/sub/ci.yml", self.ci),
            (".github/workflows/notes.md", "notes\n"),
            (".github/actions/toolchain/action.yml", "runs:\n  using: composite\n"),
        ):
            with self.subTest(path):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.bump_ci(extra={path: body})
                code, out = self.run_range()
                self.assertEqual(code, 1, out)
                self.assertNotIn("EXEMPT: no test required", out)
                self.assertNotIn("workflow action pin update", out)

    def test_a_new_or_deleted_workflow_needs_a_test(self):
        self.bump_ci(extra={".github/workflows/new.yml": self.e2e})
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertNotIn("workflow action pin update", out)
        self.r.sh("git", "reset", "-q", "--hard", self.base)
        os.remove(os.path.join(self.r.dir, ".github/workflows/e2e.yml"))
        self.bump_ci()
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertNotIn("workflow action pin update", out)

    def test_a_renamed_workflow_needs_a_test(self):
        self.r.sh("git", "mv", ".github/workflows/e2e.yml", ".github/workflows/e2e2.yml")
        self.bump_ci()
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertNotIn("workflow action pin update", out)

    def test_a_mode_change_needs_a_test(self):
        self.r.write(".github/workflows/ci.yml", self.ci.replace(self.SHA_A, self.SHA_B))
        os.chmod(os.path.join(self.r.dir, ".github/workflows/ci.yml"), 0o755)
        self.r.commit("build(deps): bump dtolnay/rust-toolchain")
        self.assertEqual(self.r.sh("git", "ls-tree", "HEAD", ".github/workflows/ci.yml").split()[0], "100755")
        self.assert_needs_a_test()

    def test_a_workflow_symlink_needs_a_test(self):
        os.remove(os.path.join(self.r.dir, ".github/workflows/e2e.yml"))
        os.symlink("ci.yml", os.path.join(self.r.dir, ".github/workflows/e2e.yml"))
        self.base = self.r.commit("ci: link e2e to ci")
        os.remove(os.path.join(self.r.dir, ".github/workflows/e2e.yml"))
        self.r.write(".github/workflows/e2e.yml", self.ci.replace(self.SHA_A, self.SHA_B))
        self.r.commit("ci: replace the link")
        code, out = self.run_range()
        self.assertEqual(code, 1, out)
        self.assertNotIn("workflow action pin update", out)

    def test_a_pull_request_with_a_pin_update_and_a_run_change_needs_a_test_as_a_whole(self):
        self.r.sh("git", "checkout", "-q", "-b", "topic")
        self.bump_ci()
        self.r.write(".github/workflows/e2e.yml", self.e2e.replace("- run: npm test", "- run: npm run test"))
        self.r.commit("ci: change the e2e command")
        code, out = self.r.check("--base-ref", "main", "--head", "HEAD", "--pr-title", "build(deps): bump the actions",
                                 "--suite-cmd", self.SUITE)
        self.assertEqual(code, 1, out)
        _, _, rest = out.partition("== pull request")
        self.assertTrue(rest, out)
        self.assertNotIn("EXEMPT: no test required", rest)

    # ---- the line rules on their own

    def test_pin_lines_only_answers_for_each_case(self):
        a = "      - uses: actions/checkout@" + self.SHA_A + " # v1\n"
        b = "      - uses: actions/checkout@" + self.SHA_B + " # v2\n"
        self.assertTrue(cft.pin_lines_only(a, b))
        self.assertTrue(cft.pin_lines_only("        uses: actions/checkout@" + self.SHA_A + "\n", "        uses: actions/checkout@" + self.SHA_B + "\n"))
        self.assertFalse(cft.pin_lines_only(a, a))
        self.assertFalse(cft.pin_lines_only(a, b + "      - run: x\n"))
        self.assertFalse(cft.pin_lines_only(a + "      - run: x\n", b + "      - run: y\n"))
        self.assertFalse(cft.pin_lines_only("      - uses: actions/checkout@v1\n", "      - uses: actions/checkout@v2\n"))
        self.assertIsNone(cft.uses_pin("      - uses: ./local@" + self.SHA_A))
        self.assertIsNone(cft.uses_pin("      - uses: docker://alpine@" + self.SHA_A))
        self.assertEqual(cft.uses_pin("      - uses: github/codeql-action/init@" + self.SHA_A + " # v3")[2], "github/codeql-action/init")
        for path in (".github/workflows/ci.yml", ".github/workflows/release.yaml"):
            self.assertTrue(cft.WORKFLOW_PATH_RE.match(path), path)
        for path in (".github/workflows/sub/ci.yml", ".github/dependabot.yml", ".github/workflows/ci.yml.bak", "workflows/ci.yml"):
            self.assertFalse(cft.WORKFLOW_PATH_RE.match(path), path)


    # ---- YAML context of the changed "uses:" line

    def commit_workflow_pair(self, old, new):
        """Commit old as .github/workflows/ci.yml, then new on top; return the first commit (the parent of the change)."""
        self.r.write(".github/workflows/ci.yml", old)
        parent = self.r.commit("chore: workflow fixture")
        self.r.write(".github/workflows/ci.yml", new)
        self.r.commit("build(deps): bump the pin")
        return parent

    def check_pair(self, old, new):
        parent = self.commit_workflow_pair(old, new)
        return self.r.check("--range", f"{parent}..HEAD", "--suite-cmd", self.SUITE)

    def assert_pair_needs_a_test(self, old, new):
        self.assertNotEqual(old, new)
        self.assertTrue(cft.pin_lines_only(old, new), "the line rule alone would accept this pair")
        code, out = self.check_pair(old, new)
        self.assertEqual(code, 1, out)
        self.assertIn("adds or changes no test", out)
        self.assertNotIn("EXEMPT: no test required", out)
        self.assertNotIn("workflow action pin update", out)

    def steps_with(self, body, sha):
        return ("name: CI\n"
                "on: [push]\n"
                "jobs:\n"
                "  test:\n"
                "    runs-on: ubuntu-latest\n"
                "    steps:\n"
                "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1\n"
                + body.replace("SHA", sha))

    def test_a_uses_line_inside_a_run_block_scalar_needs_a_test(self):
        for header in ("|", "|-", "|+"):
            with self.subTest(header):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                body = f"      - run: {header}\n          echo start\n          uses: actions/checkout@SHA # v1\n"
                self.assert_pair_needs_a_test(self.steps_with(body, self.SHA_A), self.steps_with(body, self.SHA_B))

    def test_a_uses_line_inside_a_folded_run_scalar_needs_a_test(self):
        for header in (">", ">-", ">+"):
            with self.subTest(header):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                body = f"      - run: {header}\n          echo start\n          uses: actions/checkout@SHA # v1\n"
                self.assert_pair_needs_a_test(self.steps_with(body, self.SHA_A), self.steps_with(body, self.SHA_B))

    def test_a_uses_line_inside_an_env_block_scalar_needs_a_test(self):
        body = ("      - run: echo start\n"
                "        env:\n"
                "          SCRIPT: |\n"
                "            uses: actions/checkout@SHA # v1\n")
        self.assert_pair_needs_a_test(self.steps_with(body, self.SHA_A), self.steps_with(body, self.SHA_B))

    def test_a_uses_line_in_a_plain_scalar_continuation_needs_a_test(self):
        for body in ("      - run: echo start\n          uses: actions/checkout@SHA # v1\n",
                     "      - name: start\n        run: echo start\n          uses: actions/checkout@SHA # v1\n"):
            with self.subTest(body):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                self.assert_pair_needs_a_test(self.steps_with(body, self.SHA_A), self.steps_with(body, self.SHA_B))

    def test_a_uses_line_inside_a_quoted_scalar_or_under_another_key_needs_a_test(self):
        cases = {
            "double quoted scalar": "      - run: \"echo start\n          uses: actions/checkout@SHA # v1\n          \"\n",
            "single quoted scalar": "      - run: 'echo start\n          uses: actions/checkout@SHA # v1\n          '\n",
            "with": "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n        with:\n          uses: actions/checkout@SHA # v1\n",
            "env": "      - run: echo start\n        env:\n          uses: actions/checkout@SHA # v1\n",
            "nested under run": "      - run:\n          uses: actions/checkout@SHA # v1\n",
            "job env": None,
        }
        for label, body in cases.items():
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                if body is None:
                    old = "jobs:\n  test:\n    env:\n      uses: actions/checkout@SHA # v1\n    steps:\n      - run: x\n".replace("SHA", self.SHA_A)
                    new = old.replace(self.SHA_A, self.SHA_B)
                else:
                    old, new = self.steps_with(body, self.SHA_A), self.steps_with(body, self.SHA_B)
                self.assert_pair_needs_a_test(old, new)

    def test_a_step_uses_and_a_reusable_workflow_job_uses_are_exempt(self):
        step = self.steps_with("      - name: toolchain\n        uses: dtolnay/rust-toolchain@SHA # master\n", self.SHA_A)
        parent = self.commit_workflow_pair(step, step.replace(self.SHA_A, self.SHA_B))
        code, out = self.r.check("--range", f"{parent}..HEAD", "--suite-cmd", self.SUITE)
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, self.r.sh("git", "rev-parse", "HEAD"))

        self.r.sh("git", "reset", "-q", "--hard", self.base)
        job = ("name: Call\n"
               "on: [push]\n"
               "jobs:\n"
               "  call:\n"
               "    uses: octo/repo/.github/workflows/reuse.yml@SHA # v1\n")
        parent = self.commit_workflow_pair(job.replace("SHA", self.SHA_A), job.replace("SHA", self.SHA_B))
        code, out = self.r.check("--range", f"{parent}..HEAD", "--suite-cmd", self.SUITE)
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, self.r.sh("git", "rev-parse", "HEAD"))

    def test_a_uses_line_after_a_comment_inside_a_flow_collection_needs_a_test(self):
        cases = [
            ("sequence comment", "[", "]", "# ]"),
            ("mapping comment", "{", "}", "# }"),
            ("inline sequence comment", "[", "]", 'x, # ] [ { \' "'),
            ("inline mapping comment", "{", "}", 'x: y, # } [ { \' "'),
        ]
        for label, opening, closing, comment in cases:
            with self.subTest(label):
                self.r.sh("git", "reset", "-q", "--hard", self.base)
                body = "\n".join([
                    "      - name: x",
                    f"        with: {opening}",
                    f"          {comment}",
                    "        uses: actions/checkout@SHA # v1",
                    f"          {closing}",
                    "      - uses: dtolnay/rust-toolchain@3d3c42e5aac5ba805825da76410c181273ba90b1",
                    "",
                ])
                old = self.steps_with(body, self.SHA_A)
                new = self.steps_with(body, self.SHA_B)
                self.assert_pair_needs_a_test(old, new)

    def test_a_pin_update_after_a_closed_flow_collection_with_comments_is_exempt(self):
        body = "\n".join([
            "      - name: x",
            "        with: [",
            '          # ] } [ { "',
            '          "quoted # value", plain#value]',
            "      - uses: dtolnay/rust-toolchain@SHA # master",
            "",
        ])
        old = self.steps_with(body, self.SHA_A)
        new = self.steps_with(body, self.SHA_B)
        code, out = self.check_pair(old, new)
        self.assertEqual(code, 0, out)
        self.assert_exempt(out, self.r.sh("git", "rev-parse", "HEAD"))

    def test_workflow_uses_lines_names_only_step_and_job_uses_entries(self):
        text = self.steps_with(
            "      - run: |\n          uses: actions/checkout@SHA\n"
            "      - run: >-\n          uses: actions/checkout@SHA\n"
            "      - run: echo\n          uses: actions/checkout@SHA\n"
            "      - name: toolchain\n        uses: dtolnay/rust-toolchain@SHA\n"
            "      - uses: actions/checkout@SHA\n        with:\n          uses: actions/checkout@SHA\n",
            self.SHA_A)
        lines = text.split("\n")
        got = sorted(cft.workflow_uses_lines(text))
        self.assertEqual([lines[i].strip() for i in got],
                         ["- uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1",
                          "uses: dtolnay/rust-toolchain@" + self.SHA_A,
                          "- uses: actions/checkout@" + self.SHA_A])
        job = "jobs:\n  call:\n    uses: octo/repo/.github/workflows/reuse.yml@" + self.SHA_A + "\n"
        self.assertEqual(cft.workflow_uses_lines(job), {2})
        for f in sorted(__import__("glob").glob(os.path.join(ROOT, ".github", "workflows", "*.yml"))):
            with open(f) as fh:
                body = fh.read()
            found = cft.workflow_uses_lines(body)
            uses = [i for i, line in enumerate(body.split("\n")) if cft.uses_pin(line)]
            self.assertTrue(set(uses) <= found, f)


if __name__ == "__main__":
    unittest.main(verbosity=2)
