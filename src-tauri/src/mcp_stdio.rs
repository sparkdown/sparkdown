//! Stdio MCP shim (`sparkdown --mcp-stdio`).
//!
//! Every agent CLI can start a *stdio* MCP server: it launches a command and
//! speaks JSON-RPC over that child's stdin/stdout. So instead of injecting a
//! URL into each agent's config, the user installs THIS binary in stdio mode
//! as an MCP server (once, per agent, via the agent's own `mcp add`). The
//! shim is a thin bridge:
//!
//!   - If `$SPARKDOWN_MCP` names a live SparkDown socket, forward every line
//!     both ways. The agent gets the real tools.
//!   - If it is unset or dead (the user is NOT in a SparkDown terminal), still
//!     answer `initialize` and `ping`, but advertise ZERO tools. The agent
//!     sees a valid server with nothing to offer and moves on — no error, no
//!     noise. This is the whole point of the env-var gate.
//!
//! Runs before Tauri: no window, no webview, just line I/O. Exits when the
//! agent closes stdin.
//!
//! Windows external-agent authentication: the discoverable pipe name is
//! random per launch and published — together with a per-launch secret —
//! in a user-only file ([`crate::mcp::discoverable_endpoint_path`]). The
//! shim verifies the pipe server's user SID
//! (`GetNamedPipeServerProcessId`) before writing anything, and the ack
//! must echo the same secret back (two-sided handshake).

use serde_json::{json, Value};

/// Entry point from main.rs when argv contains `--mcp-stdio`. Never returns a
/// value the caller uses; the process exits when stdin closes.
pub fn run() {
    exit_when_orphaned();
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();

    // Connected mode: a live socket named by the environment (a SparkDown
    // terminal), or — for an external agent — the app's discoverable one.
    // The hello tells the app which window this agent belongs to (#64).
    let terminal = std::env::var_os(crate::mcp::SOCKET_ENV).is_some();
    let (sock, expected_secret): (Option<_>, Option<String>) = if terminal {
        (connect_socket(), None)
    } else {
        match connect_external() {
            Some((s, secret)) => (Some(s), secret),
            None => (None, None),
        }
    };
    if let Some(mut sock) = sock {
        if say_hello(
            &mut sock,
            &hello(terminal, expected_secret.as_deref()),
            expected_secret.as_deref(),
        ) {
            bridge(sock);
            return;
        }
    }

    // Offline mode: valid server, no tools.
    let out = stdout.lock();
    crate::mcp::serve_lines(stdin.lock(), out, offline_reply);
}

/// How often the orphan check looks at the parent pid.
#[cfg(unix)]
const PARENT_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether the shim lost the agent that launched it: its parent pid changed
/// (the kernel re-parents an orphan to init or a subreaper). A shim started
/// already orphaned (`start <= 1`) has nothing to watch.
#[cfg(unix)]
fn is_orphaned(start: u32, now: u32) -> bool {
    start > 1 && now != start
}

/// Safety net (#31): normally the shim ends when the agent closes stdin
/// (EOF) or the app's socket hangs up. If the agent dies while something
/// else still holds our stdin pipe open (a grandchild, a shell wrapper), EOF
/// never comes; poll `getppid()` and exit once the parent is gone. Portable
/// across Linux and macOS (no `prctl(PR_SET_PDEATHSIG)`, which is Linux-only
/// and fires on the death of the parent *thread*, not process). Windows has
/// no re-parenting signal; there the stdin EOF and socket hang-up paths
/// apply.
#[cfg(unix)]
fn exit_when_orphaned() {
    let start = std::os::unix::process::parent_id();
    if start <= 1 {
        return;
    }
    std::thread::spawn(move || loop {
        std::thread::sleep(PARENT_POLL);
        if is_orphaned(start, std::os::unix::process::parent_id()) {
            std::process::exit(0);
        }
    });
}

#[cfg(not(unix))]
fn exit_when_orphaned() {}

