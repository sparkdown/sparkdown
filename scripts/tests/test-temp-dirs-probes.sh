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
# Check the copy of the guard in HEAD, not the working tree: when
# scripts/check-fix-tests.py runs the changed tests on the parent commit, it
# writes the new test scripts into the working tree, so the working tree there
# holds the new guard. HEAD is the parent during that run and the commit itself
# otherwise.
if git -C "$ROOT" rev-parse --verify -q HEAD >/dev/null 2>&1 &&
    git -C "$ROOT" show HEAD:scripts/tests/test-temp-dirs.sh > "$WORK/guard.sh" 2>/dev/null; then
    CHECK="$WORK/guard.sh"
fi
fails=0
n=0

# case <fail|pass> <name> <rust test body> [bare]
# With bare, the body is written at file level instead of inside a #[cfg(test)] mod.
case_() {
    local want="$1" name="$2" body="$3" bare="${4:-}"
    local d="$WORK/c$n"
    n=$((n + 1))
    mkdir -p "$d/src-tauri/src/remote"
    local f
    for f in remote/mod.rs commands.rs watcher.rs; do
        mkdir -p "$d/src-tauri/src/$(dirname "$f")"
        git -C "$ROOT" show ":src-tauri/src/$f" > "$d/src-tauri/src/$f" 2>/dev/null ||
            cp "$ROOT/src-tauri/src/$f" "$d/src-tauri/src/$f"
    done
    if [ "$bare" = bare ]; then
        # The case is written at file level, outside any module.
        printf '%s\n' "$body" > "$d/src-tauri/src/probe_case.rs"
    else
        {
            echo '#[cfg(test)]'
            echo 'mod tests {'
            printf '%s\n' "$body"
            echo '}'
        } > "$d/src-tauri/src/probe_case.rs"
    fi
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

# (a) Bare test functions at file level, outside any #[cfg(test)] mod
case_ fail "bare #[test] fn: early drop" '#[test]
fn bare_case() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); drop(g); assert!(p.exists()); }' bare
case_ fail "bare #[test] fn: let _ = tempdir()" '#[test]
fn bare_case() { let _ = tempfile::tempdir().unwrap(); }' bare
case_ fail "bare #[test] fn: temp folder in a variable, fixed name" '#[test]
fn bare_case() { let t = std::env::temp_dir(); let d = t.join("sparkdown_probe"); }' bare
case_ fail "bare #[cfg(test)] fn: early drop" '#[cfg(test)]
fn bare_case() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); drop(g); assert!(p.exists()); }' bare
case_ pass "bare #[test] fn: own tempfile folder" '#[test]
fn bare_case() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); assert!(p.exists()); }' bare
case_ pass "bare #[test] fn: final drop" '#[test]
fn bare_case() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); assert!(p.exists()); drop(g); }' bare

# (b) A nested function's binding does not reach the outer function
case_ fail "nested fn binds unique name, outer fixed name" '#[test]
fn a() { let n = "sparkdown_probe"; fn helper() { let n = format!("p-{}", std::process::id()); let _ = n.len(); } let d = std::env::temp_dir().join(n); }'
case_ pass "nested fn binds fixed name, outer unique name" '#[test]
fn a() { let n = format!("p-{}", std::process::id()); fn helper() { let n = "sparkdown_probe"; let _ = n.len(); } let d = std::env::temp_dir().join(&n); }'
case_ fail "nested fn binds unique name, outer fixed name, temp folder in a variable" '#[test]
fn a() { let t = std::env::temp_dir(); let n = "sparkdown_probe"; fn helper() { let n = format!("p-{}", std::process::id()); let _ = n.len(); } let d = t.join(n); }'
case_ pass "nested fn binds fixed name, outer unique name, temp folder in a variable" '#[test]
fn a() { let t = std::env::temp_dir(); let n = format!("p-{}", std::process::id()); fn helper() { let n = "sparkdown_probe"; let _ = n.len(); } let d = t.join(&n); }'
case_ fail "fixed name bound inside the nested fn itself" '#[test]
fn a() { fn helper() { let n = "sparkdown_probe"; let d = std::env::temp_dir().join(n); let _ = d; } helper(); }'

# (c) A temp_dir() binding reassigned to a unique folder
case_ pass "temp folder variable reassigned to a unique folder" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let mut t = std::env::temp_dir(); t = g.path().to_path_buf(); let f = t.join("file.txt"); assert!(f.starts_with(g.path())); }'
case_ pass "temp folder variable shadowed by a unique folder" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let t = std::env::temp_dir(); let t = g.path().to_path_buf(); let f = t.join("file.txt"); assert!(f.starts_with(g.path())); }'
case_ fail "temp folder variable still the temp folder, fixed name" '#[test]
fn a() { let t = std::env::temp_dir(); let d = t.join("sparkdown_probe"); let _ = d; }'
case_ fail "temp folder variable reassigned to the temp folder again, fixed name" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let mut t = g.path().to_path_buf(); t = std::env::temp_dir(); let d = t.join("sparkdown_probe"); let _ = d; }'

