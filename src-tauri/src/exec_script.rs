//! Test helper: write a script that something else starts.
//!
//! Shared by the unit tests (`mod exec_script` in main.rs, reached as
//! `crate::user_run::write_exec_script`) and by the integration tests under
//! `tests/`, which include this file with `#[path]` and supply a local
//! `crate::proc::command` because they cannot reach the app crate.

use std::path::Path;

/// Set in the environment of the one start [`write_exec_script`] makes to see
/// that the script can run; the line it adds to the script ends that start.
const SCRIPT_READY_VAR: &str = "SPARKDOWN_SCRIPT_READY_CHECK";

/// Write `body` (it starts with a `#!` line) to `path` as an executable
/// script, and return only once the script can be started.
///
/// A script that was just written can still be open for writing in a child
/// that another test thread is starting, until that child's exec, and an
/// exec of the script fails with "Text file busy" until then. A program the
/// test starts itself can use `spawn_retrying_busy`; git, tmux and a shell
/// start the script on their own and cannot. So the script is started once
/// here, with [`SCRIPT_READY_VAR`] set so that it ends before its own
/// commands, and once that start works nothing holds it open for writing.
#[allow(dead_code)] // each including crate uses it from its own tests
pub(crate) fn write_exec_script(path: &Path, body: &str) {
    let (shebang, rest) = body.split_once('\n').expect("a script body has lines");
    assert!(
        shebang.starts_with("#!"),
        "a script starts with #!: {body:?}"
    );
    std::fs::write(
        path,
        format!("{shebang}\n[ -z \"${{{SCRIPT_READY_VAR}}}\" ] || exit 0\n{rest}"),
    )
    .unwrap();
    #[cfg(unix)]
    start_once(path);
}

// Integration tests that #[path]-include this file provide a local
// `crate::proc::command` (they cannot reach the app crate's helper).
#[cfg(unix)]
fn start_once(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match crate::proc::command(path)
            .env(SCRIPT_READY_VAR, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                child.wait().unwrap();
                return;
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => panic!("cannot start {}: {e}", path.display()),
        }
    }
}
