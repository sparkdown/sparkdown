"""Pieces of the macOS E2E driver (e2e/macos/run.py) that need no macOS, so a test can run them.

wait_windows / two_windows: wait on a yes/no answer about the window list, then read the list.
RefusalCounter: count the calls System Events refuses (osascript has no accessibility access)."""
import time

REFUSAL = "not allowed assistive access"


def wait_windows(list_windows, ok, secs=20, step=0.5, sleep=time.sleep, clock=time.time):
    """Poll until `ok(windows)` is true for a non-empty window list, or `secs` pass. The wait is on
    that yes/no answer only; the result is always list_windows() read afterwards, so a caller can
    iterate it. (A `... and windows()` predicate returns False when the test fails, and a caller that
    then calls set() on it raises TypeError instead of reporting the windows it saw.)"""
    end = clock() + secs
    while clock() < end:
        ws = list_windows()
        if ws and ok(ws):
            break
        sleep(step)
    return list(list_windows())


def two_windows(list_windows, count_procs, want, secs=20, step=0.5, sleep=time.sleep, clock=time.time):
    """The two-windows check: exactly the titles in `want` are open, in one app process."""
    w = wait_windows(list_windows, lambda ws: want <= set(ws), secs, step, sleep, clock)
    n = count_procs()
    if set(w) == want and n == 1:
        return "PASS", f"windows={w}; app processes={n}"
    return "FAIL", f"windows={w}; app processes={n}"


class AccessRefused(RuntimeError):
    """System Events refused osascript: the rest of the run cannot drive the app."""


class RefusalCounter:
    def __init__(self):
        self.refused = 0
        self.skipped = 0

    def message(self):
        n, s = self.refused, self.skipped
        text = f"System Events refused {n} call{'' if n == 1 else 's'} ({REFUSAL}); the app cannot be driven"
        if s:
            text += f", so {s} later call{'' if s == 1 else 's'} {'was' if s == 1 else 'were'} skipped"
        return text

    def before_call(self):
        """Once a call was refused, skip later calls and report that as the cause."""
        if self.refused:
            self.skipped += 1
            raise AccessRefused(self.message())

    def after_failed_call(self, stderr):
        """Count a failed osascript call; fail fast on the first one System Events refused."""
        if REFUSAL in (stderr or ""):
            self.refused += 1
            raise AccessRefused(self.message())