# (d) const, plain assignment, guard moved into a Vec
case_ fail "fixed name from a const" '#[test]
fn a() { const NAME: &str = "sparkdown_probe"; let d = std::env::temp_dir().join(NAME); let _ = d; }'
case_ pass "const with a fixed name that is not joined" '#[test]
fn a() { let n = format!("probe-{}", std::process::id()); const NAME: &str = "sparkdown_probe"; let _ = NAME; let d = std::env::temp_dir().join(&n); let _ = d; }'
case_ fail "fixed name from a plain assignment" '#[test]
fn a() { let mut n = format!("p-{}", std::process::id()); n = "sparkdown_probe".to_string(); let d = std::env::temp_dir().join(&n); let _ = d; }'
case_ pass "fixed name assigned, then assigned a unique name before the join" '#[test]
fn a() { let mut n = String::new(); n = "sparkdown_probe".to_string(); n = format!("p-{}", std::process::id()); let d = std::env::temp_dir().join(&n); let _ = d; }'
case_ fail "guard moved into a Vec that is dropped early" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); let mut v = Vec::new(); v.push(g); drop(v); assert!(p.exists()); }'
case_ fail "guard moved into a Vec that is cleared early" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); let mut v = Vec::new(); v.push(g); v.clear(); assert!(p.exists()); }'
case_ fail "guard moved into a vec![] binding dropped early" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); let v = vec![g]; drop(v); assert!(p.exists()); }'
case_ pass "guard moved into a Vec that lives to the end" '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); let mut v = Vec::new(); v.push(g); assert!(p.exists()); }'

# Reassignments after the join, scope of a reassignment, a last clear() or drain()
case_ fail 'temp folder variable reassigned after the join' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let mut t = std::env::temp_dir(); let d = t.join("sparkdown_probe"); t = g.path().to_path_buf(); let _ = (d, t); }'
case_ fail 'temp folder variable shadowed after the join' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let t = std::env::temp_dir(); let d = t.join("sparkdown_probe"); let t = g.path().to_path_buf(); let _ = (d, t); }'
case_ pass 'temp folder variable reassigned in an inner block that also holds the join' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let mut t = std::env::temp_dir(); if true { t = g.path().to_path_buf(); let f = t.join("file.txt"); let _ = f; } }'
case_ fail 'temp folder variable shadowed in an inner block, fixed name joined after it' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let t = std::env::temp_dir(); { let t = g.path().to_path_buf(); let _ = t.join("file.txt"); } let d = t.join("sparkdown_probe"); let _ = d; }'
case_ fail 'temp folder variable rebound in a nested fn, fixed name joined in the outer fn' '#[test]
fn a() { let t = std::env::temp_dir(); fn helper() { let t = std::path::PathBuf::from("x"); let _ = t; } let d = t.join("sparkdown_probe"); let _ = d; }'
case_ pass 'temp folder variable bound, reassigned and joined in one inner block' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); { let mut t = std::env::temp_dir(); t = g.path().to_path_buf(); let f = t.join("file.txt"); let _ = f; } }'
case_ pass 'guard moved into a Vec that is cleared as the last statement' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); let mut v = Vec::new(); v.push(g); assert!(p.exists()); v.clear(); }'
case_ pass 'guard moved into a Vec that is drained as the last statement' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); let mut v = Vec::new(); v.push(g); assert!(p.exists()); v.drain(..); }'
case_ fail 'guard moved into a Vec that is drained early' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let p = g.path().to_path_buf(); let mut v = Vec::new(); v.push(g); v.drain(..); assert!(p.exists()); }'

# A let shadow is block-scoped; a plain assignment carries over after its block
case_ fail 'outer temp folder binding, let shadow in a closed inner block, fixed name joined after it' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let t = std::env::temp_dir(); { let t = g.path().to_path_buf(); let _ = t; } let d = t.join("sparkdown_probe"); let _ = d; }'
case_ pass 'temp folder variable assigned a unique folder in a closed inner block, joined after it' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let mut t = std::env::temp_dir(); { t = g.path().to_path_buf(); } let f = t.join("file.txt"); let _ = f; }'
case_ fail 'unique folder variable assigned the temp folder in a closed inner block, fixed name joined after it' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let mut t = g.path().to_path_buf(); { t = std::env::temp_dir(); } let d = t.join("sparkdown_probe"); let _ = d; }'
case_ fail 'unique folder variable assigned the temp folder in a closed inner block, then a nested block, fixed name' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let mut t = g.path().to_path_buf(); if true { t = std::env::temp_dir(); } let d = t.join("sparkdown_probe"); assert!(d.starts_with(&t)); }'
case_ fail 'temp folder variable assigned a unique folder in a closed inner block, then assigned the temp folder again' '#[test]
fn a() { let g = tempfile::tempdir().unwrap(); let mut t = std::env::temp_dir(); { t = g.path().to_path_buf(); } t = std::env::temp_dir(); let d = t.join("sparkdown_probe"); let _ = d; }'

if [ "$fails" -ne 0 ]; then
    echo "$fails probe(s) failed"
    exit 1
fi
echo "ok: all $n probes behave as expected"
