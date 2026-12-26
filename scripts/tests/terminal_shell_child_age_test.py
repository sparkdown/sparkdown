#!/usr/bin/env python3
"""Windows shell-child age check: reused parent pids must not count as busy.

The Quit / Close Folder busy probe on Windows used to treat any Toolhelp
process whose th32ParentProcessID equalled the shell pid as a running job.
Windows keeps that parent pid after the real parent exits and reuses pids, so
an older system process can look like the shell's child. The fix compares
creation times from NtQuerySystemInformation(SystemProcessInformation) and
ignores candidates that are older than the shell.

This script holds the pure decision table (so the rule is checked on every
OS) and asserts that src-tauri/src/terminal.rs implements it. On the parent
of the fix, first_child_name matched on parent pid alone, so the source
assertions fail there and pass with the fix (see docs/fix-tests.md).
Rust unit tests cover the same rule on the fix commit, but they do not
compile on the parent, and check-fix-tests requires a test that runs and
fails an assertion there — so this script stays.

Run: python3 scripts/tests/terminal_shell_child_age_test.py
"""
from __future__ import annotations

import os
import pathlib
import re
import sys
import unittest


def is_real_child(parent_created, child_created):
    if parent_created is None or child_created is None:
        return False
    return child_created >= parent_created


def strip_exe(name: str) -> str:
    if name.lower().endswith(".exe"):
        return name[:-4]
    return name


def shell_child(parent, parent_created, procs):
    """Mirror of terminal::shell_child: Idle | (Busy, name) | Unchecked."""
    saw = False
    for pid, ppid, name, created in procs:
        if ppid != parent or pid == parent:
            continue
        saw = True
        if is_real_child(parent_created, created):
            return ("Busy", strip_exe(name))
    if saw and parent_created is None:
        return ("Unchecked", None)
    return ("Idle", None)


class ShellChildAge(unittest.TestCase):
    def test_decision_table(self):
        self.assertTrue(is_real_child(1000, 1000))
        self.assertTrue(is_real_child(1000, 1100))
        self.assertFalse(is_real_child(1000, 50))
        self.assertFalse(is_real_child(1000, None))
        self.assertFalse(is_real_child(None, 1100))
        self.assertFalse(is_real_child(None, None))

        reuse = [
            (10, 4, "pwsh.exe", 1000),
            (692, 10, "csrss.exe", 50),
        ]
        self.assertEqual(shell_child(10, 1000, reuse), ("Idle", None))

        with_node = reuse + [(12, 10, "node.EXE", 1100)]
        self.assertEqual(shell_child(10, 1000, with_node), ("Busy", "node"))

        unread = [
            (10, 4, "pwsh.exe", 1000),
            (692, 10, "csrss.exe", None),
        ]
        self.assertEqual(shell_child(10, 1000, unread), ("Idle", None))
        self.assertEqual(shell_child(10, None, unread), ("Unchecked", None))

    def test_rust_wires_creation_times(self):
        root = pathlib.Path(
            os.environ.get(
                "ROOT",
                pathlib.Path(__file__).resolve().parents[2],
            )
        )
        src = (root / "src-tauri" / "src" / "terminal.rs").read_text()
        # On the parent commit these names are absent: busy = any ppid match.
        for needle in (
            "fn is_real_child",
            "fn shell_child",
            "NtQuerySystemInformation",
            "SystemProcessInformation",
            "vec![0u64;",
        ):
            if needle not in src:
                self.fail(
                    f"terminal.rs still treats any Toolhelp parent-pid match "
                    f"as a shell child (missing {needle!r})"
                )
        # Do not special-case a process by name; any older pid can collide.
        if re.search(r"(?i)\bcsrss\b", src):
            self.fail("terminal.rs special-cases a process by name")


if __name__ == "__main__":
    unittest.main()
