#!/bin/bash
# Windows shell-child age check (reused parent pids). See the .py file.
# Run: bash scripts/tests/terminal-shell-child-age.sh
set -euo pipefail
ROOT="${ROOT:-$(cd "$(dirname "$0")/../.." && pwd)}"
export ROOT
exec python3 "$ROOT/scripts/tests/terminal_shell_child_age_test.py" "$@"
