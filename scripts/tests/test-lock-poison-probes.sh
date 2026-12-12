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

case_ fail "bare unwrap on the alias" '#[cfg(test)]
mod tests {
    #[test]
    fn a() {
        let _g = TEST_LOCK.lock().unwrap();
    }
}'
case_ fail "bare unwrap on the static through a path" '#[cfg(test)]
mod tests {
    #[test]
    fn a() {
        let _g = crate::remote::TEST_SESSION_LOCK.lock().unwrap();
    }
}'
case_ fail "unwrap on the next lines" '#[cfg(test)]
mod tests {
    #[test]
    fn a() {
        let _session = crate::remote::TEST_SESSION_LOCK
            .lock()
            .unwrap();
    }
}'
case_ fail "expect" '#[cfg(test)]
mod tests {
    #[test]
    fn a() {
        let _g = TEST_LOCK.lock().expect("lock");
    }
}'
case_ fail "a lock that is bound and kept" '#[cfg(test)]
mod tests {
    #[test]
    fn a() {
        let res = TEST_SESSION_LOCK.lock();
        drop(res);
    }
}'
case_ pass "tolerant lock" '#[cfg(test)]
mod tests {
    #[test]
    fn a() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    }
}'
case_ pass "tolerant lock on several lines" '#[cfg(test)]
mod tests {
    #[test]
    fn a() {
        let _g = TEST_SESSION_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}'
case_ pass "helper" '#[cfg(test)]
mod tests {
    #[test]
    fn a() {
        let _g = crate::remote::lock_session_for_test();
    }
}'
case_ pass "a comment and a string that name the bad call" '// TEST_LOCK.lock().unwrap() is what this file does not do
fn a() {
    let _s = "TEST_SESSION_LOCK.lock().unwrap()";
}'
case_ pass "another lock" '#[cfg(test)]
mod tests {
    #[test]
    fn a() {
        let _g = OTHER_LOCK.lock().unwrap();
    }
}'

if [ "$fails" -ne 0 ]; then
    echo "$fails probe(s) failed"
    exit 1
fi
echo "all probes passed"
