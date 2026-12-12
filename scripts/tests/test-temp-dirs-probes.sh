#!/bin/bash
# Probes for scripts/tests/test-temp-dirs.sh. Each case copies the src-tauri
# files the check lists into a scratch git repo, adds one small test file with
# the case, stages it, and runs the check with TEST_TEMP_DIRS_ROOT. A case that
# must be reported has to show up as a FAIL line for that file; a case that is
# fine must leave the check at exit 0.
# Run: bash scripts/tests/test-temp-dirs-probes.sh
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CHECK="$ROOT/scripts/tests/test-temp-dirs.sh"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
fails=0
n=0

# case <fail|pass> <name> <rust test body>
case_() {
    local want="$1" name="$2" body="$3"
    local d="$WORK/c$n"
    n=$((n + 1))
    mkdir -p "$d/src-tauri/src/remote"
    local f
    for f in remote/mod.rs commands.rs watcher.rs; do
        mkdir -p "$d/src-tauri/src/$(dirname "$f")"
        git -C "$ROOT" show ":src-tauri/src/$f" > "$d/src-tauri/src/$f" 2>/dev/null ||
            cp "$ROOT/src-tauri/src/$f" "$d/src-tauri/src/$f"
    done
    {
        echo '#[cfg(test)]'
        echo 'mod tests {'
        printf '%s\n' "$body"
        echo '}'
    } > "$d/src-tauri/src/probe_case.rs"
    git -C "$d" init -q .
    git -C "$d" add -A
    local out code
    out="$(TEST_TEMP_DIRS_ROOT="$d" bash "$CHECK" 2>&1)"
    code=$?
    local hit=no
    if printf '%s\n' "$out" | grep -q '^FAIL src-tauri/src/probe_case.rs'; then hit=yes; fi
    local ok=no
    if [ "$want" = fail ] && [ "$hit" = yes ]; then ok=yes; fi
    if [ "$want" = pass ] && [ "$code" -eq 0 ]; then ok=yes; fi
    if [ "$ok" = yes ]; then
        echo "ok   $name (expect $want)"
    else
        echo "FAIL $name (expect $want, exit $code)"
        printf '%s\n' "$out" | sed 's/^/     /'
        fails=$((fails + 1))
    fi
}

# Fixed names
case_ fail "fixed literal" '#[test]
fn a() { let d = std::env::temp_dir().join("sparkdown_probe"); }'
case_ fail "fixed name held in a variable" '#[test]
fn a() { let fixed = "sparkdown_probe"; let d = std::env::temp_dir().join(fixed); }'
case_ fail "fixed name held in a variable, borrowed" '#[test]
fn a() { let fixed = "sparkdown_probe"; let d = std::env::temp_dir().join(&fixed); }'
case_ fail "fixed name held in a variable, temp folder in a variable" '#[test]
fn a() { let t = std::env::temp_dir(); let fixed = "sparkdown_probe"; let d = t.join(fixed); }'
case_ fail "concat! name" '#[test]
fn a() { let d = std::env::temp_dir().join(concat!("sparkdown", "_probe")); }'
case_ fail "Path::new(&temp_dir()).join" '#[test]
fn a() { let d = std::path::Path::new(&std::env::temp_dir()).join("sparkdown_probe"); }'
case_ fail "PathBuf::from(temp_dir()).join" '#[test]
fn a() { let d = PathBuf::from(std::env::temp_dir()).join("sparkdown_probe"); }'
case_ fail "fixed name written straight into the temp folder" '#[test]
fn a() { let dir = std::env::temp_dir(); let p = dir.join("sparkdown-probe.txt"); }'
case_ pass "name with the process id" '#[test]
fn a() { let d = std::env::temp_dir().join(format!("probe-{}", std::process::id())); }'
case_ pass "name with the process id held in a variable" '#[test]
fn a() { let n = format!("probe-{}", std::process::id()); let d = std::env::temp_dir().join(&n); }'
case_ pass "tempfile folder" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let d = g.path().join("probe"); }'

