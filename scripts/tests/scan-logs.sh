#!/bin/bash
# Tests for the download step of .github/workflows/scan-logs.yml, run with a
# fake gh on a temp folder:
#  - the logs zip is empty while a new attempt runs (the rerun workflow
#    restarted the run right away, as on runs 49348794765, 49362886271 and
#    49398963093) -> notice, exit 0
#  - the logs zip is empty and a later attempt has already completed -> notice, exit 0
#  - the logs zip is empty and the attempt that started the scan is the
#    latest and completed -> fails (a completed run with no logs never passes)
#  - the same from a manual run (no attempt) -> fails
#  - the run's state cannot be read -> fails
#  - the zip is empty at first and has the logs on a retry -> scanned
#  - a zip with a clean log -> scanned, passes
# Run: bash scripts/tests/scan-logs.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
W=.github/workflows/scan-logs.yml
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
fails=0

# The step's script, as GitHub runs it (bash -eo pipefail on a file).
python3 - "$W" "$T/step.sh" <<'PY'
import sys
lines = open(sys.argv[1]).read().splitlines()
i = next(n for n, l in enumerate(lines) if l.strip() == "- name: Download the logs and scan them")
i = next(n for n in range(i, len(lines)) if lines[n].strip() == "run: |")
indent = len(lines[i]) - len(lines[i].lstrip()) + 2
body = []
for l in lines[i + 1:]:
    if l.strip() and len(l) - len(l.lstrip()) < indent:
        break
    body.append(l[indent:])
open(sys.argv[2], "w").write("\n".join(body) + "\n")
PY

mkdir -p "$T/bin"
cat > "$T/bin/gh" <<'GH'
#!/bin/bash
# gh api repos/R/actions/runs/N/logs -> the next zip of FAKE_ZIPS (the last one repeats);
# gh api repos/R/actions/runs/N --jq ... -> FAKE_STATE ("fail" exits 1).
n=$(cat "$FAKE_DIR/calls" 2>/dev/null || echo 0); n=$((n + 1)); echo "$n" > "$FAKE_DIR/calls"
case "$2" in
  */logs)
    read -r -a zips <<< "$FAKE_ZIPS"
    k=$(cat "$FAKE_DIR/dl" 2>/dev/null || echo 0); echo $((k + 1)) > "$FAKE_DIR/dl"
    [ "$k" -ge "${#zips[@]}" ] && k=$((${#zips[@]} - 1))
    cat "$FAKE_DIR/${zips[$k]}" ;;
  *)
    [ "$FAKE_STATE" = fail ] && exit 1
    echo "$FAKE_STATE" ;;
esac
GH
printf '#!/bin/bash\nexit 0\n' > "$T/bin/sleep"
chmod +x "$T/bin/gh" "$T/bin/sleep"
: > "$T/empty"
python3 - "$T/full" <<'PY'
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as z:
    z.writestr("build/1_Run tests.txt", "2026-12-14T21:06:53Z running 12 tests\n2026-12-14T21:07:10Z ok\n")
PY

# $1 name, $2 zips, $3 run state, $4 attempt that started the scan,
# $5 expected exit (0 or fail), $6 expected text in the output
expect() {
  local out code
  rm -rf "$T/rt" "$T/calls" "$T/dl"; mkdir -p "$T/rt"
  set +e
  out=$(env PATH="$T/bin:$PATH" FAKE_DIR="$T" FAKE_ZIPS="$2" FAKE_STATE="$3" \
    GH_TOKEN=x REPO=sparkdown/sparkdown RUN_ID=49398962000 TRIGGER_ATTEMPT="$4" RUNNER_TEMP="$T/rt" \
    bash -eo pipefail "$T/step.sh" 2>&1)
  code=$?
  set -e
  if { [ "$5" = 0 ] && [ "$code" -eq 0 ]; } || { [ "$5" = fail ] && [ "$code" -ne 0 ]; }; then
    if [[ "$out" == *"$6"* ]]; then echo "ok   $1"; return; fi
  fi
  echo "FAIL $1: expected exit $5 with '$6', got exit $code; annotations:"
  printf '%s\n' "$out" | grep '^::' | sed 's/^/     /' || true
  fails=$((fails + 1))
}

expect "empty logs, new attempt running" "empty" "in_progress 4" 3 0 "::notice::run 49398962000 has no logs"
expect "empty logs, new attempt queued" "empty" "queued 2" 1 0 "::notice::"
expect "empty logs, later attempt completed" "empty" "completed 4" 3 0 "the completion of attempt 4 will be scanned"
expect "empty logs, this attempt completed" "empty" "completed 3" 3 fail "::error::the logs of run 49398962000 (attempt 3, completed) are empty"
expect "empty logs, manual run of a completed run" "empty" "completed 3" "" fail "::error::"
expect "empty logs, state not readable" "empty" "fail" 3 fail "::error::"
expect "empty logs, then logs on a retry" "empty full" "completed 3" 3 0 "scanning 1 log files"
expect "logs present" "full" "completed 3" 3 0 "no signing secret found in the logs of run 49398962000"

if grep -qF 'TRIGGER_ATTEMPT: ${{ github.event.workflow_run.run_attempt }}' "$W"; then
  echo "ok   the workflow passes the attempt that started the scan"
else
  echo "FAIL the workflow does not pass github.event.workflow_run.run_attempt as TRIGGER_ATTEMPT"; fails=$((fails + 1))
fi

if [ "$fails" -ne 0 ]; then echo "$fails test(s) failed"; exit 1; fi
echo "all tests passed"
