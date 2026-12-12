#!/usr/bin/env python3
"""Tests that the patterns in scripts/check-fix-tests.py run in linear time.

Four patterns in the checker took time quadratic in the length of their input:
the trailer pattern (read with re.search) and the three patterns that read
vitest list and cargo test --list output (read with re.match). Each pattern is
read from the checker source and run the way the checker runs it, and also with
re.search, on inputs of about 16k and 64k characters that make the old patterns
slow. Each run must finish well under a bound that the old patterns pass by a
wide margin. The results of the patterns on ordinary input are checked too.

Run: python3 scripts/tests/check_fix_tests_linear_test.py
"""
import importlib.util
import os
import re
import sys
import time
import unittest

sys.dont_write_bytecode = True
HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
SCRIPT = os.path.join(ROOT, "scripts", "check-fix-tests.py")
spec = importlib.util.spec_from_file_location("check_fix_tests", SCRIPT)
cft = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cft)

# Seconds of CPU time allowed for one run on a 64k-character input. The old patterns need
# several seconds there; the linear-time patterns need well under a millisecond.
BOUND = 0.5
SIZES = (16000, 64000)


def source_patterns():
    """The four patterns, as written in the checker source."""
    with open(SCRIPT) as f:
        src = f.read()
    trailer = re.search(r'm = re\.search\(r"(\^.*?)\*" \+ re\.escape\(name\) \+ r"(:\[ \\t\]\*\(\.\*\?\)\[ \\t\]\*\$)"', src)
    vitest = re.search(r'if re\.match\(r"(.+?)", line\):\n\s+names\[\("vitest"', src)
    running = re.search(r'm = re\.match\(r"((?:\(\?<!\\s\))?\\s\*\(\?:Running.+?)", line\)', src)
    cargo = re.search(r'm = re\.match\(r"(.+?: test\$)", line\)', src)
    found = {"trailer": trailer, "vitest": vitest, "running": running, "cargo": cargo}
    missing = [k for k, v in found.items() if v is None]
    if missing:
        raise AssertionError("pattern not found in the checker source: " + ", ".join(missing))
    return {
        "trailer": trailer.group(1) + "*" + re.escape("No-Test-Reason") + trailer.group(2),
        "vitest": vitest.group(1),
        "running": running.group(1),
        "cargo": cargo.group(1),
    }


PATTERNS = source_patterns()
FLAGS = {"trailer": re.I | re.M}
# How the checker runs each pattern.
USED_AS = {"trailer": "search", "vitest": "match", "running": "match", "cargo": "match"}
INPUTS = {
    "trailer": [("lines of line breaks", lambda n: "\n" * n + "x"),
                ("line breaks and spaces", lambda n: "\n " * (n // 2) + "x")],
    "vitest": [("dots", lambda n: "." * n)],
    "running": [("tabs", lambda n: "\t" * n), ("spaces", lambda n: " " * n + "x")],
    # Many short words: (?<!\S)(\S.*): test$ is quadratic under search (one start per word).
    "cargo": [("letters", lambda n: "a" * n), ("dots", lambda n: "." * n),
              ("words", lambda n: " ".join(["a"] * (n // 2)))],
}


def cpu_seconds(fn):
    best = None
    for _ in range(2):
        t = time.process_time()
        fn()
        dt = time.process_time() - t
        best = dt if best is None else min(best, dt)
    return best


class LinearTimePatternsTest(unittest.TestCase):
    def check(self, key, meth, label, make):
        rx = re.compile(PATTERNS[key], FLAGS.get(key, 0))
        for n in SIZES:
            s = make(n)
            dt = cpu_seconds(lambda: getattr(rx, meth)(s))
            self.assertLess(dt, BOUND, f"{key} pattern, re.{meth}, {label}, {len(s)} characters: "
                                      f"{dt:.3f} s of CPU time, bound {BOUND} s")

    def test_each_pattern_runs_in_linear_time_as_the_checker_uses_it(self):
        for key, inputs in INPUTS.items():
            for label, make in inputs:
                with self.subTest(pattern=key, input=label):
                    self.check(key, USED_AS[key], label, make)

    def test_each_pattern_runs_in_linear_time_with_search(self):
        for key, inputs in INPUTS.items():
            for label, make in inputs:
                with self.subTest(pattern=key, input=label):
                    self.check(key, "search", label, make)

    def test_trailer_values_are_unchanged(self):
        cases = [
            ("No-Test-Reason: only docs\n", "only docs"),
            ("  - No-Test-Reason:   spaced  \n", "spaced"),
            ("> * NO-TEST-REASON: quoted", "quoted"),
            ("\t*-> No-Test-Reason:\tx\t", "x"),
            ("\xa0No-Test-Reason: nbsp", "nbsp"),
            ("body\n\nNo-Test-Reason:\n", ""),
            ("No-Test-Reason", None),
            ("x No-Test-Reason: not at line start", None),
            ("", None),
        ]
        for msg, want in cases:
            with self.subTest(message=msg):
                self.assertEqual(cft.trailer(msg, "No-Test-Reason"), want)

    def test_cargo_list_names_are_unchanged(self):
        out = ("   Running unittests src/lib.rs (target/debug/deps/app-1234)\n"
               "adds: test\n"
               "tests::adds: test\n"
               "   Doc-tests app\n"
               "src/lib.rs - add (line 4): test\n"
               "src/lib.rs - add (line 9): test\n"
               "   Running tests/cli.rs (target/debug/deps/cli-99)\n"
               "runs: test\n"
               "12 tests, 0 benchmarks\n")
        names = cft.parse_cargo_list(out)
        self.assertEqual(names[("rust", "unittests src/lib.rs: adds")], 1)
        self.assertEqual(names[("rust", "unittests src/lib.rs: tests::adds")], 1)
        self.assertEqual(names[("rust", "app: src/lib.rs - add")], 2)
        self.assertEqual(names[("rust", "tests/cli.rs: runs")], 1)
        self.assertEqual(sum(names.values()), 5)


if __name__ == "__main__":
    unittest.main()
