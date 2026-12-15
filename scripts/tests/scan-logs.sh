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
#  - a real empty zip (22 bytes) is retried like a 0-byte file; it is skipped only when the
#    attempt is completed and none of its jobs got a runner or ran a step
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
# gh api [--paginate] PATH [--jq EXPR]. Every call's path is appended to $FAKE_DIR/calls.
#  .../runs/N/attempts/K/logs -> the next zip of FAKE_ZIPS_K (the last one repeats)
#  .../runs/N/logs            -> the same, for the latest attempt FAKE_LATEST
#  .../runs/N/attempts/K/jobs -> $FAKE_DIR/jobsK (exit 1 when absent)
#  .../runs/N/attempts/K      -> $FAKE_DIR/attemptK through jq (exit 1 when absent)
#  .../runs/N --jq .run_attempt -> FAKE_LATEST ("fail" exits 1)
path=""; expr=""
while [ $# -gt 0 ]; do
  case "$1" in repos/*) path=$1 ;; --jq) shift; expr=$1 ;; esac
  shift
done
echo "$path" >> "$FAKE_DIR/calls"
serve() {
  local var="FAKE_ZIPS_$1"
  read -r -a zips <<< "${!var:-}"
  [ "${#zips[@]}" -gt 0 ] || exit 1
  local k; k=$(cat "$FAKE_DIR/dl$1" 2>/dev/null || echo 0); echo $((k + 1)) > "$FAKE_DIR/dl$1"
  [ "$k" -ge "${#zips[@]}" ] && k=$((${#zips[@]} - 1))
  cat "$FAKE_DIR/${zips[$k]}"
}
case "$path" in
  */attempts/*/logs) k=${path%/logs}; serve "${k##*/}" ;;
  */attempts/*/jobs*) k=${path%/jobs*}; f="$FAKE_DIR/jobs${k##*/}"; [ -f "$f" ] || exit 1; cat "$f" ;;
  */attempts/*) f="$FAKE_DIR/attempt${path##*/}"; [ -f "$f" ] || exit 1; jq -r "$expr" "$f" ;;
  */logs) serve "$FAKE_LATEST" ;;
  *) [ "$FAKE_LATEST" = fail ] && exit 1; echo "$FAKE_LATEST" ;;
esac
GH
printf '#!/bin/bash\nexit 0\n' > "$T/bin/sleep"
chmod +x "$T/bin/gh" "$T/bin/sleep"
: > "$T/empty"
printf '<?xml version="1.0"?><Error><Code>BlobNotFound</Code></Error>' > "$T/notzip"
python3 - "$T" <<'PY'
import os, sys, zipfile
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
make("empty22", {})          # a real empty zip: what GitHub serves when an attempt wrote no logs
assert os.path.getsize(f"{t}/empty22") == 22, os.path.getsize(f"{t}/empty22")
import json
old, new = "2026-12-15T20:55:16Z", "2026-12-15T21:10:28Z"
def job(name, started, runner, steps):
    return {"name": name, "started_at": started, "runner_id": runner, "steps": [{"name": "s"}] * steps}
kept = [job("linux", old, 1000010445, 11), job("windows", old, 1000010455, 12)]
def jobs(*own): return json.dumps({"jobs": kept + list(own)})
json.dump({"status": "completed", "run_started_at": "2026-12-15T21:10:25Z"}, open(f"{t}/attempt2", "w"))
open(f"{t}/jobs2-never", "w").write(jobs(job("macos", new, 0, 0)))                 # cancelled before a runner took it
open(f"{t}/jobs2-steps", "w").write(jobs(job("macos", new, 1000010468, 8)))        # a job ran steps
open(f"{t}/jobs2-runner", "w").write(jobs(job("macos", new, 1000010468, 0)))       # a runner took it, no steps listed
open(f"{t}/jobs2-oldonly", "w").write(jobs())                                      # nothing created in this attempt
open(f"{t}/jobs2-nostart", "w").write(jobs(job("macos", None, 0, 3)))              # no start time, has steps
open(f"{t}/jobs2-mixed", "w").write(jobs(job("macos", new, 0, 0), job("e2e", new, 1000010470, 5)))
json.dump({"status": "in_progress", "run_started_at": "2026-12-15T21:10:25Z"}, open(f"{t}/attempt2-running", "w"))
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

# An attempt whose only job was cancelled before a runner took it has a real
# empty zip (22 bytes). unzip -Z1 prints "Empty zipfile." for it, so a line count
# of its output makes the archive look non-empty. The retries must still run, and
# the attempt is skipped only when no job of it ever got a runner or ran a step.
cp "$T/attempt2" "$T/attempt2-completed"
export FAKE_ZIPS_2="empty22"
three="/attempts/2/logs /attempts/2/logs /attempts/2/logs"
cp "$T/jobs2-never" "$T/jobs2"
expect "empty zip, no job of the attempt ran: retries, then nothing to scan" 2 2 0 "attempt 2 of run 49398962000 started no job" "$three /attempts/2 /attempts/2/jobs?per_page=100"
cp "$T/jobs2-steps" "$T/jobs2"
expect "empty zip, a job ran steps: fails" 2 2 fail "::error::the logs of run 49398962000 attempt 2 are empty" "$three /attempts/2 /attempts/2/jobs?per_page=100"
cp "$T/jobs2-runner" "$T/jobs2"
expect "empty zip, a job got a runner: fails" 2 2 fail "::error::the logs of run 49398962000 attempt 2 are empty" "$three /attempts/2 /attempts/2/jobs?per_page=100"
cp "$T/jobs2-nostart" "$T/jobs2"
expect "empty zip, a job with no start time and steps: fails" 2 2 fail "::error::the logs of run 49398962000 attempt 2 are empty" "$three /attempts/2 /attempts/2/jobs?per_page=100"
cp "$T/jobs2-mixed" "$T/jobs2"
expect "empty zip, one job never ran and another did: fails" 2 2 fail "::error::the logs of run 49398962000 attempt 2 are empty" "$three /attempts/2 /attempts/2/jobs?per_page=100"
cp "$T/jobs2-oldonly" "$T/jobs2"
expect "empty zip, no job belongs to the attempt: fails" 2 2 fail "::error::the logs of run 49398962000 attempt 2 are empty" "$three /attempts/2 /attempts/2/jobs?per_page=100"
rm -f "$T/jobs2"
expect "empty zip, jobs not readable: fails" 2 2 fail "::error::the logs of run 49398962000 attempt 2 are empty" "$three /attempts/2 /attempts/2/jobs?per_page=100"
cp "$T/jobs2-never" "$T/jobs2"; cp "$T/attempt2-running" "$T/attempt2"
expect "empty zip, attempt still running: fails" 2 2 fail "::error::the logs of run 49398962000 attempt 2 are empty" "$three /attempts/2"
cp "$T/attempt2-completed" "$T/attempt2"
export FAKE_ZIPS_2="notzip"
expect "not a zip, no job ran: fails" 2 2 fail "::error::the logs of run 49398962000 attempt 2 are empty" "$three"
export FAKE_ZIPS_2="empty"
expect "0-byte file, no job ran: fails" 2 2 fail "::error::the logs of run 49398962000 attempt 2 are empty" "$three"
export FAKE_ZIPS_2="empty22"
export FAKE_ZIPS_1="full" FAKE_ZIPS_3="leak"
cp "$T/jobs2-never" "$T/jobs2"
expect "manual run: empty attempt 2 is skipped, a leak in attempt 3 is found" "" 3 fail "possible signing secret" " /attempts/1/logs $three /attempts/2 /attempts/2/jobs?per_page=100 /attempts/3/logs"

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
