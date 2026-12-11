#!/bin/bash
# Tests that need file permissions to be enforced (they wait on a read-only
# dir) return early when the dir turns out to be removable, as it is for root.
# Each prints a SKIP line then, and CI checks that its runner is not root, so
# a skip cannot stand in for a pass there.
# Run: bash scripts/tests/skip-notes.sh
set -euo pipefail
cd "$(dirname "$0")/../.."

fail=0
for t in purge_of_stuck_dirs_costs_about_one_budget \
         release_window_of_stuck_dirs_costs_about_one_budget \
         purge_still_removes_free_dirs_after_the_budget_is_spent; do
  if ! awk -v t="$t" '
    $0 ~ "fn " t "\\(" { in_fn = 1 }
    in_fn && /eprintln!\("SKIP / { found = 1 }
    in_fn && /^    }$/ { exit }
    END { exit !found }' src-tauri/src/context.rs; then
    echo "FAIL $t can return early without printing a SKIP line"
    fail=1
  fi
done

if [ "$(grep -c 'test "\$(id -u)" != 0' .github/workflows/ci.yml)" -lt 1 ]; then
  echo "FAIL .github/workflows/ci.yml does not check that the Unix test runner is not root"
  fail=1
fi
[ "$fail" -eq 0 ] || exit 1
echo "ok: skips print a note and CI checks the runner is not root"