/// What this shim tells the app about itself. On Windows external agents
/// also quote the per-launch handshake secret they read from the user-only
/// endpoint file (see module docs); terminal agents and non-Windows paths
/// pass `secret = None`.
fn hello(terminal: bool, secret: Option<&str>) -> serde_json::Value {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let args: Vec<String> = std::env::args().collect();
    let folder = args
        .iter()
        .position(|a| a == "--folder")
        .and_then(|i| args.get(i + 1).cloned())
        .or_else(|| env(crate::mcp::FOLDER_ENV));
    json!({ "sparkdown_hello": {
        "terminal": terminal,
        "token": if terminal { env(crate::mcp::TOKEN_ENV) } else { None },
        "cwd": std::env::current_dir().ok().map(|p| p.to_string_lossy().to_string()),
        "folder": folder,
        "secret": secret,
    }})
}

/// Send the hello and read the app's one-line answer. False (go offline)
/// when the app refuses this agent or does not answer. When
/// `expected_secret` is `Some`, also require the app's ack to echo that
/// secret back — the shim side of the two-sided external-agent handshake.
fn say_hello<S: std::io::Read + std::io::Write>(
    sock: &mut S,
    hello: &serde_json::Value,
    expected_secret: Option<&str>,
) -> bool {
    if writeln!(sock, "{hello}")
        .and_then(|_| sock.flush())
        .is_err()
    {
        return false;
    }
    // Byte at a time: nothing after the newline may be consumed here.
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    while line.len() < 4096 {
        match sock.read(&mut b) {
            Ok(1) if b[0] == b'\n' => break,
            Ok(1) => line.push(b[0]),
            _ => return false,
        }
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line) else {
        return false;
    };
    let ok = v
        .pointer("/sparkdown_ack/ok")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    if !ok {
        if let Some(e) = v
            .pointer("/sparkdown_ack/error")
            .and_then(serde_json::Value::as_str)
        {
            eprintln!("sparkdown: {e}");
        }
        return false;
    }
    if let Some(want) = expected_secret {
        let got = v
            .pointer("/sparkdown_ack/secret")
            .and_then(serde_json::Value::as_str);
        if !ack_secret_matches(got, want) {
            // WrongProcess (or a server that does not know about the
            // secret): refuse to bridge.
            eprintln!("sparkdown: external-agent handshake failed; refusing to bridge");
            return false;
        }
    }
    true
}

