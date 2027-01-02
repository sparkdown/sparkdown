#!/usr/bin/env bash
# SparkDown release gate. Runs every release check from a fresh clone at one
# exact commit and prints a PASS/FAIL table. Nothing is pushed, tagged or
# released.
#
# Usage:   scripts/release-gate.sh [--release] [--verify-only <ids>] [--export-binary <path>] [--core-meta-out <path>] <full-or-short-sha> [expected-version]
#          --verify-only <ids>: partial run executing only the listed verify-ui
#          journey IDs (non-empty comma-separated list); never prints GATE: ALL PASS.
#          --export-binary <path>: copy the built Linux release binary out before
#          cleanup removes the Cargo target directory.
#          --core-meta-out <path>: write JSON metadata for the core phase.
#          --release: the run is for a release (scripts/release.sh passes it);
#          GATE_ALLOW_PENDING is refused.
#          expected-version defaults to the version in src-tauri/tauri.conf.json
#          at that commit. Pass it to also pin the version.
#
# Env:     SRC=<path-or-url>   clone source (default the GitHub repo over https;
#                              a local repo path tests a commit that is not pushed).
#                              A URL with a user or password in it is refused.
#          WORK=<dir>          work dir (default $TMPDIR or /tmp, then sparkdown-gate-<sha7>).
#                              Gets a KEEP file; the clone and logs stay there.
#          BUILD_ENV=<file>    build env to source (default /workspace/build-env/env.sh
#                              when it exists; otherwise the system toolchain is used).
#          CARGO_BUILD_JOBS    default 2
#          SMOKE_SECONDS       headless launch length (default 15)
#          KEEP_TARGET=1       keep the cargo target dir after the run
#          VERIFY_ENV=<file>   env file for the verify-sparkdown test bed
#          GATE_ALLOW_PENDING=1  local runs only: PENDING steps do not fail the
#                              run. The summary says so, and it never prints
#                              ALL PASS. Refused with --release.
#
# Exit status: 0 every step PASS; 1 a step failed or is PENDING; 2 the gate
# could not start (missing tool, bad arguments, refused setting).
#
# The gate reads no credentials. Before the first step it removes the usual
# token and signing variables from its own environment, so no step (and no
# test) can read or print them. Do not run it under "set -x" or "bash -x".
#
# Steps run under nice -n 19, cargo with CARGO_BUILD_JOBS (default 2) and
# vitest with --maxWorkers=2.
set -uo pipefail
case "$-" in *x*) echo "release-gate: refusing to run with xtrace on" >&2; exit 2 ;; esac

if [ "${SPARKDOWN_GATE_NICED:-}" != 1 ] && command -v nice >/dev/null; then
  export SPARKDOWN_GATE_NICED=1
  exec nice -n 19 bash "$0" "$@"
fi

# Pinned scenario set (see .cursor/skills/verify-sparkdown/scenarios/README.md).
# Only the PM changes this value, in a commit of its own; CODEOWNERS lists
# this file. There is no environment override.
readonly SCENARIOS_PIN="630cb4d80e6dcde2915e331fe9556ab09cc395c0526b8c3cf1162c7087535362"

RELEASE_MODE=0
VERIFY_ONLY=""
EXPORT_BINARY=""
CORE_META_OUT=""
PARTIAL_MODE=0
while [ $# -gt 0 ]; do
  case "$1" in
    --release)
      RELEASE_MODE=1
      shift
      ;;
    --verify-only)
      if [ $# -lt 2 ] || [ -z "${2//[ ,]/}" ]; then
        echo "release-gate: --verify-only requires a non-empty comma-separated list of journey IDs" >&2
        exit 2
      fi
      VERIFY_ONLY="$2"
      PARTIAL_MODE=1
      shift 2
      ;;
    --export-binary)
      if [ $# -lt 2 ] || [ -z "$2" ]; then
        echo "release-gate: --export-binary requires a non-empty path" >&2
        exit 2
      fi
      EXPORT_BINARY="$2"
      shift 2
      ;;
    --core-meta-out)
      if [ $# -lt 2 ] || [ -z "$2" ]; then
        echo "release-gate: --core-meta-out requires a non-empty path" >&2
        exit 2
      fi
      CORE_META_OUT="$2"
      shift 2
      ;;
    --)
      shift
      break
      ;;
    --*)
      echo "release-gate: unknown option: $1" >&2
      exit 2
      ;;
    *)
      break
      ;;
  esac
