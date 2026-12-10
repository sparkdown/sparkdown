#!/usr/bin/env python3
"""Append one row to the release ledger docs/release-ledger.tsv.

    ledger-append.py --actor NAME --decision TEXT --evidence TEXT [--date ISO] [--file PATH] [--dry-run]

The date defaults to now in Central Time (America/Chicago) with its offset.
Tabs and line breaks in a cell become single spaces. The row is written only
if the ledger is still append-only and well formed afterwards; otherwise
nothing changes. It does not commit or push.
"""
import argparse
import fcntl
import os
import subprocess
import sys
from datetime import datetime
from zoneinfo import ZoneInfo

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ledger_common as lc  # noqa: E402


def clean(cell):
    return " ".join(cell.split())


def main(argv):
    ap = argparse.ArgumentParser(description="Append one row to the release ledger.")
    ap.add_argument("--actor", required=True, help="who decided or did it, e.g. Sparky, Paulo, an agent's name")
    ap.add_argument("--decision", required=True, help="what was decided or done, one line")
    ap.add_argument("--evidence", required=True, help="links or SHAs that show it")
    ap.add_argument("--date", help="ISO 8601 with a time zone (default: now, America/Chicago)")
    ap.add_argument("--file", default=lc.DEFAULT_PATH)
    ap.add_argument("--dry-run", action="store_true", help="print the row, write nothing")
    args = ap.parse_args(argv)

    date = args.date or datetime.now(ZoneInfo("America/Chicago")).isoformat(timespec="seconds")
    row = "\t".join(clean(c) for c in (date, args.actor, args.decision, args.evidence))
    path = args.file
    if not os.path.isabs(path):
        root = subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True).stdout.strip() \
            or os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
        path = os.path.join(root, path)
    if args.dry_run:
        print(row)
        return 0
    with open(path, "r+b") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        old = f.read()
        if old and not old.endswith(b"\n"):
            old += b"\n"
        if not old:
            old = (lc.HEADER + "\n").encode()
        new = old + (row + "\n").encode()
        problems = lc.check_append_only(old, new) + lc.check_format(new)
        if problems:
            for p in problems:
                print(f"ERROR  {p}", file=sys.stderr)
            print("nothing written", file=sys.stderr)
            return 1
        f.seek(0)
        f.write(new)
        f.truncate()
    print(row)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
