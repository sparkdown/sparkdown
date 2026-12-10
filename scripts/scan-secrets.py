#!/usr/bin/env python3
"""Scan text files (gate output, CI logs) for signing secrets.

Looks for:
  1. a private-key header ("-----BEGIN ... PRIVATE KEY-----");
  2. the header line of a minisign / rsign encrypted secret key, in plain text
     or as the base64 text that TAURI_SIGNING_PRIVATE_KEY holds;
  3. the body of a minisign secret key (base64 that starts with RWRTY0Iy);
  4. TAURI_SIGNING_PRIVATE_KEY or TAURI_SIGNING_PRIVATE_KEY_PASSWORD set to a
     value that is not masked (a masked value is ***, empty, a placeholder or a
     variable reference).

A hit is reported as "path:line: possible signing secret (pattern N)". The
matched text is never printed.

Usage: scan-secrets.py PATH [PATH ...]    (directories are scanned recursively)
       scan-secrets.py --stdin
Exit status: 0 nothing found, 1 something found, 2 usage error.
"""
import os
import re
import sys

PATTERNS = [
    (1, re.compile(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY[A-Z ]*-----")),
    (2, re.compile(r"comment: (?:rsign|minisign) encrypted secret key")),
    (2, re.compile(r"dW50cnVzdGVkIGNvbW1lbnQ6IHJzaWduIGVuY3J5cHRlZCBzZWNyZXQga2V5")),
    (2, re.compile(r"dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIGVuY3J5cHRlZCBzZWNyZXQga2V5")),
    (3, re.compile(r"RWRTY0Iy[A-Za-z0-9+/=]{60,}")),
]
ENV = re.compile(r"TAURI_SIGNING_PRIVATE_KEY(_PASSWORD)?[ \t]*[:=][ \t]*[\"']?([^\s\"']*)")
PLACEHOLDERS = {"", "set", "unset", "empty", "none", "null", "redacted", "masked", "<redacted>", "(set)", "(empty)"}
ANSI = re.compile("\x1b\\[[0-9;]*[A-Za-z]")


def env_value_is_secret(value, is_password):
    v = value.strip()
    if v.lower() in PLACEHOLDERS or set(v) <= {"*"}:
        return False
    if v[0] in "$<({%@":
        return False
    if is_password:
        return True
    return len(v) >= 16 and re.fullmatch(r"[A-Za-z0-9+/=_-]+", v) is not None


def scan_text(text, name):
    hits = []
    for n, raw in enumerate(text.splitlines(), 1):
        line = ANSI.sub("", raw)
        found = None
        for ident, rx in PATTERNS:
            if rx.search(line):
                found = ident
                break
        if found is None:
            for m in ENV.finditer(line):
                if env_value_is_secret(m.group(2), bool(m.group(1))):
                    found = 4
                    break
        if found is not None:
            hits.append((name, n, found))
    return hits


def scan_path(path):
    with open(path, "rb") as f:
        data = f.read()
    return scan_text(data.decode("utf-8", errors="replace"), path)


def walk(paths):
    for p in paths:
        if os.path.isdir(p):
            for root, _dirs, files in os.walk(p):
                for fn in sorted(files):
                    yield os.path.join(root, fn)
        else:
            yield p


def main(argv):
    args = argv[1:]
    hits = []
    if args == ["--stdin"]:
        hits = scan_text(sys.stdin.read(), "<stdin>")
    elif args and not args[0].startswith("-"):
        for path in walk(args):
            try:
                hits += scan_path(path)
            except OSError as e:
                print(f"error: cannot read {path}: {e.strerror}", file=sys.stderr)
                return 2
    else:
        print(__doc__, file=sys.stderr)
        return 2
    for name, n, ident in hits:
        msg = f"{name}:{n}: possible signing secret (pattern {ident})"
        print(msg)
        if os.environ.get("GITHUB_ACTIONS") == "true":
            print(f"::error file={name},line={n},title=Signing secret::possible signing secret in output (pattern {ident})")
    if hits:
        print(f"{len(hits)} line(s) look like a signing secret; the values are not shown", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
