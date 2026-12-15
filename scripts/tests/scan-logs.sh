#!/bin/bash
# Tests for the download step of .github/workflows/scan-logs.yml, run with a
# fake gh on a temp folder. The fake serves one log archive per attempt
# (actions/runs/ID/attempts/N/logs) and, for the run-level
# actions/runs/ID/logs, the latest attempt's archive only, as GitHub does.
# When the rerun workflow re-runs only the failed jobs, a later attempt's
# archive holds just those jobs; the jobs that passed earlier are only in the
# earlier attempt's archive.
#  - the scan reads the archive of the attempt that started it, never the
#    run-level one, even when a later attempt exists or is running
#  - a manual run (no attempt) reads every attempt from 1 to the current one
#  - an archive that is empty on every try fails, in any run state
#  - an archive that is empty at first and has the logs on a retry is scanned
#  - a key header in a job that passed in an earlier attempt is found
# Run: bash scripts/tests/scan-logs.sh
set -euo pipefail
cd "$(dirname "$0")/../.."
W=${SCAN_LOGS_WORKFLOW:-.github/workflows/scan-logs.yml}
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
# gh api PATH [--jq EXPR]. Every call is appended to $FAKE_DIR/calls.
#  .../runs/N/attempts/K/logs -> the next zip of FAKE_ZIPS_K (the last one repeats)
#  .../runs/N/logs            -> the same, for the latest attempt FAKE_LATEST
#  .../runs/N --jq .run_attempt -> FAKE_LATEST ("fail" exits 1)
echo "$2" >> "$FAKE_DIR/calls"
serve() {
  local var="FAKE_ZIPS_$1"
  read -r -a zips <<< "${!var:-}"
  [ "${#zips[@]}" -gt 0 ] || exit 1
  local k; k=$(cat "$FAKE_DIR/dl$1" 2>/dev/null || echo 0); echo $((k + 1)) > "$FAKE_DIR/dl$1"
  [ "$k" -ge "${#zips[@]}" ] && k=$((${#zips[@]} - 1))
  cat "$FAKE_DIR/${zips[$k]}"
}
case "$2" in
  */attempts/*/logs) k=${2%/logs}; serve "${k##*/}" ;;
  */logs) serve "$FAKE_LATEST" ;;
  *) [ "$FAKE_LATEST" = fail ] && exit 1; echo "$FAKE_LATEST" ;;
esac
GH
printf '#!/bin/bash\nexit 0\n' > "$T/bin/sleep"
chmod +x "$T/bin/gh" "$T/bin/sleep"
: > "$T/empty"
python3 - "$T" <<'PY'
import sys, zipfile
t = sys.argv[1]
def make(name, files):
    with zipfile.ZipFile(f"{t}/{name}", "w") as z:
        for n, text in files.items():
            z.writestr(n, text)
ok = "2026-12-14T21:06:53Z running 12 tests\n2026-12-14T21:07:10Z ok\n"
# a key header, built from parts so this file never holds one
bad = ok + "2026-12-14T21:07:11Z -----BEGIN " + "PRIVATE KEY-----\n"
make("full", {"build/1_Run tests.txt": ok, "lint/1_Run lint.txt": ok})
make("leak", {"build/1_Run tests.txt": ok, "lint/1_Run lint.txt": bad})
make("rerun", {"e2e/1_Run e2e.txt": ok})
PY

# $1 name, $2 attempt that started the scan ("" for a manual run),
# $3 latest attempt, $4 expected exit (0 or fail), $5 expected text in the
# output, $6 the API paths that must be called (space separated, in order).
# The caller sets FAKE_ZIPS_<k>.
expect() {
  local out code calls
  rm -rf "$T/rt" "$T/calls" "$T"/dl*; mkdir -p "$T/rt"
  set +e
  out=$(env PATH="$T/bin:$PATH" FAKE_DIR="$T" FAKE_LATEST="$3" \
    GH_TOKEN=x REPO=sparkdown/sparkdown RUN_ID=49398962000 TRIGGER_ATTEMPT="$2" RUNNER_TEMP="$T/rt" \
    bash -eo pipefail "$T/step.sh" 2>&1)
  code=$?
  set -e
  calls=$(sed 's#^repos/sparkdown/sparkdown/actions/runs/49398962000##' "$T/calls" 2>/dev/null | tr '\n' ' ' | sed 's/ $//' || true)
  if { [ "$4" = 0 ] && [ "$code" -eq 0 ]; } || { [ "$4" = fail ] && [ "$code" -ne 0 ]; }; then
    if [[ "$out" == *"$5"* && "$calls" == "$6" ]]; then echo "ok   $1"; return; fi
  fi
  echo "FAIL $1: expected exit $4 with '$5' and calls '$6'; got exit $code, calls '$calls'; output:"
  printf '%s\n' "$out" | sed 's/^/     /' | head -8 || true
  fails=$((fails + 1))
}

