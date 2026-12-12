#!/usr/bin/env python3
"""Tests for the macOS E2E driver's window waits, its System Events refusal count and the mcp-isolation
note (e2e/lib/macwait.py, e2e/lib/mcp.py, e2e/macos/run.py).

The window checks must report the windows they saw. A wait whose predicate is `X and windows()`
returns False when X is false, so `set(w)` on the result raised "TypeError: 'bool' object is not
iterable" and the check named no windows.
Run: bash scripts/tests/e2e-macos-wait.sh"""
import pathlib
import re
import sys
import types
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "e2e" / "lib"))

ALPHA = "alpha — SparkDown"
BETA = "beta — SparkDown"
WANT = {ALPHA, BETA}


class FakeClock:
    def __init__(self):
        self.t = 0.0

    def clock(self):
        return self.t

    def sleep(self, s):
        self.t += s


def run_two_windows(lists, procs=1):
    """macwait.two_windows with windows() answering from `lists` in turn (the last one repeats)."""
    import macwait
    fc = FakeClock()
    it = iter(lists)
    last = [lists[-1]]

    def list_windows():
        last[0] = next(it, last[0])
        return list(last[0])

    return macwait.two_windows(list_windows, lambda: procs, WANT, secs=3, step=0.5, sleep=fc.sleep, clock=fc.clock)


class StructuralGuard(unittest.TestCase):
    def test_no_window_wait_predicate_ends_in_windows_call(self):
        src = (ROOT / "e2e" / "macos" / "run.py").read_text(encoding="utf-8")
        bad = [f"line {n}: {line.strip()}" for n, line in enumerate(src.splitlines(), 1)
               if re.search(r"wait_for\(\s*lambda[^\n]*\band\s+windows\(\)", line)]
        self.assertEqual(bad, [], "wait on the yes/no answer only, then read windows() (macwait.wait_windows)")


class WindowWait(unittest.TestCase):
    def test_only_alpha_open_fails_with_the_window_list(self):
        status, detail = run_two_windows([[ALPHA]])
        self.assertEqual((status, detail), ("FAIL", f"windows=['{ALPHA}']; app processes=1"))

    def test_no_windows_fails_with_empty_list(self):
        status, detail = run_two_windows([[]])
        self.assertEqual((status, detail), ("FAIL", "windows=[]; app processes=1"))

    def test_both_windows_pass(self):
        status, detail = run_two_windows([[ALPHA, BETA]])
        self.assertEqual(status, "PASS")
        self.assertIn("app processes=1", detail)

    def test_beta_appearing_later_passes(self):
        status, _ = run_two_windows([[ALPHA], [ALPHA], [ALPHA, BETA]])
        self.assertEqual(status, "PASS")

    def test_two_processes_fail(self):
        status, detail = run_two_windows([[ALPHA, BETA]], procs=2)
        self.assertEqual((status, detail.endswith("app processes=2")), ("FAIL", True))

    def test_wait_windows_always_returns_a_list(self):
        import macwait
        fc = FakeClock()
        for ws in ([], [ALPHA]):
            got = macwait.wait_windows(lambda: list(ws), lambda w: BETA in w, 2, 0.5, fc.sleep, fc.clock)
            self.assertEqual(got, ws)


class Refusals(unittest.TestCase):
    def test_other_errors_are_not_refusals(self):
        import macwait
        c = macwait.RefusalCounter()
        c.after_failed_call('execution error: Can\u2019t get window "x" of process "sparkdown". (-1728)')
        c.before_call()
        self.assertEqual(c.refused, 0)

    def test_first_refusal_fails_fast_and_later_calls_name_it(self):
        import macwait
        c = macwait.RefusalCounter()
        err = "System Events got an error: osascript is not allowed assistive access. (-1728)"
        with self.assertRaises(macwait.AccessRefused) as first:
            c.after_failed_call(err)
        self.assertIn("System Events refused 1 call ", str(first.exception))
        with self.assertRaises(macwait.AccessRefused) as later:
            c.before_call()
        self.assertIn("System Events refused 1 call", str(later.exception))
        self.assertIn("1 later call was skipped", str(later.exception))


