#!/usr/bin/env python3
"""Check that every version field already says <version> (release.sh, before the build).

Releases tag the gated commit itself, so the version bump has to be on main
before the gate runs; release.sh rewrites nothing. Fields: tauri.conf.json,
Cargo.toml [package], Cargo.lock's sparkdown entry, frontend/package.json and
both versions in frontend/package-lock.json. Plain regex and json, so it runs
on the Mac's python3 (no tomllib).

Usage: scripts/check-release-versions.py <version> [repo dir, default .]
Exit 0 when all match, 1 otherwise.
"""
import json
import os
import re
import sys


def found_versions(root):
    def text(p):
        with open(os.path.join(root, p), encoding="utf-8") as f:
            return f.read()
    found = {"src-tauri/tauri.conf.json": json.loads(text("src-tauri/tauri.conf.json")).get("version")}
    m = re.search(r'^\[package\]\n(?:(?!^\[).*\n)*?^version = "([^"]+)"', text("src-tauri/Cargo.toml"), re.M)
    found["src-tauri/Cargo.toml"] = m.group(1) if m else None
    m = re.search(r'^name = "sparkdown"\nversion = "([^"]+)"', text("src-tauri/Cargo.lock"), re.M)
    found["src-tauri/Cargo.lock (sparkdown)"] = m.group(1) if m else None
    found["frontend/package.json"] = json.loads(text("frontend/package.json")).get("version")
    lock = json.loads(text("frontend/package-lock.json"))
    found["frontend/package-lock.json"] = lock.get("version")
    found['frontend/package-lock.json packages[""]'] = (lock.get("packages") or {}).get("", {}).get("version")
    return found


def main(argv):
    if not argv or len(argv) > 2:
        print("usage: scripts/check-release-versions.py <version> [repo dir, default .]", file=sys.stderr)
        return 2
    want, root = argv[0], argv[1] if len(argv) > 1 else "."
    bad = {k: v for k, v in found_versions(root).items() if v != want}
    for k, v in bad.items():
        print(f"error: {k} is at {v}, not {want}", file=sys.stderr)
    if bad:
        print(f"error: bump every version to {want} on main, gate that commit, then release from it", file=sys.stderr)
        return 1
    print(f"ok: every version field is {want}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