# The scan started by attempt 1; attempt 2 re-ran only the failed job. A key
# header in the job that passed in attempt 1 must be found.
export FAKE_ZIPS_1="leak" FAKE_ZIPS_2="rerun"
expect "partial rerun: a job that passed in attempt 1 is scanned" 1 2 fail "possible signing secret" "/attempts/1/logs"
# The same scan with clean logs passes, from attempt 1's own archive.
export FAKE_ZIPS_1="full" FAKE_ZIPS_2="rerun"
expect "partial rerun: clean attempt 1 passes" 1 2 0 "scanning 2 log files" "/attempts/1/logs"
# The scan started by the later attempt reads that attempt's archive.
export FAKE_ZIPS_1="leak" FAKE_ZIPS_2="rerun"
expect "scan started by attempt 2 reads attempt 2" 2 2 0 "scanning 1 log files" "/attempts/2/logs"
# A later attempt is running or exists: an empty archive still fails.
export FAKE_ZIPS_3="empty" FAKE_ZIPS_4="rerun"
expect "empty logs with a later attempt: fails" 3 4 fail "::error::the logs of run 49398962000 attempt 3 are empty" "/attempts/3/logs /attempts/3/logs /attempts/3/logs"
# The archive is empty at first and has the logs on a retry.
export FAKE_ZIPS_2="empty empty full"
expect "empty logs, then logs on a retry" 2 3 0 "scanning 2 log files" "/attempts/2/logs /attempts/2/logs /attempts/2/logs"
# A download that fails stops the scan.
unset FAKE_ZIPS_5
expect "no archive for the attempt: fails" 5 5 fail "::error::could not download the logs of run 49398962000 attempt 5" "/attempts/5/logs"
# A trigger attempt that is not a number fails.
expect "trigger attempt not a number: fails" "x" 5 fail "::error::could not tell which attempts" ""

# Manual run: every attempt from 1 to the latest, oldest first.
export FAKE_ZIPS_1="leak" FAKE_ZIPS_2="rerun" FAKE_ZIPS_3="rerun"
expect "manual run: a leak in attempt 1 of 3 is found" "" 3 fail "possible signing secret" " /attempts/1/logs /attempts/2/logs /attempts/3/logs"
export FAKE_ZIPS_1="full"
expect "manual run: all attempts clean" "" 3 0 "scanning 4 log files of run 49398962000 (attempts 1 to 3)" " /attempts/1/logs /attempts/2/logs /attempts/3/logs"
export FAKE_ZIPS_2="empty"
expect "manual run: one empty attempt fails" "" 3 fail "::error::the logs of run 49398962000 attempt 2 are empty" " /attempts/1/logs /attempts/2/logs /attempts/2/logs /attempts/2/logs"
expect "manual run: attempt count not readable" "" fail fail "::error::could not tell which attempts" ""

if grep -qF 'TRIGGER_ATTEMPT: ${{ github.event.workflow_run.run_attempt }}' "$W"; then
  echo "ok   the workflow passes the attempt that started the scan"
else
  echo "FAIL the workflow does not pass github.event.workflow_run.run_attempt as TRIGGER_ATTEMPT"; fails=$((fails + 1))
fi
if grep -qE 'actions/runs/\$RUN_ID/logs' "$W"; then
  echo "FAIL the workflow reads the run-level logs"; fails=$((fails + 1))
else
  echo "ok   the workflow does not read the run-level logs"
fi

if [ "$fails" -ne 0 ]; then echo "$fails test(s) failed"; exit 1; fi
echo "all tests passed"
