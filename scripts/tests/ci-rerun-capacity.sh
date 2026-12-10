#!/bin/bash
# Tests for scripts/ci-rerun-capacity.py on recorded workflow runs:
#  - E2E 48102322600 attempts 1 and 2: macOS job cancelled, no runner picked it
#    up; the E2E summary job then failed on the missing macOS results -> rerun
#  - CI 48142668524 attempt 1: macOS job cancelled, no runner picked it up -> rerun
#  - E2E 48080394338 attempt 3: same runner-capacity pattern, but the run was
#    already rerun twice -> no rerun
#  - CI 48028675050: a real test failure on macOS -> no rerun
#  - mixed: runner-capacity cancellation plus a real test failure -> no rerun
# Run: bash scripts/tests/ci-rerun-capacity.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
S=scripts/ci-rerun-capacity.py
F=scripts/tests/fixtures/ci-rerun
fails=0

expect() {  # $1 fixture, $2 expected first words, $3 expected reason fragment
  local out
  out=$(python3 "$S" --fixture "$F/$1" --dry-run 2>/dev/null)
  local first
  first=$(printf '%s
' "$out" | head -n 1)
  if [[ "$first" == "$2"* ]] && [[ "$out" == *"$3"* ]]; then
    echo "ok   $1: $first"
  else
    echo "FAIL $1: expected '$2' with '$3', got:"
    printf '%s
' "$out"
    fails=$((fails + 1))
  fi
}

expect e2e-48102322600-attempt-1 "would rerun" "infra: runner capacity"
expect e2e-48102322600-attempt-2 "would rerun" "infra: runner capacity"
expect ci-48142668524-attempt-1 "would rerun" "infra: runner capacity"
expect e2e-48080394338-attempt-3 "no rerun" "limit of 2 reruns"
expect ci-48028675050-test-failure "no rerun" "no job matches the runner-capacity signature"
expect mixed-capacity-and-test-failure "no rerun" "mixed failures"

# The recorded capacity jobs carry the exact annotation text.
sig="The job was not acquired by Runner of type hosted even after multiple attempts"
for f in "$F/e2e-48102322600-attempt-1/annotations/147604685172.json"          "$F/ci-48142668524-attempt-1/annotations/147748273295.json"; do
  if grep -qF "$sig" "$f"; then echo "ok   signature text in $f"; else echo "FAIL signature text missing in $f"; fails=$((fails + 1)); fi
done

if [ "$fails" -ne 0 ]; then echo "$fails test(s) failed"; exit 1; fi
echo "all tests passed"
