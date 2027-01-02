#!/usr/bin/env bash
# The website hero and its search and sharing metadata use the current copy.
# Run: bash scripts/tests/website-hero-copy.sh
set -euo pipefail
cd "$(dirname "$0")/../.."

python3 - "${1:-website/index.html}" <<'PY'
import re
import sys
from html.parser import HTMLParser

class Page(HTMLParser):
    def __init__(self):
        super().__init__()
        self.stack = []
        self.meta = {}
        self.values = {"title": [], "h1": [], "lede": [], "facts": []}
        self.active = []
        self.heading_elements = []

    def handle_starttag(self, tag, attrs):
        a = dict(attrs)
        if tag == "meta":
            key = a.get("name") or a.get("property")
            if key:
                self.meta[key] = a.get("content", "")
        if tag in {"meta", "link", "img", "br", "hr", "input", "source", "area", "base", "embed", "wbr"}:
            return
        classes = a.get("class", "").split()
        if any(entry[0] == "h1" for entry in self.stack):
            self.heading_elements.append(tag)
        in_hero = any("hero" in entry[1] for entry in self.stack)
        key = None
        if tag == "title":
            key = "title"
        elif in_hero and tag == "h1":
            key = "h1"
        elif in_hero and tag == "p" and "lede" in classes:
            key = "lede"
        elif in_hero and tag == "p" and "facts" in classes:
            self.values["facts"].append("")
            key = "facts"
        if key and key != "facts":
            self.values[key].append("")
        self.stack.append((tag, classes))
        if key:
            self.active.append((len(self.stack), key))

    def handle_endtag(self, tag):
        for i in range(len(self.stack) - 1, -1, -1):
            if self.stack[i][0] == tag:
                del self.stack[i:]
                break
        self.active = [(depth, key) for depth, key in self.active if depth <= len(self.stack)]

    def handle_data(self, data):
        for _, key in self.active:
            self.values[key][-1] += data

page = Page()
with open(sys.argv[1], encoding="utf-8") as f:
    page.feed(f.read())

title = "SparkDown: fast, native Markdown workspace for local and SSH folders"
h1 = "Open any folder of Markdown. Local or over SSH."
lede = "SparkDown is a small, native, open-source Markdown editor for technical docs, RFCs, and repo notes. No vaults, no Electron, no accounts. Includes live Mermaid diagrams, PDF export, Git, a split terminal, and a reading diff that folds formatting noise."
facts = "For macOS (Apple Silicon), Windows, and Linux. 4.4 MB macOS DMG, 3.7 MB Windows installer, 5.3 MB Linux .deb (plus self-contained AppImage). Free and open source (MIT). Files stay on disk, no app telemetry, no AI API calls."

def values(key):
    return [" ".join(v.split()) for v in page.values[key]]

checks = [
    ("hero DMG size marker", re.findall(r'<p class="facts line">For macOS[^\n]*?(<span data-dmg-size>[^<]*</span>) macOS DMG', open(sys.argv[1], encoding="utf-8").read()), ["<span data-dmg-size>4.4 MB</span>"]),
    ("h1 markup", page.heading_elements, []),
    ("h1 alignment", re.findall(r'<h1\b[^>]*class="([^"]*)"', open(sys.argv[1], encoding="utf-8").read()), ["diff-head line"]),
    ("title", values("title"), [title]),
    ("h1", values("h1"), [h1]),
    ("lede", values("lede"), [lede]),
    ("facts", values("facts")[:1], [facts]),
]
for key in ["og:title", "twitter:title"]:
    checks.append((key, page.meta.get(key), title))
for key in ["description", "og:description", "twitter:description"]:
    checks.append((key, page.meta.get(key), lede))

errors = []
for name, actual, expected in checks:
    if actual != expected:
        errors.append(f"FAIL: {name}: expected {expected!r}, got {actual!r}")
if errors:
    print("\n".join(errors), file=sys.stderr)
    sys.exit(1)
print("website hero copy: OK")
PY