done
ALLOW_PENDING=0
if [ -n "${GATE_ALLOW_PENDING:-}" ] && [ "$GATE_ALLOW_PENDING" != 0 ]; then
  if [ $RELEASE_MODE -eq 1 ]; then
    echo "release-gate: GATE_ALLOW_PENDING is for local runs only; a release run refuses it" >&2
    exit 2
  fi
  ALLOW_PENDING=1
fi
SHA="${1:?usage: release-gate.sh [--release] [--verify-only <ids>] [--export-binary <path>] [--core-meta-out <path>] <sha> [expected-version]}"
EXPECT_VERSION="${2:-}"
GATE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SRC="${SRC:-https://github.com/sparkdown/sparkdown.git}"
WORK="${WORK:-${TMPDIR:-/tmp}/sparkdown-gate-${SHA:0:7}}"
SMOKE_SECONDS="${SMOKE_SECONDS:-15}"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
export CARGO_TERM_COLOR=never
export CI=true
REPO="$WORK/repo"
LOGS="$WORK/logs"
export CARGO_TARGET_DIR="$WORK/target-tmp"
BIN="$CARGO_TARGET_DIR/release/sparkdown"
START=$(date +%s)
declare -a RESULTS=()
declare -a PENDING=()
FAILED=0

case "$SRC" in
  *://*@*) echo "release-gate: SRC must not carry a user or password; use a credential helper" >&2; exit 2 ;;
esac

# No credentials in the gate's environment.
for v in GH_TOKEN GITHUB_TOKEN GH_ENTERPRISE_TOKEN NPM_TOKEN NODE_AUTH_TOKEN \
         TAURI_SIGNING_PRIVATE_KEY TAURI_SIGNING_PRIVATE_KEY_PASSWORD TAURI_PRIVATE_KEY TAURI_KEY_PASSWORD \
         APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD APPLE_ID APPLE_PASSWORD APPLE_API_KEY APPLE_API_ISSUER \
         WINDOWS_CERTIFICATE WINDOWS_CERTIFICATE_PASSWORD SSH_AUTH_SOCK; do
  unset "$v"
done

# --- build env -----------------------------------------------------------------
BUILD_ENV="${BUILD_ENV:-/workspace/build-env/env.sh}"
if [ -f "$BUILD_ENV" ]; then
  set +u
  CARGO_BIN_DIR="${CARGO_BIN_DIR:-$HOME/.cargo/bin}" source "$BUILD_ENV"
  set -u
  # The box sysroot ships its own pkg-config.
  if [ -n "${SD_SYSROOT:-}" ] && [ -x "$SD_SYSROOT/usr/bin/pkgconf" ]; then
    export PATH="$PATH:$SD_SYSROOT/usr/bin"
    export PKG_CONFIG="${PKG_CONFIG:-$SD_SYSROOT/usr/bin/pkgconf}"
  fi
  BUILD_ENV_NOTE="build env: $BUILD_ENV"
else
  [ -d "$HOME/.cargo/bin" ] && export PATH="$HOME/.cargo/bin:$PATH"
  BUILD_ENV_NOTE="build env: system toolchain (no $BUILD_ENV)"
fi

# A fresh box can have rustup with no default toolchain: use stable then.
if command -v rustup >/dev/null && [ -z "${RUSTUP_TOOLCHAIN:-}" ] && ! rustup show active-toolchain >/dev/null 2>&1; then
  export RUSTUP_TOOLCHAIN=stable
  BUILD_ENV_NOTE="$BUILD_ENV_NOTE; no default Rust toolchain, using RUSTUP_TOOLCHAIN=stable"
fi

missing=()
for t in git node npm npx cargo python3 xvfb-run timeout setsid; do
  command -v "$t" >/dev/null || missing+=("$t")
