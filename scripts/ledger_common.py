"""Shared checks for the release ledger docs/release-ledger.tsv.

The ledger is append-only: a new version of the file must start with the old
version, byte for byte, so existing lines cannot change or disappear. Every
line has the four columns date, actor, decision, evidence, separated by tabs;
the date is ISO 8601 with a time zone; no cell is empty.

Used by scripts/ledger-check.py (CI) and scripts/ledger-append.py.
"""
import re

HEADER = "date\tactor\tdecision\tevidence"
COLUMNS = HEADER.split("\t")
DEFAULT_PATH = "docs/release-ledger.tsv"
# The Strict release gate workflow writes its PASS rows to DEFAULT_PATH on this
# branch (only that file is on it), so main does not move after a gate run.
GATE_LEDGER_BRANCH = "release-gate-ledger"
# 2026-12-09T20:54:04-06:00 or ...Z
DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$")


def check_format(data):
    """Return a list of problems with the ledger bytes (empty = fine)."""
    problems = []
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        return ["the ledger is not UTF-8"]
    if not text:
        return ["the ledger is empty; it needs at least the header line"]
    if not text.endswith("\n"):
        problems.append("the last line has no newline")
    if "\r" in text:
        problems.append("the ledger has carriage returns (use LF line endings)")
    lines = text.split("\n")
    if lines[-1] == "":
        lines = lines[:-1]
    if lines[0] != HEADER:
        problems.append(f"line 1 must be the header {HEADER!r}")
    for n, line in enumerate(lines[1:], start=2):
        cells = line.split("\t")
        if len(cells) != len(COLUMNS):
            problems.append(f"line {n} has {len(cells)} columns, expected {len(COLUMNS)}")
            continue
        for name, cell in zip(COLUMNS, cells):
            if not cell.strip():
                problems.append(f"line {n}: {name} is empty")
            elif cell != cell.strip():
                problems.append(f"line {n}: {name} starts or ends with a space")
        if cells[0].strip() and not DATE_RE.match(cells[0]):
            problems.append(f"line {n}: date {cells[0]!r} is not ISO 8601 with a time zone, like 2026-12-09T20:54:04-06:00")
    return problems


def check_append_only(old, new):
    """Return a list of problems when new does not start with old (old None = no earlier ledger)."""
    if old is None:
        return []
    if new.startswith(old):
        if old and not old.endswith(b"\n") and len(new) > len(old):
            return ["the old last line has no newline, so nothing can be appended after it"]
        return []
    old_lines = old.decode("utf-8", "replace").split("\n")
    new_lines = new.decode("utf-8", "replace").split("\n")
    for n, (a, b) in enumerate(zip(old_lines, new_lines), start=1):
        if a != b:
            return [f"line {n} changed or was removed; the ledger is append-only, add a new row instead (one that says which earlier row it corrects)"]
    return ["lines were removed from the end of the ledger; it is append-only"]
