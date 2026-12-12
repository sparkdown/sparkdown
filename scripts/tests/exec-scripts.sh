#!/bin/bash
# The tests in git.rs, git_write.rs and terminal.rs write scripts that git, tmux
# or a shell starts on its own. They write them with write_exec_script
# (src-tauri/src/user_run.rs), which returns only when the script can be
# started. A test that sets the execute bit itself can meet "Text file busy",
# because a child another test thread is starting may still hold the script
# open for writing.
# Run: bash scripts/tests/exec-scripts.sh
set -euo pipefail
cd "$(dirname "$0")/../.."

files=(src-tauri/src/git.rs src-tauri/src/git_write.rs src-tauri/src/terminal.rs)
fail=0
for f in "${files[@]}"; do
  if hits=$(grep -nE '0o755|set_mode\(' "$f"); then
    echo "FAIL $f sets an execute bit itself; use crate::user_run::write_exec_script:"
    echo "$hits"
    fail=1
  fi
  if ! grep -q 'write_exec_script' "$f"; then
    echo "FAIL $f does not use write_exec_script"
    fail=1
  fi
done
if ! grep -q 'pub(crate) fn write_exec_script' src-tauri/src/user_run.rs; then
  echo "FAIL src-tauri/src/user_run.rs does not define write_exec_script"
  fail=1
fi
[ "$fail" -eq 0 ] || exit 1
echo "ok: scripts in the git and terminal tests are written by write_exec_script"
