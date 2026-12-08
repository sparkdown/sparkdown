#!/bin/bash
# Tests for scripts/site-dmg-size.py: the DMG size written into the website's
# data-dmg-size places (spans and the meta description), the decimal-MB
# rounding, and the fallback when the release lookup fails.
# Run: bash scripts/tests/site-dmg-size.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
S=scripts/site-dmg-size.py
T=$(mktemp -d)
trap 'kill "${SRV:-0}" 2>/dev/null || true; rm -rf "$T"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

page() {  # $1 = pinned version
  cat <<HTML
<html><head>
<meta name="description" data-dmg-size content="Editor. about a 1.0 MB macOS DMG. MIT." />
</head><body>
<a href="https://github.com/sparkdown/sparkdown/releases/download/v$1/SparkDown_$1_aarch64.dmg">Mac</a>
<p>About a <span data-dmg-size>1.0 MB</span> macOS DMG.</p>
<p>About a <span data-dmg-size>1.0 MB</span> DMG.</p>
</body></html>
HTML
}

# A local stand-in for the GitHub API: v1.2.3 has a 4,355,927-byte DMG,
# v1.2.4 is a draft, v1.2.5 has no DMG.
mkdir -p "$T/api/repos/sparkdown/sparkdown/releases/tags"
cat > "$T/api/repos/sparkdown/sparkdown/releases/tags/v1.2.3" <<'J'
{"draft": false, "assets": [
  {"name": "SparkDown_1.2.3_aarch64.app.tar.gz", "size": 4262975},
  {"name": "SparkDown_1.2.3_aarch64.dmg", "size": 4355927}]}
J
echo '{"draft": true, "assets": [{"name": "SparkDown_1.2.4_aarch64.dmg", "size": 9000000}]}' \
  > "$T/api/repos/sparkdown/sparkdown/releases/tags/v1.2.4"
echo '{"draft": false, "assets": []}' > "$T/api/repos/sparkdown/sparkdown/releases/tags/v1.2.5"
PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
(cd "$T/api" && exec python3 -m http.server "$PORT" --bind 127.0.0.1 >/dev/null 2>&1) &
SRV=$!
for _ in $(seq 1 50); do
  curl -s -o /dev/null "http://127.0.0.1:$PORT/" && break
  sleep 0.1
done
export GITHUB_API_URL="http://127.0.0.1:$PORT"
unset GITHUB_TOKEN || true

# The size comes from the pinned release's DMG, in all four kinds of place.
page 1.2.3 > "$T/a.html"
python3 "$S" "$T/a.html" > "$T/out" 2>&1 || fail "script exited non-zero"
[ "$(grep -o '4\.4 MB' "$T/a.html" | wc -l)" = 3 ] || fail "expected 3 rewritten places: $(cat "$T/a.html")"
grep -q '1\.0 MB' "$T/a.html" && fail "fallback text left behind"
grep -q '4355927 bytes -> 4.4 MB (3 places)' "$T/out" || fail "log: $(cat "$T/out")"

# Running again changes nothing.
cp "$T/a.html" "$T/a2.html"
python3 "$S" "$T/a.html" >/dev/null 2>&1
cmp -s "$T/a.html" "$T/a2.html" || fail "not idempotent"

# Fallback: draft release, missing DMG, unknown tag, unreachable API.
for v in 1.2.4 1.2.5 9.9.9; do
  page "$v" > "$T/f.html"; cp "$T/f.html" "$T/f0.html"
  python3 "$S" "$T/f.html" > "$T/out" 2>&1 || fail "v$v: script exited non-zero"
  cmp -s "$T/f.html" "$T/f0.html" || fail "v$v: fallback was changed"
  grep -q 'keeping the fallback text' "$T/out" || fail "v$v: no fallback warning"
done
page 1.2.3 > "$T/f.html"; cp "$T/f.html" "$T/f0.html"
GITHUB_API_URL="http://127.0.0.1:9" python3 "$S" "$T/f.html" >/dev/null 2>&1 || fail "unreachable: non-zero"
cmp -s "$T/f.html" "$T/f0.html" || fail "unreachable: fallback was changed"

# Two different pinned versions: ambiguous, keep the fallback.
page 1.2.3 | sed 's#</body>#<a href="https://github.com/sparkdown/sparkdown/releases/download/v1.2.5/x">x</a></body>#' > "$T/f.html"
cp "$T/f.html" "$T/f0.html"
python3 "$S" "$T/f.html" >/dev/null 2>&1 || fail "ambiguous: non-zero"
cmp -s "$T/f.html" "$T/f0.html" || fail "ambiguous: fallback was changed"

# The committed website has the markers, one pinned version, and a fallback
# of the form "N.N MB" in every marked place.
W=website/index.html
[ "$(grep -o 'data-dmg-size' "$W" | wc -l)" = 4 ] || fail "$W: expected 4 data-dmg-size markers"
python3 - "$W" <<'PY' || fail "website markers or pinned version"
import importlib.util, re, sys
spec = importlib.util.spec_from_file_location("s", "scripts/site-dmg-size.py")
m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
html = open(sys.argv[1], encoding="utf-8").read()
m.pinned_version(html)
for _, inner, _ in m.SPAN_RE.findall(html):
    assert re.fullmatch(r"\d+\.\d MB", inner), inner
for tag in m.META_RE.findall(html):
    assert len(m.SIZE_RE.findall(tag)) == 1, tag
PY

echo "site-dmg-size: OK"
