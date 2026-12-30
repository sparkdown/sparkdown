#!/bin/bash
# The website download links and the "What's new in X" line name the app
# version in src-tauri/tauri.conf.json, and What's new has an entry for it.
# Run: bash scripts/tests/website-release-version.sh
set -euo pipefail
cd "$(dirname "$0")/../.."

python3 - <<'PY'
import json
import re
import sys
from pathlib import Path

version = json.loads(Path("src-tauri/tauri.conf.json").read_text(encoding="utf-8"))["version"]
index = Path("website/index.html").read_text(encoding="utf-8")
whats = Path("website/whats-new/index.html").read_text(encoding="utf-8")
errors = []

pinned = re.findall(r"releases/download/v(\d+\.\d+\.\d+)/", index)
if not pinned:
    errors.append("website/index.html has no pinned release download links")
for ver in pinned:
    if ver != version:
        errors.append(f"download link points at v{ver}, app version is {version}")

assets = [
    f"SparkDown_{version}_aarch64.dmg",
    f"SparkDown_{version}_x64-setup.exe",
    f"SparkDown_{version}_amd64.deb",
    f"SparkDown_{version}_amd64.AppImage",
]
for name in assets:
    needle = f"releases/download/v{version}/{name}"
    if needle not in index:
        errors.append(f"website/index.html does not link {name}")

m = re.search(r"What's new in (\d+\.\d+\.\d+)", index)
if not m:
    errors.append("website/index.html has no \"What's new in X\" line")
elif m.group(1) != version:
    errors.append(f"home page says What's new in {m.group(1)}, app version is {version}")

anchor = "v" + version.replace(".", "-")
if f'id="{anchor}"' not in whats:
    errors.append(f"What's new has no entry id {anchor}")
if f"releases/tag/v{version}" not in whats:
    errors.append(f"What's new has no link to the v{version} release notes")

if errors:
    for e in errors:
        print(f"FAIL: {e}", file=sys.stderr)
    sys.exit(1)
print(f"website release version {version}: OK")
PY