/// Constant-time comparison for the server's ack secret.
fn ack_secret_matches(got: Option<&str>, want: &str) -> bool {
    let Some(got) = got else { return false };
    if got.len() != want.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in got.as_bytes().iter().zip(want.as_bytes().iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// External agent (not in a SparkDown terminal): the app's discoverable
/// endpoint. Returns the open stream and the ack-side secret to require.
/// `None` means no secret applies (Unix: filesystem permissions gate it).
#[cfg(unix)]
fn connect_external() -> Option<(std::os::unix::net::UnixStream, Option<String>)> {
    let s = crate::mcp::mcp_socket_path()
        .and_then(|p| std::os::unix::net::UnixStream::connect(p).ok())?;
    Some((s, None))
}

/// Windows: read the per-launch pipe name + handshake secret from the
/// user-only endpoint file, connect, verify the server end belongs to the
/// current user before writing anything, then return the ack secret to
/// require. Any failure falls through to offline, zero-tools mode.
#[cfg(windows)]
fn connect_external() -> Option<(interprocess::local_socket::Stream, Option<String>)> {
    use interprocess::local_socket::{prelude::*, GenericFilePath, Stream};

    let raw = std::fs::read_to_string(crate::mcp::discoverable_endpoint_path()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let pipe = v.get("pipe").and_then(serde_json::Value::as_str)?;
    let secret = v
        .get("secret")
        .and_then(serde_json::Value::as_str)?
        .to_string();
    // Refuse anything that is not a Windows pipe path.
    if !pipe.starts_with(r"\\.\pipe\") {
        return None;
    }
    let path = std::path::PathBuf::from(pipe);
    let name = path.as_os_str().to_fs_name::<GenericFilePath>().ok()?;
    let sock = Stream::connect(name).ok()?;

    // Verify the pipe server's user SID matches ours before writing.
    if !pipe_server_is_current_user(&sock, "external-agent") {
        return None;
    }
    Some((sock, Some(secret)))
}

/// Return `true` when the connected named pipe's server end runs as the
/// current user, and `false` on any failure (logged on a mismatch), so callers can
/// fall through to offline mode. The `label` is used only in the refusal
/// message to distinguish the terminal and external-agent paths.
#[cfg(windows)]
fn pipe_server_is_current_user(sock: &interprocess::local_socket::Stream, label: &str) -> bool {
    use interprocess::local_socket::Stream;
    use std::os::windows::io::AsRawHandle;
    // `Stream` has a single variant on Windows.
    let Stream::NamedPipe(pipe) = sock;
    let handle = {
        use std::os::windows::io::AsHandle;
        pipe.as_handle().as_raw_handle()
    };
    let Some(server_pid) = server_pid_for(handle) else {
        return false;
    };
    let Ok(server_sid) = crate::mcp::process_user_sid(server_pid) else {
        return false;
    };
    let Ok(my_sid) = crate::mcp::current_user_sid() else {
        return false;
    };
    same_user_sid(&server_sid, &my_sid, label)
}

/// Comparison used by [`pipe_server_is_current_user`]: `true` when the
/// server end's SID equals ours. Kept apart so both outcomes can be tested
/// without a live pipe.
#[cfg(windows)]
fn same_user_sid(server_sid: &str, my_sid: &str, label: &str) -> bool {
    if server_sid != my_sid {
        eprintln!("sparkdown: {label} pipe not owned by current user; refusing");
        return false;
    }
    true
}

/// `GetNamedPipeServerProcessId` wrapper. `None` if the handle is not a
/// client end of a named pipe or the call fails.
#[cfg(windows)]
fn server_pid_for(handle: std::os::windows::io::RawHandle) -> Option<u32> {
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    let mut pid: u32 = 0;
    // SAFETY: borrowed HANDLE for the duration of the call; `pid` is a
    // valid out-pointer.
    let ok = unsafe { GetNamedPipeServerProcessId(handle as _, &mut pid) };
    if ok == 0 || pid == 0 {
        return None;
    }
    Some(pid)
}

/// Connect to `$SPARKDOWN_MCP` if it is a working SparkDown socket.
#[cfg(unix)]
fn connect_socket() -> Option<std::os::unix::net::UnixStream> {
    let path = std::env::var_os(crate::mcp::SOCKET_ENV)?;
    std::os::unix::net::UnixStream::connect(path).ok()
}

/// Windows: `$SPARKDOWN_MCP` names the per-user pipe (`\\.\pipe\…`).
/// The pipe server's user SID must match ours before the stream is used:
/// after SparkDown exits, the per-launch name is free and another local
/// account could create a pipe with it. Any failure falls through to the
/// offline, zero-tools mode, as for the external-agent path.
#[cfg(windows)]
fn connect_socket() -> Option<interprocess::local_socket::Stream> {
    use interprocess::local_socket::{prelude::*, GenericFilePath, Stream};
    let path = std::env::var_os(crate::mcp::SOCKET_ENV)?;
    let name = path.to_fs_name::<GenericFilePath>().ok()?;
    let sock = Stream::connect(name).ok()?;
    if !pipe_server_is_current_user(&sock, "terminal") {
        return None;
    }
    Some(sock)
}

#[cfg(unix)]
fn bridge(sock: std::os::unix::net::UnixStream) {
    let Ok(sock_read) = sock.try_clone() else {
        return;
    };
    let mut sock_write = sock;
    let half_close = {
        let Ok(s) = sock_write.try_clone() else {
            return;
        };
        move || {
            let _ = s.shutdown(std::net::Shutdown::Write);
        }
    };
    bridge_io(sock_read, &mut sock_write, half_close);
}

#[cfg(windows)]
fn bridge(sock: interprocess::local_socket::Stream) {
    use interprocess::local_socket::traits::Stream as _;
    let (read_half, mut write_half) = sock.split();
    // Named pipes have no half-close; the bounded drain in `bridge_io` covers
    // the replies still in flight when the agent closes stdin.
    bridge_io(read_half, &mut write_half, || {});
}

/// Pump agent stdin → server and server → agent stdout until either side
/// ends. Transport-agnostic: `half_close` signals EOF to the server (where
/// the transport can) so it answers what it has read and hangs up.
fn bridge_io<R, W, F>(mut sock_read: R, sock_write: &mut W, half_close: F)
where
    R: std::io::Read + Send + 'static,
    W: std::io::Write,
    F: FnOnce(),
{
    use std::sync::mpsc::channel;
    // Server → agent stdout, on its own thread.
    let (done_tx, done_rx) = channel::<()>();
    std::thread::spawn(move || {
        let mut out = std::io::stdout();
        let _ = std::io::copy(&mut sock_read, &mut out);
        let _ = done_tx.send(());
        // Server hung up (app quit): end the whole shim so the agent's client
        // sees its server exit, instead of blocking on stdin forever.
        std::process::exit(0);
    });
    // Agent stdin → server, on this thread.
    let mut input = std::io::stdin();
    let _ = std::io::copy(&mut input, sock_write);
    let _ = sock_write.flush();
    // Agent closed stdin (it is exiting). Let the server finish answering
    // what it has read; drain those replies, but never wait on a server that
    // does not hang up.
    half_close();
    let _ = done_rx.recv_timeout(std::time::Duration::from_secs(2));
    std::process::exit(0);
}

/// Offline responses: enough of MCP to be a well-behaved server with no tools.
fn offline_reply(msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned()?; // notifications: ignore
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "sparkdown", "version": env!("CARGO_PKG_VERSION") },
            "instructions":
                "SparkDown is not running, or this shell is not a SparkDown terminal. \
                 No editor tools are available right now."
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": [] }),
        "resources/list" => json!({ "resources": [] }),
        "prompts/list" => json!({ "prompts": [] }),
        _ => {
            return Some(json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": "Method not found" }
            }))
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn orphan_check_fires_only_when_the_parent_changes() {
        assert!(!is_orphaned(4242, 4242));
        assert!(is_orphaned(4242, 1)); // re-parented to init
        assert!(is_orphaned(4242, 777)); // or to a subreaper
        assert!(!is_orphaned(1, 1)); // started orphaned: nothing to watch
    }

    // The terminal path goes offline when the pipe's server runs as another
    // account, and bridges when it is this account.
    #[cfg(windows)]
    #[test]
    fn same_user_sid_accepts_only_this_account() {
        assert!(!same_user_sid(
            "S-1-5-21-111-111-111-1001",
            "S-1-5-21-111-111-111-1000",
            "terminal",
        ));
        assert!(same_user_sid(
            "S-1-5-21-111-111-111-1000",
            "S-1-5-21-111-111-111-1000",
            "terminal",
        ));
    }

    // A handle whose server process can't be named counts as not ours.
    #[cfg(windows)]
    #[test]
    fn server_pid_for_null_handle_is_none() {
        assert!(server_pid_for(std::ptr::null_mut()).is_none());
    }

    #[test]
    fn offline_initialize_and_empty_tools() {
        let init = offline_reply(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
            .expect("has reply");
        assert_eq!(init["result"]["serverInfo"]["name"], "sparkdown");
        let tools = offline_reply(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
            .expect("has reply");
        assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn offline_ignores_notifications() {
        assert!(
            offline_reply(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
                .is_none()
        );
    }
}
