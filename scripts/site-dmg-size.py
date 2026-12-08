#!/usr/bin/env python3
"""Fill the website's "About a N MB macOS DMG" lines with the real size of the
Apple Silicon DMG of the release the site's download links point at.

website/index.html is served as-is by GitHub Pages, so this runs in
.github/workflows/pages.yml before the upload. The version is read from the
pinned download links (releases/download/vX.Y.Z/), and the size comes from
that release's asset list on the GitHub API (no download). Sizes are decimal
MB (1 MB = 1,000,000 bytes), one decimal, as macOS shows file sizes.

Every element with data-dmg-size gets the text "<N> MB"; the text inside it
in the source is the fallback. If the version can't be found or the lookup
fails, the file is left as it is and the fallback stays. The script never
fails the deploy for a lookup problem.

    site-dmg-size.py [website/index.html]
"""
import json
import os
import re
import sys
import urllib.request

REPO = os.environ.get("SPARKDOWN_REPO", "sparkdown/sparkdown")
API = os.environ.get("GITHUB_API_URL", "https://api.github.com").rstrip("/")
VERSION_RE = re.compile(r"releases/download/v(\d+\.\d+\.\d+)/")
SPAN_RE = re.compile(r'(<span\b[^>]*\bdata-dmg-size\b[^>]*>)([^<]*)(</span>)')
# The meta description can't hold a span, so the meta tag carries data-dmg-size
# and the size inside its content="..." is rewritten.
META_RE = re.compile(r'<meta\b[^>]*\bdata-dmg-size\b[^>]*>')
SIZE_RE = re.compile(r'\d+(?:\.\d+)? MB\b')


def pinned_version(html):
    versions = set(VERSION_RE.findall(html))
    if len(versions) != 1:
        raise LookupError(f"expected one pinned download version, found {sorted(versions)}")
    return versions.pop()


def format_mb(size_bytes):
    return f"{size_bytes / 1_000_000:.1f} MB"


def dmg_size(version):
    url = f"{API}/repos/{REPO}/releases/tags/v{version}"
    headers = {"Accept": "application/vnd.github+json", "User-Agent": "sparkdown-site"}
    token = os.environ.get("GITHUB_TOKEN")
    if token:
        headers["Authorization"] = f"Bearer {token}"
    with urllib.request.urlopen(urllib.request.Request(url, headers=headers), timeout=20) as r:
        release = json.load(r)
    if release.get("draft"):
        raise LookupError(f"v{version} is a draft")
    name = f"SparkDown_{version}_aarch64.dmg"
    for asset in release.get("assets", []):
        if asset.get("name") == name and isinstance(asset.get("size"), int) and asset["size"] > 0:
            return asset["size"]
    raise LookupError(f"{name} not found on the v{version} release")


def main(argv):
    path = argv[1] if len(argv) > 1 else "website/index.html"
    with open(path, encoding="utf-8") as f:
        html = f.read()
    spans = SPAN_RE.findall(html)
    metas = META_RE.findall(html)
    if not spans and not metas:
        print(f"site-dmg-size: no data-dmg-size elements in {path}; nothing to do")
        return 0
    try:
        version = pinned_version(html)
        size = dmg_size(version)
    except Exception as e:  # network, HTTP, JSON, missing asset: keep the fallback
        print(f"::warning::site-dmg-size: keeping the fallback text ({e})")
        return 0
    text = format_mb(size)
    # Rewrite only marked places that hold exactly one "N MB" size; anything
    # else keeps its fallback text.
    skipped = 0

    def span(m):
        nonlocal skipped
        if not SIZE_RE.fullmatch(m.group(2).strip()):
            skipped += 1
            return m.group(0)
        return m.group(1) + text + m.group(3)

    def meta(m):
        nonlocal skipped
        if len(SIZE_RE.findall(m.group(0))) != 1:
            skipped += 1
            return m.group(0)
        return SIZE_RE.sub(text, m.group(0), count=1)

    new = SPAN_RE.sub(span, html)
    new = META_RE.sub(meta, new)
    if skipped:
        print(f"::warning::site-dmg-size: {skipped} marked place(s) without exactly one size kept the fallback")
    if new != html:
        with open(path, "w", encoding="utf-8") as f:
            f.write(new)
    print(f"site-dmg-size: v{version} DMG is {size} bytes -> {text} ({len(spans) + len(metas)} places)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
