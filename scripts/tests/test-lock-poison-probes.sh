#!/bin/bash
# Probes for scripts/tests/test-lock-poison.sh. Each case puts one small Rust file
# in a scratch git repo, stages it and runs the check with TEST_LOCK_POISON_ROOT.
# A case that must be reported has to show up as a FAIL line for that file; a
# case that is fine must leave the check at exit 0.
# Run: bash scripts/tests/test-lock-poison-probes.sh
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CHECK="$ROOT/scripts/tests/test-lock-poison.sh"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
fails=0
n=0

# case_ <fail|pass> <name> <rust code>
case_() {
    local want="$1" name="$2" body="$3"
    local d="$WORK/c$n"
    n=$((n + 1))
    mkdir -p "$d/src-tauri/src"
    printf '%s\n' "$body" > "$d/src-tauri/src/probe_case.rs"
    git -C "$d" init -q .
    git -C "$d" add -A
    local out code hit=no
    out="$(TEST_LOCK_POISON_ROOT="$d" bash "$CHECK" 2>&1)"
    code=$?
    if printf '%s\n' "$out" | grep -q '^FAIL src-tauri/src/probe_case.rs'; then hit=yes; fi
    if [ "$want" = fail ] && { [ "$hit" != yes ] || [ "$code" -eq 0 ]; }; then
        echo "FAIL probe '$name': expected a report for the file, got exit $code"
        printf '%s\n' "$out" | sed 's/^/    /'
        fails=$((fails + 1))
    elif [ "$want" = pass ] && { [ "$hit" = yes ] || [ "$code" -ne 0 ]; }; then
        echo "FAIL probe '$name': expected no report, got exit $code"
        printf '%s\n' "$out" | sed 's/^/    /'
        fails=$((fails + 1))
    else
        echo "ok   probe '$name'"
    fi
}

case_ fail "plain Mutex static" '#[cfg(test)]
pub(crate) static TEST_SESSION_LOCK: Mutex<()> = Mutex::new(());'
case_ fail "plain Mutex static with the full path" '#[cfg(test)]
static TEST_OTHER_LOCK: std::sync::Mutex<u32> = std::sync::Mutex::new(0);'
case_ fail "plain Mutex static on two lines" '#[cfg(test)]
pub(crate) static TEST_LOCK:
    Mutex<()> = Mutex::new(());'
case_ pass "SessionLock static" '#[cfg(test)]
pub(crate) static TEST_SESSION_LOCK: SessionLock = SessionLock::new();'
case_ pass "a Mutex that is not a test lock" 'static REGISTRY: Mutex<Vec<u32>> = Mutex::new(Vec::new());'
case_ pass "a comment and a string that name the bad declaration" '// static TEST_SESSION_LOCK: Mutex<()> was the old form
fn a() {
    let _s = "static TEST_LOCK: Mutex<()>";
}'

if [ "$fails" -ne 0 ]; then
    echo "$fails probe(s) failed"
    exit 1
fi
echo "all probes passed"