class McpIsolationNote(unittest.TestCase):
    def isolation(self, reply, earlier=None):
        import mcp
        fc = FakeClock()
        real = mcp.time
        mcp.time = types.SimpleNamespace(time=fc.clock, sleep=fc.sleep)
        real_context = mcp.context
        mcp.context = lambda exe, folder: reply
        try:
            if earlier is None:
                return mcp.isolation_check("exe", {"gamma": "/tmp/x/gamma"}, lambda *a: None)
            return mcp.isolation_check("exe", {"gamma": "/tmp/x/gamma"}, lambda *a: None, earlier=earlier)
        finally:
            mcp.time = real
            mcp.context = real_context

    NOT_OPEN = (False, "/tmp/x/gamma is not open in SparkDown. Open windows: /tmp/x/alpha [main]")

    def test_gamma_that_was_never_opened_is_named(self):
        status, detail = self.isolation(self.NOT_OPEN)
        self.assertEqual(status, "FAIL")
        self.assertIn("gamma was not opened by an earlier check", detail)

    def test_failed_empty_reuse_is_named(self):
        status, detail = self.isolation((False, "no reply"), {"empty-reuse": "FAIL"})
        self.assertEqual(status, "FAIL")
        self.assertIn("gamma was not opened by an earlier check (empty-reuse: FAIL)", detail)

    def test_other_failure_keeps_its_text(self):
        status, detail = self.isolation((False, "no reply"), {"empty-reuse": "PASS"})
        self.assertEqual(status, "FAIL")
        self.assertNotIn("not opened by an earlier check", detail)
        self.assertIn("gamma: get_context failed: no reply", detail)


class GammaNoteOnly(unittest.TestCase):
    def isolation(self, folders, reply, earlier):
        import mcp
        fc = FakeClock()
        real, real_context = mcp.time, mcp.context
        mcp.time = types.SimpleNamespace(time=fc.clock, sleep=fc.sleep)
        mcp.context = lambda exe, folder: reply
        try:
            return mcp.isolation_check("exe", folders, lambda *a: None, earlier=earlier)
        finally:
            mcp.time, mcp.context = real, real_context

    def test_alpha_and_beta_failures_do_not_get_the_note(self):
        for name in ("alpha", "beta"):
            for reply in ((False, f"/tmp/x/{name} is not open in SparkDown. Open windows: none"), (False, "no reply")):
                status, detail = self.isolation({name: f"/tmp/x/{name}"}, reply, {"empty-reuse": "FAIL"})
                self.assertEqual(status, "FAIL")
                self.assertNotIn("not opened by an earlier check", detail, name)
                self.assertTrue(detail.startswith(f"{name}: get_context failed: "), detail)

    def test_gamma_failure_still_gets_the_note(self):
        status, detail = self.isolation({"gamma": "/tmp/x/gamma"}, (False, "no reply"), {"empty-reuse": "FAIL"})
        self.assertIn("gamma was not opened by an earlier check (empty-reuse: FAIL)", detail)


class SkippedRows(unittest.TestCase):
    def test_remaining_checks_are_fail_skipped(self):
        import macwait
        done = ["two-windows", "one-process-focus"]
        rows = macwait.skipped_rows(done, False, 1)
        ids = [r[0] for r in rows]
        self.assertNotIn("two-windows", ids)
        self.assertEqual(ids[0], "cli-forward-keeps-b")
        self.assertIn("restore", ids)
        self.assertIn("image-paste", ids)
        self.assertNotIn("tmux-nested-pty", ids)
        fails = [r for r in rows if r[0] not in macwait.MANUAL_CHECKS]
        self.assertTrue(fails)
        for cid, status, detail in fails:
            self.assertEqual((status, detail), ("FAIL", "skipped: System Events refused 1 call"), cid)

    def test_tmux_mode_lists_the_tmux_checks(self):
        import macwait
        ids = [r[0] for r in macwait.skipped_rows([], True, 2)]
        for cid in macwait.TMUX_CHECKS + ["must-pass-3-relaunched"]:
            self.assertIn(cid, ids)
        self.assertEqual(macwait.skipped_rows([], True, 2)[0][2], "skipped: System Events refused 2 calls")

    def test_driver_records_the_skipped_rows_on_a_refusal_outside_a_check(self):
        src = (ROOT / "e2e" / "macos" / "run.py").read_text(encoding="utf-8")
        body = src[src.index("def run_main("):]
        self.assertIn("macwait.skipped_rows(", body)


if __name__ == "__main__":
    unittest.main()