done
cargo audit --version >/dev/null 2>&1 || missing+=("cargo-audit")
if [ ${#missing[@]} -gt 0 ]; then
  echo "release-gate: missing tools: ${missing[*]}" >&2
  exit 2
fi

cleanup() {
  if [ -n "${SMOKE_PGID:-}" ]; then kill -TERM -- "-$SMOKE_PGID" 2>/dev/null; fi
  if [ "${KEEP_TARGET:-}" != 1 ]; then rm -rf "$CARGO_TARGET_DIR"; fi
}
trap cleanup EXIT

mkdir -p "$WORK" "$LOGS"
rm -rf "$REPO" "$CARGO_TARGET_DIR"
find "$LOGS" -mindepth 1 -maxdepth 1 -name '*.log' -type f -delete
[ -f "$WORK/KEEP" ] || echo "SparkDown release gate work dir. Keep during cleanup." > "$WORK/KEEP"

echo "=== gate start $(date '+%Y-%m-%d %H:%M:%S %Z') ==="
echo "$BUILD_ENV_NOTE"
[ $RELEASE_MODE -eq 1 ] && echo "mode: release (PENDING fails, GATE_ALLOW_PENDING refused)"
[ $ALLOW_PENDING -eq 1 ] && echo "mode: GATE_ALLOW_PENDING=1 (local only; this run is not valid for a release)"
free_gb=$(df -Pk "$WORK" | awk 'NR==2 {print int($4/1048576)}')
echo "free space in $WORK: ${free_gb}G"
[ "${free_gb:-0}" -lt 25 ] && echo "WARNING: less than 25G free"

# step <name> <command...>: run, log to $LOGS/<name>.log, record PASS/FAIL.
step() {
  local name="$1"; shift
  local t0 rc dt
  echo "==> $name"
  t0=$(date +%s)
  "$@" > "$LOGS/$name.log" 2>&1
  rc=$?
  dt=$(( $(date +%s) - t0 ))
  if [ $rc -eq 0 ]; then
    RESULTS+=("PASS  ${dt}s  $name")
  else
    RESULTS+=("FAIL  ${dt}s  $name  (exit $rc, see $LOGS/$name.log)")
    FAILED=1
    tail -n 12 "$LOGS/$name.log" | sed 's/^/      | /'
  fi
  return 0
}

# pending <name> <reason>: a step that cannot run on this commit yet.
pending() {
  echo "==> $1"
  echo "PENDING: $2" | tee "$LOGS/$1.log"
  RESULTS+=("PEND  0s  $1  ($2)")
  PENDING+=("$1")
}

# --- 1. clone ------------------------------------------------------------------
clone() {
  git clone --quiet --no-checkout "$SRC" "$REPO" || return 1
  if ! git -C "$REPO" cat-file -e "$SHA^{commit}" 2>/dev/null; then
    git -C "$REPO" fetch --quiet origin "$SHA" || return 1
  fi
  git -C "$REPO" -c advice.detachedHead=false checkout --quiet --detach "$SHA" || return 1
  git -C "$REPO" fetch --quiet --tags origin 2>/dev/null || true
  git -C "$REPO" rev-parse HEAD 'HEAD^{tree}'
}
step clone clone
if [ ! -d "$REPO/.git" ] || ! git -C "$REPO" rev-parse -q --verify HEAD >/dev/null; then
  printf '%s\n' "${RESULTS[@]}"; echo "GATE: FAILED"; exit 1
fi
FULL_SHA=$(git -C "$REPO" rev-parse HEAD)
echo "commit $FULL_SHA tree $(git -C "$REPO" rev-parse 'HEAD^{tree}')"
CONF_VERSION=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "$REPO/src-tauri/tauri.conf.json")
echo "tauri.conf.json version: $CONF_VERSION"
VERSION="${EXPECT_VERSION:-$CONF_VERSION}"

# --- 2. versions agree -------------------------------------------------------
versions_agree() {
  python3 - "$REPO" "$VERSION" <<'PY'
import json, sys, tomllib
repo, want = sys.argv[1], sys.argv[2]
found = {}
found["tauri"] = json.load(open(f"{repo}/src-tauri/tauri.conf.json"))["version"]
found["cargo"] = tomllib.load(open(f"{repo}/src-tauri/Cargo.toml", "rb"))["package"]["version"]
lock = tomllib.load(open(f"{repo}/src-tauri/Cargo.lock", "rb"))
found["cargo.lock"] = next(p["version"] for p in lock["package"] if p["name"] == "sparkdown")
found["package"] = json.load(open(f"{repo}/frontend/package.json"))["version"]
pl = json.load(open(f"{repo}/frontend/package-lock.json"))
found["lock"] = pl["version"]
found["lock[]"] = pl["packages"][""]["version"]
print(" ".join(f"{k}={v}" for k, v in found.items()))
bad = {k: v for k, v in found.items() if v != want}
if bad:
    print(f"expected {want}, mismatched: {bad}")
    sys.exit(1)
PY
}
step versions-agree versions_agree

# --- 3. frontend ---------------------------------------------------------------
in_frontend() { (cd "$REPO/frontend" && "$@"); }
step npm-ci      in_frontend npm ci --no-fund
step tsc-noemit  in_frontend npx --no-install tsc --noEmit
step npm-test    in_frontend npx --no-install vitest run --maxWorkers=2
step npm-build   in_frontend npm run build
# Same retry as CI (up to 3 attempts, 15 s apart), but only when the output
# shows a registry or network error. Audit findings fail on the first attempt.
npm_audit() {
  local attempt=1 max=3 rc out
  while :; do
    out=$(cd "$REPO/frontend" && npm audit --audit-level=high 2>&1); rc=$?
    printf '%s
' "$out"
    [ $rc -eq 0 ] && return 0
    if [ $attempt -ge $max ] || ! printf '%s
' "$out" | grep -qiE 'ECONNRESET|ETIMEDOUT|ESOCKETTIMEDOUT|EAI_AGAIN|ENOTFOUND|ECONNREFUSED|ENETUNREACH|EHOSTUNREACH|socket hang up|network (error|request)|audit endpoint returned an error|code E(429|5[0-9][0-9])|(429|500|502|503|504) (Too Many|Internal|Bad Gateway|Service Unavailable|Gateway)'; then
      return $rc
    fi
    echo "npm audit: registry or network error (exit $rc); retry $attempt/$max in 15s"
    attempt=$((attempt + 1))
    sleep 15
  done
}
step npm-audit   npm_audit

# --- 4. rust -------------------------------------------------------------------
in_rust() { (cd "$REPO/src-tauri" && "$@"); }
step cargo-fmt     in_rust cargo fmt --check
step cargo-clippy  in_rust cargo clippy --all-targets -- -D warnings
# The permission tests in context.rs skip themselves when the dir they make
# read-only can still be removed, as it can for root; a skip must not stand in
# for a pass, so the gate does not run them as root.
not_root() { [ "$(id -u)" != 0 ] || { echo "the Rust tests must not run as root: permission tests would skip"; return 1; }; }
step cargo-not-root not_root
step cargo-test    in_rust cargo test

worker_npm_ci() {
  # check-fix-tests.py runs the vitest files a checked commit changed, and a
  # *.test.ts under worker/ runs there with the checkout's worker/node_modules
  # linked into its worktree. Install those packages, as frontend/ is installed
  # above. A commit without worker/package-lock.json has nothing to install.
  if [ ! -f "$REPO/worker/package-lock.json" ]; then
    echo "no worker/package-lock.json in this commit; nothing to install"
    return 0
  fi
  (cd "$REPO/worker" && npm ci --no-fund)
}
step worker-npm-ci worker_npm_ci

# --- 5. fix commits have a test that fails on the parent -----------------------
# The gate's own copy of the check is used, so older commits are checked too.
fix_tests() {
  local tool="$GATE_DIR/check-fix-tests.py"
  [ -f "$tool" ] || tool="$REPO/scripts/check-fix-tests.py"
  [ -f "$tool" ] || { echo "check-fix-tests.py not found"; return 1; }
  echo "using $tool"
  mkdir -p "$WORK/fix-tests-tmp"
  # SPARKDOWN_RELEASE_GATE makes the script refuse a replacement suite command: the gate always runs the real suite.
  (cd "$REPO" && SPARKDOWN_RELEASE_GATE=1 python3 "$tool" --since-last-tag --head HEAD --workdir "$WORK/fix-tests-tmp")
}
step fix-tests fix_tests

step cargo-audit in_rust cargo audit

# --- 6. repo scripts -----------------------------------------------------------
step release-gate-script bash "$REPO/scripts/check-release-gate.sh"
shell_syntax() {
  local rc=0 f n=0
  while IFS= read -r f; do
    n=$((n + 1))
    bash -n "$REPO/$f" || { echo "syntax error: $f"; rc=1; }
  done < <(git -C "$REPO" ls-files '*.sh')
  echo "$n shell scripts checked"
  return $rc
}
step shell-syntax shell_syntax

# --- 7. linux release build ----------------------------------------------------
linux_release_build() {
  (cd "$REPO" && frontend/node_modules/.bin/tauri build --bundles deb)
}
step linux-release-build linux_release_build
step release-binary-gate bash "$REPO/scripts/check-release-gate.sh" "$BIN"
if [ -n "$EXPORT_BINARY" ]; then
  export_binary() {
    if [ "$(basename "$EXPORT_BINARY")" != sparkdown ]; then
      echo "exported release binary must be named sparkdown: $EXPORT_BINARY"
      return 1
    fi
    [ -f "$BIN" ] || { echo "release binary not found at $BIN"; return 1; }
    mkdir -p "$(dirname "$EXPORT_BINARY")"
    cp -f "$BIN" "$EXPORT_BINARY"
    chmod +x "$EXPORT_BINARY"
    sha256sum "$EXPORT_BINARY"
  }
  step export-binary export_binary
fi

# --- 8. smoke ------------------------------------------------------------------
smoke_version() {
  local out rc
  out=$("$BIN" --version 2>&1); rc=$?; echo "$out"; echo "exit $rc"
  [ $rc -eq 0 ] && [ "$out" = "SparkDown $VERSION" ]
}
smoke_help() {
  local out rc
  out=$("$BIN" --help 2>&1); rc=$?; echo "$out" | head -20; echo "exit $rc"
  [ $rc -eq 0 ]
}
smoke_headless() {
  local R="$WORK/smoke" rc pid
  rm -rf "$R"
  mkdir -p "$R/project" "$R/home" "$R/config" "$R/data" "$R/cache" "$R/runtime"
  chmod 700 "$R/runtime"
  printf '# smoke\n' > "$R/project/README.md"
  # Own session, so the whole process group (and nothing else) is stopped after.
  HOME="$R/home" XDG_CONFIG_HOME="$R/config" XDG_DATA_HOME="$R/data" XDG_CACHE_HOME="$R/cache" \
  XDG_RUNTIME_DIR="$R/runtime" setsid timeout "$SMOKE_SECONDS" xvfb-run -a "$BIN" "$R/project" &
  pid=$!
  SMOKE_PGID=$pid
  wait "$pid"; rc=$?
  kill -TERM -- "-$pid" 2>/dev/null; sleep 1
  kill -KILL -- "-$pid" 2>/dev/null
  SMOKE_PGID=
  echo "exit $rc (124 = still running after ${SMOKE_SECONDS}s)"
  [ $rc -eq 124 ] && ! grep -qiE 'panicked|fatal' "$LOGS/smoke-headless.log"
}
step smoke-version  smoke_version
step smoke-help     smoke_help
step smoke-headless smoke_headless

# --- 9. verify-sparkdown (scripted UI journeys) --------------------------------
SKILL="$REPO/.cursor/skills/verify-sparkdown"
if [ -f "$SKILL/scripts/verify.py" ]; then
  scenarios_pin() {
    local got
    got=$(cd "$SKILL/scripts" && python3 verify.py --print-scenarios-hash) || return 1
    echo "checkout: $got"; echo "pinned:   $SCENARIOS_PIN"
    [ "$got" = "$SCENARIOS_PIN" ]
  }
  step verify-scenarios-pin scenarios_pin
  # Reads results.json, not only the exit code: every journey must be PASS.
  # PARTIAL (or any other status) fails. DESKTOP passes only when the row
  # names its evidence ("evidence": a path or a list of paths, relative to the
  # evidence dir) and each file exists and is not empty.
  verify_results() {
    python3 - "$1" "$2" "$FULL_SHA" "$BIN" <<'PY'
import hashlib, json, os, sys
path, ev, sha, binp = sys.argv[1:5]
res = json.load(open(path))
rows = res.get("journeys") or []
bad = []
if not rows:
    bad.append("results.json lists no journeys")
if res.get("repo_head") and res["repo_head"] != sha:
    bad.append(f"results.json is for {res['repo_head']}, not {sha}")
h = hashlib.sha256(open(binp, "rb").read()).hexdigest()
if res.get("binary_sha256") != h:
    bad.append("binary sha256 in results.json does not match the gate's binary")
for r in rows:
    jid, st = r.get("id", "?"), r.get("status", "?")
    if st == "PASS":
        verdict = "ok"
    elif st == "DESKTOP":
        att = r.get("evidence")
        files = [att] if isinstance(att, str) else list(att or [])
        missing = [f for f in files
                   if not os.path.isfile(os.path.join(ev, f)) or os.path.getsize(os.path.join(ev, f)) == 0]
        if not files:
            verdict = "FAIL (DESKTOP with no evidence attached)"
        elif missing:
            verdict = "FAIL (DESKTOP evidence missing: " + ", ".join(missing) + ")"
        else:
            verdict = "ok (DESKTOP, evidence: " + ", ".join(files) + ")"
    else:
        verdict = f"FAIL ({st})"
    print(f"{jid:5} {st:8} {verdict}")
    if not verdict.startswith("ok"):
        bad.append(f"{jid} {st}")
if bad:
    print("verify-ui FAILED: " + "; ".join(bad))
    sys.exit(1)
print(f"verify-ui: {len(rows)} journeys ok")
PY
  }
  verify_ui() {
    local ev="$WORK/verify-evidence" rc
    if [ -n "${VERIFY_ENV:-}" ]; then set +u; source "$VERIFY_ENV"; set -u; fi
    rm -rf "$ev"; mkdir -p "$ev"
    if ! (cd "$SKILL/scripts" && python3 harness.py up); then
      (cd "$SKILL/scripts" && python3 harness.py down)
      return 1
    fi
    if [ -n "$VERIFY_ONLY" ]; then
      (cd "$SKILL/scripts" && python3 verify.py --bin "$BIN" --evidence "$ev" --repo "$REPO" --only "$VERIFY_ONLY"); rc=$?
    else
      (cd "$SKILL/scripts" && python3 verify.py --bin "$BIN" --evidence "$ev" --repo "$REPO"); rc=$?
    fi
    (cd "$SKILL/scripts" && python3 harness.py down)
    echo "verify.py exit $rc; evidence: $ev"
    [ -f "$ev/results.json" ] || { echo "no results.json"; return 1; }
    verify_results "$ev/results.json" "$ev"
  }
  step verify-ui verify_ui
else
  pending verify-scenarios-pin "verify-sparkdown is not in this commit"
  pending verify-ui "verify-sparkdown is not in this commit; the hand-run UI pass still applies"
fi

# --- 10. no signing secrets in the gate's logs ---------------------------------
# The gate's own copy of the scanner is used. A hit names the file and line only.
secret_scan() {
  local tool="$GATE_DIR/scan-secrets.py" f
  [ -f "$tool" ] || tool="$REPO/scripts/scan-secrets.py"
  [ -f "$tool" ] || { echo "scan-secrets.py not found"; return 1; }
  local -a files=()
  for f in "$LOGS"/*.log; do
    [ "$f" = "$LOGS/secret-scan.log" ] || files+=("$f")
  done
  echo "using $tool on ${#files[@]} log files in $LOGS"
  python3 "$tool" "${files[@]}"
}
step secret-scan secret_scan

# --- summary -------------------------------------------------------------------
echo
echo "================ GATE SUMMARY @ ${FULL_SHA:0:12} ================"
printf '%s\n' "${RESULTS[@]}"
# Every No-Test-Reason opt-out that fix-tests accepted, by commit.
if [ -f "$LOGS/fix-tests.log" ] && grep -q '^NO-TEST OPT-OUT ' "$LOGS/fix-tests.log"; then
  echo "fix-tests opt-outs (No-Test-Reason):"
  grep '^NO-TEST OPT-OUT ' "$LOGS/fix-tests.log" | sed 's/^/  /'
else
  echo "fix-tests opt-outs (No-Test-Reason): none"
fi
# Every refactor: commit that fix-tests let through without a test (the suite passed on both sides).
if [ -f "$LOGS/fix-tests.log" ] && grep -q '^REFACTOR EXEMPT [0-9a-f]\{40\} ' "$LOGS/fix-tests.log"; then
  echo "fix-tests refactor exemptions:"
  grep '^REFACTOR EXEMPT [0-9a-f]\{40\} ' "$LOGS/fix-tests.log" | sed 's/^/  /'
else
  echo "fix-tests refactor exemptions: none"
fi
# Every commit that changed only test files and that fix-tests let through (the suite passed on the commit).
if [ -f "$LOGS/fix-tests.log" ] && grep -q '^TEST-ONLY EXEMPT [0-9a-f]\{40\} ' "$LOGS/fix-tests.log"; then
  echo "fix-tests test-only exemptions:"
  grep '^TEST-ONLY EXEMPT [0-9a-f]\{40\} ' "$LOGS/fix-tests.log" | sed 's/^/  /'
else
  echo "fix-tests test-only exemptions: none"
fi
# Every bump by dependabot[bot] that fix-tests let through because it adds or drops a crate or a package (the suite
# passed on both sides).
if [ -f "$LOGS/fix-tests.log" ] && grep -q '^DEPENDABOT EXEMPT [0-9a-f]\{40\} ' "$LOGS/fix-tests.log"; then
  echo "fix-tests dependabot exemptions:"
  grep '^DEPENDABOT EXEMPT [0-9a-f]\{40\} ' "$LOGS/fix-tests.log" | sed 's/^/  /'
else
  echo "fix-tests dependabot exemptions: none"
fi
echo "total: $(( $(date +%s) - START ))s   logs: $LOGS"
FINAL_RC=0
if [ $FAILED -ne 0 ]; then
  FINAL_RC=1
elif [ ${#PENDING[@]} -gt 0 ] && [ $ALLOW_PENDING -ne 1 ]; then
  FINAL_RC=1
fi
if [ -n "$CORE_META_OUT" ]; then
  FULL_TREE=$(git -C "$REPO" rev-parse 'HEAD^{tree}' 2>/dev/null || echo "")
  BIN_FOR_HASH="$BIN"
  [ -n "$EXPORT_BINARY" ] && [ -f "$EXPORT_BINARY" ] && BIN_FOR_HASH="$EXPORT_BINARY"
  python3 - "$CORE_META_OUT" "$FULL_SHA" "$FULL_TREE" "$BIN_FOR_HASH" "$SCENARIOS_PIN"     "${GATE_RUN_ID:-}" "${GATE_RUN_ATTEMPT:-}" "$VERIFY_ONLY" "$FINAL_RC" "$FAILED" "${#PENDING[@]}"     "${RESULTS[@]}" <<'PY'
import hashlib, json, os, pathlib, sys
(out, commit, tree, bin_path, pin, run_id, run_attempt, verify_only,
 rc, failed, pending_count, *results) = sys.argv[1:]
bin_sha = ""
if bin_path and os.path.isfile(bin_path):
    h = hashlib.sha256()
    with open(bin_path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    bin_sha = h.hexdigest()
meta = {
    "schema_version": 1,
    "commit": commit,
    "tree": tree,
    "binary_sha256": bin_sha,
    "scenarios_sha256": pin,
    "run_id": run_id,
    "run_attempt": run_attempt,
    "verify_only": [x.strip() for x in verify_only.split(",") if x.strip()],
    "exit_code": int(rc),
    "failed_count": int(failed),
    "pending_count": int(pending_count),
    "core_steps_ok": int(rc) == 0 and int(failed) == 0 and int(pending_count) == 0,
    "results": results,
}
p = pathlib.Path(out)
p.parent.mkdir(parents=True, exist_ok=True)
p.write_text(json.dumps(meta, sort_keys=True, indent=2) + "\n", encoding="utf-8")
PY
fi
if [ $FAILED -ne 0 ]; then
  [ ${#PENDING[@]} -gt 0 ] && echo "PENDING: ${PENDING[*]}"
  echo "GATE: FAILED"; exit 1
fi
if [ ${#PENDING[@]} -gt 0 ]; then
  if [ $ALLOW_PENDING -eq 1 ]; then
    echo "GATE: NOT A RELEASE PASS. No step failed, but ${#PENDING[@]} step(s) are PENDING (${PENDING[*]})."
    echo "      GATE_ALLOW_PENDING=1 was used (local only); a release run fails on PENDING."
    exit 0
  fi
  echo "GATE: FAILED, ${#PENDING[@]} step(s) PENDING (${PENDING[*]}). PENDING fails the gate."
  exit 1
fi
if [ $PARTIAL_MODE -eq 1 ]; then
  echo "GATE: CORE PASS (partial run; awaiting shard finalization)"
  exit 0
fi
echo "GATE: ALL PASS"