# Bindings are read per function and in source order
case_ fail "fixed name bound before the join, shadowed after it" '#[test]
fn a() { let n = "sparkdown_probe"; let d = std::env::temp_dir().join(n); let n = format!("p-{}", std::process::id()); let e = std::env::temp_dir().join(&n); }'
case_ pass "unique name bound before the join, fixed name bound after it" '#[test]
fn a() { let n = format!("p-{}", std::process::id()); let d = std::env::temp_dir().join(&n); let n = "sparkdown_probe"; let e = n.len(); }'
case_ pass "unique name bound before the join, fixed name bound after it, temp folder in a variable" '#[test]
fn a() { let t = std::env::temp_dir(); let n = format!("p-{}", std::process::id()); let d = t.join(&n); let n = "sparkdown_probe"; let e = n.len(); }'
case_ fail "fixed name bound before the join, unique name bound after it" '#[test]
fn a() { let n = "sparkdown_probe"; let d = std::env::temp_dir().join(n); let n = format!("p-{}", std::process::id()); let e = n.len(); }'
case_ fail "fixed name in this function, same name unique in another function" '#[test]
fn a() { let n = "sparkdown_probe"; let d = std::env::temp_dir().join(n); }
#[test]
fn b() { let n = format!("p-{}", std::process::id()); let d = std::env::temp_dir().join(&n); }'
case_ pass "unique name in this function, same name fixed in another function" '#[test]
fn a() { let n = format!("p-{}", std::process::id()); let d = std::env::temp_dir().join(&n); }
#[test]
fn b() { let n = "sparkdown_probe"; let e = n.len(); }'
case_ pass "unique name in this function, same name fixed in another function, temp folder in a variable" '#[test]
fn a() { let t = std::env::temp_dir(); let n = format!("p-{}", std::process::id()); let d = t.join(&n); }
#[test]
fn b() { let n = "sparkdown_probe"; let e = n.len(); }'

# Guards dropped too early, and guards dropped as the last statement
case_ fail "let _ = tempdir()" '#[test]
fn a() { let _ = tempfile::tempdir().unwrap(); }'
case_ fail ".path() on the temporary guard" '#[test]
fn a() { let p = tempfile::tempdir().unwrap().path().to_path_buf(); }'
case_ fail "early drop" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); drop(g); assert!(p.exists()); }'
case_ fail "early close" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); g.close().unwrap(); assert!(p.exists()); }'
case_ fail "early close with ?" '#[test]
fn a() -> std::io::Result<()> { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); g.close()?; assert!(p.exists()); Ok(()) }'
case_ pass "final drop" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); assert!(p.exists()); drop(g); }'
case_ pass "final close" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); assert!(p.exists()); g.close(); }'
case_ pass "final close().unwrap()" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); assert!(p.exists()); g.close().unwrap(); }'
case_ pass "final close().expect()" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); assert!(p.exists()); g.close().expect("close"); }'
case_ pass "final close()?" '#[test]
fn a() -> std::io::Result<()> { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); assert!(p.exists()); g.close()?; }'

# Guards moved to another binding or into an inner block
case_ fail "moved into an inner block that ends early" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); { let inner = g; } assert!(p.exists()); }'
case_ fail "moved to another binding and dropped" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); let moved = g; drop(moved); assert!(p.exists()); }'
case_ fail "moved to another binding and closed" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); let moved = g; moved.close().unwrap(); assert!(p.exists()); }'
case_ fail "moved into _" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); let _ = g; assert!(p.exists()); }'
case_ pass "moved to another binding that lives to the end" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); let moved = g; assert!(p.exists()); }'
case_ pass "moved to another binding dropped at the end" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); let moved = g; assert!(p.exists()); drop(moved); }'
case_ pass "moved into an inner block that is the last statement" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); assert!(p.exists()); { let inner = g; } }'

if [ "$fails" -ne 0 ]; then
    echo "$fails probe(s) failed"
    exit 1
fi
echo "ok: all $n probes behave as expected"
