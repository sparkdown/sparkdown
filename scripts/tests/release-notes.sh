#!/bin/bash
# Tests for scripts/release-notes.py: the Highlights checks, the release
# body, the latest.json notes, the What's new entry and its idempotent
# update. Run: bash scripts/tests/release-notes.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
RN=scripts/release-notes.py
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

# The repository's own CHANGELOG passes.
python3 "$RN" --check >/dev/null || fail "CHANGELOG.md does not pass --check"

cat > "$T/good.md" <<'MD'
# Changelog

## [1.2.3] — 2026-12-07

### Highlights

- **One:** first <thing> & `code`.
- Two, with a
  continuation line.
- Three.

**Before you update:** do this first.

### Fixed

- A fix.

## [1.2.2] — 2026-11-30

### Highlights

- A
- B
- C
MD
python3 "$RN" --changelog "$T/good.md" --check >/dev/null || fail "good changelog rejected"
hl=$(python3 "$RN" --changelog "$T/good.md" 1.2.3 highlights)
[ "$hl" = "$(printf '%s\n' '- **One:** first <thing> & `code`.' '- Two, with a continuation line.' '- Three.' '' '**Before you update:** do this first.')" ] \
  || fail "highlights: $hl"
body=$(python3 "$RN" --changelog "$T/good.md" 1.2.3 body)
case "$body" in "## Highlights"*"## All changes"*"### Fixed"*"- A fix."*) ;; *) fail "body: $body" ;; esac
latest=$(python3 "$RN" --changelog "$T/good.md" v1.2.3 latest)
case "$latest" in *"### Fixed"*|*"A fix"*) fail "latest has more than the Highlights: $latest" ;; esac
case "$latest" in "## Highlights"*"**Before you update:** do this first.") ;; *) fail "latest: $latest" ;; esac
[ "$(python3 "$RN" --changelog "$T/good.md" 1.2.3 date)" = 2026-12-07 ] || fail "date"
art=$(python3 "$RN" --changelog "$T/good.md" 1.2.3 html)
for want in 'id="v1-2-3"' '<time datetime="2026-12-07">December 7, 2026</time>' \
  '<li><b>One:</b> first &lt;thing&gt; &amp; <code>code</code>.</li>' \
  '<p class="note"><b>Before you update:</b> do this first.</p>' \
  'href="https://github.com/sparkdown/sparkdown/releases/tag/v1.2.3"'; do
  printf '%s' "$art" | grep -qF -- "$want" || fail "html lacks $want"
done
python3 "$RN" --changelog "$T/good.md" 1.2.2 html | grep -q 'class="note"' && fail "note without a Before line"

# What's new: add once, then unchanged; a changed entry is replaced in place.
cat > "$T/page.html" <<'HTML'
<main>
    <article class="release" aria-labelledby="v1-2-1">
      <h2>old</h2>
    </article>
</main>
HTML
[ "$(python3 "$RN" --changelog "$T/good.md" 1.2.2 whats-new "$T/page.html")" = added ] || fail "add 1.2.2"
[ "$(python3 "$RN" --changelog "$T/good.md" 1.2.3 whats-new "$T/page.html")" = added ] || fail "add 1.2.3"
[ "$(python3 "$RN" --changelog "$T/good.md" 1.2.3 whats-new "$T/page.html")" = unchanged ] || fail "re-run changed the page"
order=$(grep -o 'aria-labelledby="[^"]*"' "$T/page.html" | tr '\n' ' ')
[ "$order" = 'aria-labelledby="v1-2-3" aria-labelledby="v1-2-2" aria-labelledby="v1-2-1" ' ] || fail "order: $order"
sed -i 's/- Three\./- Three, changed./' "$T/good.md"
[ "$(python3 "$RN" --changelog "$T/good.md" 1.2.3 whats-new "$T/page.html")" = replaced ] || fail "replace"
[ "$(grep -c 'aria-labelledby="v1-2-3"' "$T/page.html")" = 1 ] || fail "replace duplicated the entry"
grep -q 'Three, changed.' "$T/page.html" || fail "replaced entry lacks the change"

# Entries that must be refused.
bad() {
  printf '# Changelog\n\n## [9.9.9] — 2026-12-07\n\n%s\n' "$2" > "$T/bad.md"
  if python3 "$RN" --changelog "$T/bad.md" --check 2>"$T/err"; then fail "accepted: $1"; fi
  grep -q "$3" "$T/err" || fail "$1: wrong message: $(cat "$T/err")"
}
bad "no Highlights" $'### Fixed\n\n- x' "does not open with ### Highlights"
bad "two bullets" $'### Highlights\n\n- a\n- b' "has 2 bullets"
bad "six bullets" $'### Highlights\n\n- a\n- b\n- c\n- d\n- e\n- f' "has 6 bullets"
bad "text first" $'Intro.\n\n### Highlights\n\n- a\n- b\n- c' "text before"
bad "stray line" $'### Highlights\n\n- a\n- b\n- c\n\nA paragraph.' "unexpected line"
printf '# Changelog\n\n## [9.9.9] — Dec 7\n\n### Highlights\n\n- a\n- b\n- c\n' > "$T/bad.md"
python3 "$RN" --changelog "$T/bad.md" --check 2>/dev/null && fail "accepted a bad date"
printf '# Changelog\n\n## [9.9.9] — 2026-12-07\n\n### Highlights\n\n- a\n- b\n- c\n\n## [9.9.9] — 2026-12-07\n\n### Highlights\n\n- a\n- b\n- c\n' > "$T/bad.md"
python3 "$RN" --changelog "$T/bad.md" --check 2>/dev/null && fail "accepted a version listed twice"
python3 "$RN" --changelog "$T/good.md" 7.7.7 body 2>/dev/null && fail "printed notes for a missing version"
# The prepared app version and its changelog entry agree.
python3 - "$RN" <<'PY' || fail "the current version and its changelog entry do not agree"
import json, re, subprocess, sys
from pathlib import Path

def is_new_enough(v):
    parts = tuple(int(x) for x in v.split("."))
    return parts >= (0, 4, 10)

version = json.loads(Path("src-tauri/tauri.conf.json").read_text())["version"]
if not is_new_enough(version):
    print(f"app version {version} is older than 0.4.10", file=sys.stderr)
    sys.exit(1)
text = Path("CHANGELOG.md").read_text()
m = re.search(r"^## \[" + re.escape(version) + r"\] — (\S.*)$", text, re.M)
if not m or not re.fullmatch(r"\d{4}-\d{2}-\d{2}", m.group(1)):
    print(f"CHANGELOG.md has no dated entry for {version}", file=sys.stderr)
    sys.exit(1)
for v in {"0.4.10", version}:
    r = subprocess.run([sys.executable, sys.argv[1], v, "body"], capture_output=True, text=True)
    if r.returncode != 0:
        print(r.stderr, file=sys.stderr)
        sys.exit(1)
r = subprocess.run([sys.executable, "scripts/check-release-versions.py", version], capture_output=True, text=True)
if r.returncode != 0:
    print(r.stderr, file=sys.stderr)
    sys.exit(1)
PY

echo "release-notes tests: OK"
