#!/usr/bin/env python3
"""Fail when a workflow or script adds an AUR publish job or step.

The AUR package (packaging/aur/sparkdown-bin) stays unpublished. Local use of
the PKGBUILD is fine: updating its version and checksum, or building it with
makepkg to test it. What is refused, in .github/workflows/* and scripts/*:

  * the AUR host (a git remote, ssh host or URL);
  * a user "aur@" in an ssh address;
  * a publish, deploy, upload, submit or push step or job that names AUR
    (either order, a few words apart), or an action whose name does;
  * generating .SRCINFO (only needed to submit a package);
  * a secret or variable named AUR_..._KEY / _SSH / _TOKEN.

This file and the tests under scripts/tests are not scanned.

Usage: check-no-aur.py [ROOT]      (default: the repository root)
Exit status: 0 clean, 1 a match, 2 usage error.
"""
import os
import re
import sys

VERB = r"(?:publish|deploy|upload|submit|push|release)"
RULES = [
    ("the AUR host", re.compile(r"aur\.archlinux\.org", re.I)),
    ("an aur@ ssh address", re.compile(r"(?<![a-z0-9])aur@", re.I)),
    ("a publish step that names AUR", re.compile(r"\b" + VERB + r"\b(?:\W+\w+){0,3}?\W+aur\b", re.I)),
    ("an AUR step that publishes", re.compile(r"\baur\b(?:\W+\w+){0,3}?\W+" + VERB + r"\b", re.I)),
    ("an AUR publish action", re.compile(r"(?:deploy|publish|release|upload)[-_]aur|aur[-_](?:deploy|publish|releaser|release|upload|action)", re.I)),
    ("a .SRCINFO step", re.compile(r"printsrcinfo|\.SRCINFO", re.I)),
    ("an AUR secret", re.compile(r"\bAUR_[A-Z0-9_]*(?:KEY|SSH|TOKEN|PASSWORD)\b")),
]
SKIP = {"scripts/check-no-aur.py"}


def files(root):
    wf = os.path.join(root, ".github", "workflows")
    if os.path.isdir(wf):
        for fn in sorted(os.listdir(wf)):
            yield os.path.join(".github", "workflows", fn)
    sd = os.path.join(root, "scripts")
    for base, dirs, names in os.walk(sd):
        dirs[:] = sorted(d for d in dirs if d not in ("tests", "__pycache__"))
        for fn in sorted(names):
            yield os.path.relpath(os.path.join(base, fn), root)


def scan(root):
    hits = []
    for rel in files(root):
        if rel in SKIP:
            continue
        try:
            with open(os.path.join(root, rel), encoding="utf-8", errors="replace") as f:
                lines = f.read().splitlines()
        except OSError:
            continue
        for n, line in enumerate(lines, 1):
            for label, rx in RULES:
                if rx.search(line):
                    hits.append((rel, n, label))
                    break
    return hits


def main(argv):
    if len(argv) > 2:
        print(__doc__, file=sys.stderr)
        return 2
    root = argv[1] if len(argv) == 2 else os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
    hits = scan(root)
    for rel, n, label in hits:
        print(f"{rel}:{n}: AUR publishing is off, found {label}")
        if os.environ.get("GITHUB_ACTIONS") == "true":
            print(f"::error file={rel},line={n},title=AUR::AUR publishing is off ({label})")
    if hits:
        print("error: a workflow or script adds an AUR publish job or step", file=sys.stderr)
        return 1
    print("ok: no AUR publish job or step in workflows or scripts")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
