//! In-app MCP server (agent context v2).
//!
//! Agents in the embedded terminal discover SparkDown through MCP instead of
//! a typed prompt: at startup an MCP client calls `tools/list` and receives
//! each tool's name, description and schema — the one channel every agent
//! CLI learns by itself. See docs/agent-context-design.md.
//!
//! Transport: newline-delimited JSON-RPC over a Unix domain socket at a
//! stable per-user path (`mcp_socket_path`, dir 0700). Agents never talk to
//! it directly: they run this same binary as a stdio MCP server
//! (`sparkdown --mcp-stdio`, see mcp_stdio.rs), which forwards to the socket
//! named by `$SPARKDOWN_MCP` — exported only in SparkDown's own terminals.
//! Outside SparkDown the variable is unset and the shim answers with zero
//! tools, so an installed config is silent there. No HTTP, no port, no token:
//! filesystem permissions are the access control. No new crates.
//!
//! State: the frontend owns tabs/editor and pushes a snapshot (`mcp_publish`)
//! whenever it changes; tools read that in-memory snapshot. Unsaved text
//! therefore never touches disk. The one write tool, `edit_buffer`, edits the
//! EDITOR BUFFER (unsaved) via a round trip to the frontend — the user
//! reviews and saves. SparkDown never runs the agent.

use crate::context::{truncate_at_char_boundary, MAX_BUFFER_BYTES};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufReader, Write};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

/// How long `edit_buffer` / `open_file` wait for the frontend to apply.
const ROUNDTRIP_TIMEOUT: Duration = Duration::from_secs(5);
/// MCP protocol revisions we speak; newest first.
const PROTOCOL_VERSIONS: [&str; 2] = ["2025-06-18", "2025-03-26"];

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TabInfo {
    pub path: Option<String>,
    pub title: String,
    pub dirty: bool,
    /// Live editor text (unsaved included). Absent when the frontend chose
    /// not to ship it (e.g. binary-ish or over the cap).
    #[serde(default)]
    pub content: Option<String>,
    /// Set by the backend (never trusted from the frontend) when `content` was
    /// cut down to `MAX_BUFFER_BYTES`: the copy we hold is incomplete, so
    /// `read_buffer` flags it and `edit_buffer` refuses (a whole-buffer replace
    /// would drop everything past the cut).
    #[serde(default, skip_deserializing)]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub workspace_root: Option<String>,
    pub active_path: Option<String>,
    pub active_title: Option<String>,
    pub cursor_line: Option<u32>,
    pub selection: Option<String>,
    pub tabs: Vec<TabInfo>,
    /// Whether the user allows context sharing (Settings → Agents). When
    /// false the tools answer with a clear refusal instead of stale data.
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub updated_at: Option<String>,
}

fn default_true() -> bool {
    true
}

impl Default for Snapshot {
    /// Before the frontend's first publish: sharing is allowed, nothing is
    /// open yet. (`derive(Default)` would make `enabled` false and the tools
    /// would wrongly report "switched off".)
    fn default() -> Self {
        Self {
            workspace_root: None,
            active_path: None,
            active_title: None,
            cursor_line: None,
            selection: None,
            tabs: vec![],
            enabled: true,
            updated_at: None,
        }
    }
}

/// Result of a frontend round trip (edit_buffer / open_file).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundtripReply {
    pub id: u64,
    pub ok: bool,
    #[serde(default)]
    pub message: String,
}

pub struct McpState {
    /// Each window's editor snapshot, keyed by window label (#61).
    snapshots: Mutex<HashMap<String, Snapshot>>,
    /// Round trips waiting for a window's `mcp_reply`: id → (window, reply).
    pending: Mutex<HashMap<u64, (String, Sender<RoundtripReply>)>>,
    next_id: Mutex<u64>,
}

impl McpState {
    pub fn new() -> Self {
        Self {
            snapshots: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            next_id: Mutex::new(1),
        }
    }

    /// Window `label`'s snapshot (the default before its first publish).
    pub fn snapshot_of(&self, label: &str) -> Snapshot {
        self.snapshots
            .lock()
            .ok()
            .and_then(|g| g.get(label).cloned())
            .unwrap_or_default()
    }

    /// Forget a closed window's snapshot.
    pub fn release_window(&self, label: &str) {
        if let Ok(mut g) = self.snapshots.lock() {
            g.remove(label);
        }
    }

    /// "Share editor context with agents" was switched off: drop every
    /// window's cached text and mark each snapshot off, so a window that
    /// does not publish again still answers with the refusal.
    pub fn disable_all(&self) {
        if let Ok(mut g) = self.snapshots.lock() {
            for snap in g.values_mut() {
                snap.enabled = false;
                snap.tabs.clear();
                snap.selection = None;
            }
        }
    }
}

impl Default for McpState {
    fn default() -> Self {
        Self::new()
    }
}

// --- Tauri commands (frontend side) ------------------------------------------

/// Frontend pushes the current editor state. Called on every debounced
/// change; cheap (in-memory clone).
#[tauri::command]
pub fn mcp_publish(
    webview_window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<McpState>>,
    store: tauri::State<'_, crate::session::ConfigStore>,
    mut snapshot: Snapshot,
) {
    // Override the renderer-supplied `enabled` with the authoritative value
    // from the shared store, so a window whose in-memory config is stale
    // (another window flipped Settings → Agents → Share editor context and
    // this one has not reloaded) cannot keep publishing `enabled: true`
    // and have snapshot_tool serve its buffer text. Default `true`
    // matches AppConfig::default() / Snapshot::default().
    snapshot.enabled = store.pref_bool("agent_context_enabled", true);
    publish_for(&state, webview_window.label(), snapshot);
}

fn publish_for(state: &McpState, label: &str, mut snapshot: Snapshot) {
    if let Ok(mut all) = state.snapshots.lock() {
        let g = all.entry(label.to_string()).or_default();
        // The frontend omits (sends `content: None`) a tab whose text is
        // unchanged since the last publish, so a cursor move doesn't re-ship
        // every open buffer. Carry the previous text forward, matched by path,
        // together with its `truncated` flag: already-cut text is under the
        // cap, so re-capping it would not set the flag again.
        // Untitled tabs (no path) can't be matched, so the frontend always
        // ships their content.
        for t in &mut snapshot.tabs {
            if t.content.is_none() {
                if let Some(path) = t.path.as_deref() {
                    if let Some(prev) = g.tabs.iter().find(|p| p.path.as_deref() == Some(path)) {
                        t.content = prev.content.clone();
                        t.truncated = prev.truncated;
                    }
                }
            }
        }
        cap_tab_buffers(&mut snapshot.tabs);
        *g = snapshot;
    }
}

/// Cap each tab's carried text at `MAX_BUFFER_BYTES`, flagging any tab we had
/// to cut so the read/edit tools can be honest about it. Idempotent: a later
/// publish with a smaller buffer clears the flag (it deserializes false).
pub(crate) fn cap_tab_buffers(tabs: &mut [TabInfo]) {
    for t in tabs {
        if let Some(c) = &t.content {
            if c.len() > MAX_BUFFER_BYTES {
                t.content = Some(truncate_at_char_boundary(c, MAX_BUFFER_BYTES).to_string());
                t.truncated = true;
            }
        }
    }
}

/// Frontend answers a pending `edit_buffer` / `open_file` round trip.
#[tauri::command]
pub fn mcp_reply(
    webview_window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<McpState>>,
    reply: RoundtripReply,
) {
    // Only the window that was asked may answer.
    let label = webview_window.label();
    let tx = state.pending.lock().ok().and_then(|mut p| {
        if p.get(&reply.id).is_some_and(|(asked, _)| asked == label) {
            p.remove(&reply.id).map(|(_, tx)| tx)
        } else {
            None
        }
    });
    if let Some(tx) = tx {
        let _ = tx.send(reply);
    }
}

/// How an agent should start the SparkDown MCP server: this binary in stdio
/// mode. Absent when the server is not running (bind or pipe setup failed).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShimCommand {
    pub program: String,
    pub args: Vec<String>,
    /// Local Windows only: a Claude Code `--mcp-config` FILE with the same
    /// server, so the PowerShell launch line passes a plain path instead of
    /// inline JSON (see [`write_claude_session_config`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_file: Option<String>,
}

/// Whether the in-app MCP server is serving (the status bar's "Agent tools"
/// item). False when the socket failed to bind or on unsupported platforms.
#[tauri::command]
pub fn mcp_server_running() -> bool {
    is_running()
}

#[tauri::command]
pub fn mcp_shim_command(webview_window: tauri::WebviewWindow) -> Option<ShimCommand> {
    let _scope = crate::windows::enter(webview_window.label());
    if !is_running() {
        return None;
    }
    // Remote workspace: the agent runs on the host, so it gets the shim script
    // SparkDown installed there, which bridges to the reverse-forwarded
    // socket. None while the forward is down (→ file-bridge fallback).
    if crate::remote::is_active() {
        crate::remote::remote_mcp_socket()?;
        let session = crate::remote::current_session()?;
        return Some(ShimCommand {
            program: crate::remote::remote_mcp_shim_path(&session),
            args: vec![],
            config_file: None,
        });
    }
    let program = shim_program()?.to_string_lossy().into_owned();
    let args = vec![SHIM_FLAG.to_string()];
    // Windows: Claude Code gets its session server from a file (a path has no
    // quoting hazard in PowerShell; inline JSON does). A failed write only
    // costs the injection: the frontend then uses the teaching prompt.
    let config_file = if cfg!(windows) {
        let path = claude_session_config_path();
        write_claude_session_config(&path, &program, &args)
            .ok()
            .map(|_| path.to_string_lossy().into_owned())
    } else {
        None
    };
    Some(ShimCommand {
        program,
        args,
        config_file,
    })
}

/// Per-process file for Claude Code's `--mcp-config` on Windows, inside a
/// per-process folder of the temp dir (`<temp>/sparkdown-<pid>-claude-mcp`)
/// that only the current user and SYSTEM can open, even when `%TMP%` is a
/// folder other accounts share (e.g. `TMP=C:\Temp`). The pid keeps two app
/// instances apart. It holds no secret (the socket travels in
/// `$SPARKDOWN_MCP`), only the shim command. Removed in [`shutdown`].
pub(crate) fn claude_session_config_path() -> PathBuf {
    claude_session_config_dir().join("claude-mcp.json")
}

/// Folder of [`claude_session_config_path`]. The name is fixed per process
/// so [`shutdown`] can remove it; access is limited by the ACL that
/// [`write_claude_session_config`] sets on Windows.
pub(crate) fn claude_session_config_dir() -> PathBuf {
    std::env::temp_dir().join(format!("sparkdown-{}-claude-mcp", std::process::id()))
}

/// The `--mcp-config` JSON for one stdio server named [`SERVER_NAME`].
/// serde_json escapes the Windows backslashes and any quote in the path.
pub(crate) fn claude_session_config_json(program: &str, args: &[String]) -> String {
    json!({ "mcpServers": { SERVER_NAME: { "command": program, "args": args } } }).to_string()
}

/// (Re)write the Claude Code session config at `path`. Rewritten on every
/// launch, so a moved app binary is picked up.
///
/// On Windows the folder is first made owner-only with
/// [`crate::context::ensure_owned_dir`] (ACL for the user and SYSTEM, owner
/// check, no junctions), then the file is written with
/// [`write_owner_only_file`].
pub(crate) fn write_claude_session_config(
    path: &std::path::Path,
    program: &str,
    args: &[String],
) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if let Some(parent) = path.parent() {
            crate::context::ensure_owned_dir(parent)?;
        }
    }
    write_owner_only_file(path, claude_session_config_json(program, args).as_bytes())
}

/// Write a file only the current user (and SYSTEM) can open. On Windows a
/// file or link already at `path` is removed (a link or junction is
/// refused), then a new file is created, given an owner-only ACL, and only
/// then written, so whoever made an earlier file of that name can't read
/// the new contents. Elsewhere a plain write.
pub(crate) fn write_owner_only_file(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::io::Write;
        // An existing link or junction is refused; `symlink_metadata` does
        // not follow it.
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if crate::context::windows_acl::is_reparse_point(&meta) {
                    return Err(std::io::Error::other(format!(
                        "{} is a reparse point (junction or link), not a plain file",
                        path.display()
                    )));
                }
                // A leftover file is removed so `create_new` makes a fresh
                // one, owned by this user with the ACL below.
                std::fs::remove_file(path)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        // Owner-only ACL before anything is written.
        crate::context::windows_acl::set_owner_only_dacl(path, false)?;
        file.write_all(data)?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::fs::write(path, data)
    }
}

/// The shim program an agent config should point at for the active target
/// (remote host or this machine), and whether that target is remote.
fn shim_for_target() -> Result<(String, bool), String> {
    if crate::remote::is_active() {
        let session = crate::remote::current_session().ok_or("no remote session")?;
        if crate::remote::remote_mcp_socket().is_none() {
            return Err("the remote MCP forward is not available on this host".into());
        }
        return Ok((crate::remote::remote_mcp_shim_path(&session), true));
    }
    Ok((
        shim_program()
            .ok_or("could not locate the SparkDown executable")?
            .to_string_lossy()
            .into_owned(),
        false,
    ))
}

/// Run an agent CLI command (argv) where the agent lives: on the remote
/// host for a remote workspace (see `remote::run_agent_cli`), else locally
/// (Unix: [`run_local_argv_unix`]; Windows: [`run_local_argv_windows`]).
/// Stopped after `timeout` (#49). Errors carry the CLI's own stderr and its
/// exit code. Blocking.
fn run_agent_cli(argv: &[String], remote: bool, timeout: Duration) -> Result<String, String> {
    let label = cli_label(argv);
    let outcome = if remote {
        let bin = argv.first().ok_or("empty agent command")?;
        crate::remote::run_agent_cli(&posix_command_line(argv), bin, timeout)?
    } else if cfg!(windows) {
        run_local_argv_windows(argv, timeout)?
    } else {
        run_local_argv_unix(argv, timeout)?
    };
    cli_result(&label, outcome, timeout)
}

/// A short name for the command in messages: the agent and its subcommand
/// (`claude mcp add`), not the full argv with paths.
fn cli_label(argv: &[String]) -> String {
    argv.iter()
        .take(3)
        .take_while(|w| !w.starts_with('-') && !w.contains('/') && !w.contains('\\'))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The CLI flag that switches this binary into stdio-MCP mode (main.rs).
pub const SHIM_FLAG: &str = "--mcp-stdio";
/// The name SparkDown registers itself under in each agent's MCP config.
pub const SERVER_NAME: &str = "sparkdown";

/// Single-quote a value for a POSIX shell (wrap, escape embedded quotes).
fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// One argv as a POSIX shell command line: words made only of safe
/// characters stay bare, every other word is single-quoted.
fn posix_command_line(argv: &[String]) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "-_./=:@,+%".contains(c);
    argv.iter()
        .map(|w| {
            if !w.is_empty() && w.chars().all(safe) {
                w.clone()
            } else {
                shq(w)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The commands (argv) to add / remove our stdio server in one agent's own
/// MCP config, keyed by the agent's `bin`. `None` for agents with no such
/// CLI (they keep the launch-time flag or the prompt fallback). `exe` is the
/// shim program. An argv, not a shell string, so each platform quotes it
/// for the way it runs it: a POSIX login shell, or the program itself on
/// Windows.
fn agent_mcp_commands(bin: &str, exe: &str) -> Option<(Vec<String>, Vec<String>)> {
    let n = SERVER_NAME;
    let v = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
    Some(match bin {
        // Claude Code: `mcp add <name> [--scope user] -- <cmd> <args>`.
        "claude" => (
            v(&[
                "claude", "mcp", "add", n, "--scope", "user", "--", exe, SHIM_FLAG,
            ]),
            v(&["claude", "mcp", "remove", n, "--scope", "user"]),
        ),
        // Codex: `mcp add <name> -- <cmd> <args>`.
        "codex" => (
            v(&["codex", "mcp", "add", n, "--", exe, SHIM_FLAG]),
            v(&["codex", "mcp", "remove", n]),
        ),
        // Grok: `mcp add [-s user] <name> <cmd> -- <args>` (args after --).
        "grok" => (
            v(&["grok", "mcp", "add", "-s", "user", n, exe, "--", SHIM_FLAG]),
            v(&["grok", "mcp", "remove", n]),
        ),
        // Kiro: flag-based; --force replaces an existing entry.
        "kiro-cli" => (
            v(&[
                "kiro-cli",
                "mcp",
                "add",
                "--name",
                n,
                "--command",
                exe,
                "--args",
                SHIM_FLAG,
                "--scope",
                "global",
                "--force",
            ]),
            v(&[
                "kiro-cli", "mcp", "remove", "--name", n, "--scope", "global",
            ]),
        ),
        // Gemini CLI: `mcp add <name> <cmd> <args>`.
        "gemini" => (
            v(&["gemini", "mcp", "add", n, exe, SHIM_FLAG]),
            v(&["gemini", "mcp", "remove", n]),
        ),
        // cursor-agent, agy: no add-server CLI; see `json_file_agent`.
        // opencode: per-session inline config at launch (terminal.ts), no install.
        _ => return None,
    })
}

/// Windows: the program and leading arguments that run a resolved agent
/// program. An `.exe` / `.com` runs directly; a `.cmd` / `.bat` (npm's
/// shims) too: Rust's std starts `cmd.exe` for it and escapes every
/// argument for cmd, or refuses one it cannot escape. A `.ps1` (a
/// script-only install) runs through Windows PowerShell `-File`.
pub(crate) fn windows_runner(program: &std::path::Path) -> Vec<std::ffi::OsString> {
    let ext = program
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "ps1" {
        let mut v: Vec<std::ffi::OsString> = [
            "powershell.exe",
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-File",
        ]
        .iter()
        .map(Into::into)
        .collect();
        v.push(program.as_os_str().to_owned());
        v
    } else {
        vec![program.as_os_str().to_owned()]
    }
}

/// Windows: run `argv` with no shell string at all. `argv[0]` is resolved on
/// PATH + PATHEXT (`claude` → `claude.exe` or npm's `claude.cmd`), so the
/// arguments (the shim path can hold spaces or an apostrophe) are never
/// parsed by PowerShell. Same timeout and error shape as the Unix
/// [`run_local_argv_unix`]. Blocking.
pub(crate) fn run_local_argv_windows(
    argv: &[String],
    timeout: Duration,
) -> Result<CliOutcome, String> {
    let (bin, rest) = argv.split_first().ok_or("empty agent command")?;
    let program =
        crate::context::find_on_path(bin).ok_or_else(|| format!("could not find {bin} on PATH"))?;
    run_program_windows(&program, rest, timeout)
}

/// Run a resolved agent `program` (see [`windows_runner`]) with `rest`.
pub(crate) fn run_program_windows(
    program: &std::path::Path,
    rest: &[String],
    timeout: Duration,
) -> Result<CliOutcome, String> {
    let mut full = windows_runner(program);
    let runner = full.remove(0);
    full.extend(rest.iter().map(std::ffi::OsString::from));
    let mut command = crate::proc::command(&runner);
    command.args(&full);
    // Private per-call cwd (dropped at the end of this call): agent CLIs
    // scan `cwd` for project config, so using the shared temp dir would
    // let another local account place config they would load.
    let _guard = private_cwd_or_temp().map_err(|e| format!("private cwd: {e}"))?;
    run_command_with_timeout(command, _guard.path(), timeout)
}

/// How an agent CLI run ended.
#[derive(Debug)]
pub(crate) enum CliOutcome {
    /// It exited: its code (None if killed by a signal), stdout, stderr.
    Exited {
        code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    /// It outlived the timeout and was killed (with its process group).
    TimedOut,
}

/// Lines a login shell prints about itself, not the CLI: an interactive
/// shell without a terminal (bash `-i` with no tty) reports job control.
fn is_shell_noise(line: &str) -> bool {
    let l = line.trim();
    l.ends_with("no job control in this shell")
        || l.contains("cannot set terminal process group")
        || l.contains("can't change option: monitor")
        || l.contains("can't set tty pgrp")
}

/// Combined output on success, else an error with the CLI's own message
/// (stderr, or stdout when stderr is empty) and its exit code (#49).
pub(crate) fn cli_result(
    label: &str,
    outcome: CliOutcome,
    timeout: Duration,
) -> Result<String, String> {
    match outcome {
        CliOutcome::TimedOut => Err(format!(
            "`{label}` did not finish within {} s and was stopped. Run it in a terminal to see what it is waiting for.",
            timeout.as_secs()
        )),
        CliOutcome::Exited {
            code: Some(0),
            stdout,
            stderr,
        } => Ok(format!("{stdout}{stderr}")),
        CliOutcome::Exited {
            code,
            stdout,
            stderr,
        } => {
            let clean = |t: &str| {
                t.lines()
                    .filter(|l| !is_shell_noise(l))
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .to_string()
            };
            let err = clean(&stderr);
            let msg = if err.is_empty() { clean(&stdout) } else { err };
            let status = match code {
                Some(c) => format!("exit code {c}"),
                None => "killed by a signal".to_string(),
            };
            Err(if msg.is_empty() {
                format!("`{label}` failed ({status}) with no output.")
            } else {
                format!("`{label}` failed ({status}):\n{msg}")
            })
        }
    }
}

/// Cursor CLI's bin. It has no `mcp add`, so SparkDown edits its user-scope
/// config itself, only with the user's consent: ONE `"sparkdown"` entry
/// under `mcpServers`, nothing else touched.
pub const CURSOR_BIN: &str = "cursor-agent";
/// Antigravity CLI's bin (Google's successor to Gemini CLI). Same deal as
/// Cursor: no `mcp add` CLI and no inline flag, so SparkDown writes one
/// entry in its config file, with consent.
pub const AGY_BIN: &str = "agy";

/// An agent whose MCP servers live in a JSON file under `mcpServers` (the
/// `command` / `args` / `env` shape) and that has no `mcp add` CLI, so
/// SparkDown edits that file itself: ONE `"sparkdown"` entry, nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct JsonFileAgent {
    /// The config file, relative to `$HOME`.
    pub rel: &'static str,
    /// `env` value that hands the agent's own `$SPARKDOWN_MCP` to the shim,
    /// in the agent's interpolation syntax. An agent may start servers with
    /// a reduced environment (Codex does), so the gate variable is named.
    pub env_value: &'static str,
}

/// The JSON-file agents, keyed by bin.
/// - Cursor: `${env:NAME}` interpolation in `mcp.json` `env` is documented
///   (cursor.com/docs/context/mcp).
/// - Antigravity: its docs (antigravity.google/docs/mcp) describe `env` but
///   say nothing about inheritance or expansion; `$SPARKDOWN_MCP` is the
///   form Gemini CLI (its predecessor, same `~/.gemini` tree) documents.
pub(crate) fn json_file_agent(bin: &str) -> Option<JsonFileAgent> {
    Some(match bin {
        CURSOR_BIN => JsonFileAgent {
            rel: ".cursor/mcp.json",
            env_value: "${env:SPARKDOWN_MCP}",
        },
        AGY_BIN => JsonFileAgent {
            rel: ".gemini/config/mcp_config.json",
            env_value: "$SPARKDOWN_MCP",
        },
        _ => return None,
    })
}

/// The `mcpServers.sparkdown` entry for a JSON-file agent.
pub(crate) fn json_server_entry(agent: JsonFileAgent, program: &str, args: &[String]) -> Value {
    json!({
        "command": program,
        "args": args,
        "env": { SOCKET_ENV: agent.env_value },
    })
}

/// Parse an agent's JSON config as an object (key order kept: serde_json's
/// `preserve_order`). A missing or blank file is an empty object. Anything
/// else that is not a JSON object is refused, never overwritten. `rel`
/// names the file in messages.
fn parse_json_config(
    existing: Option<&str>,
    rel: &str,
) -> Result<serde_json::Map<String, Value>, String> {
    let text = existing.unwrap_or("");
    if text.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(format!(
            "~/{rel} is not a JSON object, so SparkDown left it unchanged."
        )),
        Err(e) => Err(format!(
            "~/{rel} is not valid JSON ({e}), so SparkDown left it unchanged. \
             Fix the file, then try again."
        )),
    }
}

fn json_config_text(root: serde_json::Map<String, Value>) -> String {
    let mut text = serde_json::to_string_pretty(&Value::Object(root)).unwrap_or_default();
    text.push('\n');
    text
}

/// The config text with our server `entry` added (or replaced, in place).
/// Every other key and server is kept, in its order.
pub(crate) fn json_config_with_server(
    existing: Option<&str>,
    rel: &str,
    entry: Value,
) -> Result<String, String> {
    let mut root = parse_json_config(existing, rel)?;
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let Value::Object(servers) = servers else {
        return Err(format!(
            "\"mcpServers\" in ~/{rel} is not an object, so SparkDown left the file unchanged."
        ));
    };
    servers.insert(SERVER_NAME.to_string(), entry);
    Ok(json_config_text(root))
}

/// The config text with our server removed, or `None` when there is nothing
/// to remove (no file, or no entry of ours): the file is then not rewritten
/// at all.
pub(crate) fn json_config_without_server(
    existing: Option<&str>,
    rel: &str,
) -> Result<Option<String>, String> {
    if existing.is_none_or(|t| t.trim().is_empty()) {
        return Ok(None);
    }
    let mut root = parse_json_config(existing, rel)?;
    let Some(Value::Object(servers)) = root.get_mut("mcpServers") else {
        return Ok(None);
    };
    // shift_remove keeps the other servers' order (remove would swap).
    if servers.shift_remove(SERVER_NAME).is_none() {
        return Ok(None);
    }
    Ok(Some(json_config_text(root)))
}

/// Read a file for a read-modify-write: `Ok(None)` only when it does not
/// exist; any other read error is returned (never treated as empty).
fn read_for_edit(path: &std::path::Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read {}: {e}", path.display())),
    }
}

/// Add our entry to `<home>/<agent.rel>`. Missing dirs / file are created
/// owner-only (0700 / 0600); an existing file keeps its mode
/// (`write_atomic`). Home is injected so tests use a temp dir.
pub(crate) fn json_install_at(
    home: &std::path::Path,
    agent: JsonFileAgent,
    program: &str,
    args: &[String],
) -> Result<(), String> {
    let path = home.join(agent.rel);
    let existing = read_for_edit(&path)?;
    let text = json_config_with_server(
        existing.as_deref(),
        agent.rel,
        json_server_entry(agent, program, args),
    )?;
    let dir = path.parent().ok_or("config path has no parent")?;
    let io = |e: std::io::Error| format!("could not write {}: {e}", path.display());
    if !dir.exists() {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        b.create(dir).map_err(io)?;
    }
    if existing.is_none() {
        // Create it owner-only first; write_atomic then keeps that mode.
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        match o.open(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io(e)),
        }
    }
    crate::fsio::write_atomic(&path, text.as_bytes()).map_err(io)
}

/// Remove our entry from `<home>/<agent.rel>` (nothing else).
pub(crate) fn json_uninstall_at(
    home: &std::path::Path,
    agent: JsonFileAgent,
) -> Result<(), String> {
    let path = home.join(agent.rel);
    let existing = read_for_edit(&path)?;
    if let Some(text) = json_config_without_server(existing.as_deref(), agent.rel)? {
        crate::fsio::write_atomic(&path, text.as_bytes())
            .map_err(|e| format!("could not write {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Install into a JSON-file agent on the active target. Remote: read the
/// host's file over SSH, merge here, write it back (atomic, size-checked;
/// missing dirs / file created owner-only).
fn json_install(
    agent: JsonFileAgent,
    program: &str,
    args: &[String],
    remote: bool,
) -> Result<(), String> {
    if remote {
        let existing = crate::remote::read_home_file_for_edit(agent.rel)?;
        let text = json_config_with_server(
            existing.as_deref(),
            agent.rel,
            json_server_entry(agent, program, args),
        )?;
        return crate::remote::write_home_file(agent.rel, &text);
    }
    json_install_at(
        &home_dir().ok_or("could not find the home folder")?,
        agent,
        program,
        args,
    )
}

fn json_uninstall(agent: JsonFileAgent, remote: bool) -> Result<(), String> {
    if remote {
        let existing = crate::remote::read_home_file_for_edit(agent.rel)?;
        if let Some(text) = json_config_without_server(existing.as_deref(), agent.rel)? {
            crate::remote::write_home_file(agent.rel, &text)?;
        }
        return Ok(());
    }
    json_uninstall_at(&home_dir().ok_or("could not find the home folder")?, agent)
}

/// The local home folder: `$HOME`, or `%USERPROFILE%` on Windows.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// How long an agent CLI may take for `mcp add` / `mcp remove` before we
/// give up and kill it (some CLIs contact every configured server).
const CLI_TIMEOUT: Duration = Duration::from_secs(20);
/// The remove step that a Repair runs before `mcp add`: best effort.
const REPAIR_REMOVE_TIMEOUT: Duration = Duration::from_secs(10);

/// A fresh, per-call, owner-only (0700) working directory for a child
/// process we spawn. Dropped: the directory is removed. Agent CLIs scan
/// `cwd` for project config, so using `std::env::temp_dir()` on a
/// shared Linux box (world-writable `/tmp` when `TMPDIR` is unset) would
/// let another local account place `./.mcp.json`, `./.gemini/settings.json`,
/// `./.claude/settings.json` for the agent to load. The isolated dir
/// avoids that: it is created mode 0700, owned by us, with a name no
/// other process knows.
pub(crate) struct PrivateCwd {
    path: PathBuf,
}

impl PrivateCwd {
    /// A fresh directory under `<root>/sparkdown`.
    fn new_in(root: &std::path::Path) -> std::io::Result<Self> {
        let base = private_cwd_base_in(root)?;
        Ok(Self {
            path: private_cwd_fresh_in(&base)?,
        })
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for PrivateCwd {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Root under which the per-call working directories live: on Unix,
/// `$XDG_RUNTIME_DIR` (the same per-user root as the MCP socket) when it is
/// set to an absolute path, else the temp dir.
fn private_cwd_root() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(std::env::temp_dir)
}

/// `<root>/sparkdown`, created (or verified) as a real directory we own
/// with mode 0700. Shared across calls, so it may already exist.
fn private_cwd_base_in(root: &std::path::Path) -> std::io::Result<PathBuf> {
    let base = root.join("sparkdown");
    ensure_private_dir(&base)?;
    Ok(base)
}

/// Create a fresh, uniquely named 0700 directory under `base` and return
/// its path. The caller owns it (and removes it via [`PrivateCwd`]).
fn private_cwd_fresh_in(base: &std::path::Path) -> std::io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    // The pid + a monotonic counter + nanos keeps the name unique per
    // process and across threads; the parent dir is already 0700, so
    // no other account can see this name.
    for _ in 0..32 {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let path = base.join(format!("cli-{}-{}-{}", std::process::id(), n, nanos));
        match create_private_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other(
        "could not create a private working directory",
    ))
}

/// Create `dir` with mode 0700 (Unix) / default ACL (Windows). Fails if the
/// name already exists.
#[cfg(unix)]
fn create_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    // Windows: `GetTempPath()` can be a shared location (machine-wide
    // `TMP`/`TEMP`), so don't rely on the parent's inherited ACL. Create the
    // directory (fails if the name exists, like the Unix 0700 create) and
    // give it a DACL granting only the current user and SYSTEM.
    std::fs::create_dir(dir)?;
    crate::context::windows_acl::set_owner_only_dacl(dir, true)
}

/// Ensure the base dir exists, is a real directory (not a symlink) we own,
/// and has mode 0700 on Unix. Shared across calls, so it may already exist.
#[cfg(unix)]
fn ensure_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    // symlink_metadata: never follow a placed symlink.
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    // The current effective uid: `geteuid(2)` takes no arguments and cannot
    // fail (same pattern as context::current_euid).
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid() has no arguments, no error path, no side effects.
    let euid = unsafe { geteuid() };
    if meta.uid() != euid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is not owned by the current user", dir.display()),
        ));
    }
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    // Windows twin of `create_private_dir` above, but idempotent: an
    // existing directory is accepted once its owner is checked and its DACL
    // reapplied. See the Unix block for the behaviour this mirrors.
    crate::context::ensure_owned_dir(dir)
}

/// A private per-call working directory. Tries `<root>/sparkdown/…` first;
/// if that base cannot be used (read-only runtime dir, a name taken by another
/// account, exhausted inodes), falls back to a randomly named 0700 directory
/// directly under the temp dir. Never returns a shared directory: when both
/// fail the caller gets an error and must not spawn.
pub(crate) fn private_cwd_or_temp() -> std::io::Result<PrivateCwd> {
    private_cwd_in(&private_cwd_root(), &std::env::temp_dir())
}

/// [`private_cwd_or_temp`] with both locations passed in.
fn private_cwd_in(
    root: &std::path::Path,
    fallback_dir: &std::path::Path,
) -> std::io::Result<PrivateCwd> {
    PrivateCwd::new_in(root).or_else(|_| private_cwd_fallback_in(fallback_dir))
}

/// `<dir>/sparkdown-<128-bit random>`, created 0700 with create-new
/// semantics (an existing name is never reused) and checked to be ours.
fn private_cwd_fallback_in(dir: &std::path::Path) -> std::io::Result<PrivateCwd> {
    for _ in 0..10 {
        let path = dir.join(format!("sparkdown-{}", random_token()));
        match create_private_dir(&path) {
            Ok(()) => {
                let cwd = PrivateCwd { path };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let meta = std::fs::symlink_metadata(cwd.path())?;
                    if meta.uid() != crate::context::current_euid() {
                        // Dropping `cwd` removes the directory.
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "fallback private directory is not owned by the current user",
                        ));
                    }
                }
                return Ok(cwd);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other(
        "could not create a private working directory after 10 attempts",
    ))
}

/// Run `program args…` with a deadline: stdin closed, stdout/stderr drained
/// on helper threads (so a chatty child never blocks on a full pipe), and the
/// child killed if it outlives `timeout`. Returns (success, stdout, stderr).
pub(crate) fn run_with_timeout<P, A>(
    program: P,
    args: &[A],
    cwd: &std::path::Path,
    timeout: Duration,
) -> Result<(bool, String, String), String>
where
    P: AsRef<std::ffi::OsStr>,
    A: AsRef<std::ffi::OsStr>,
{
    let mut command = crate::proc::command(program);
    command.args(args);
    match run_command_with_timeout(command, cwd, timeout)? {
        CliOutcome::Exited {
            code,
            stdout,
            stderr,
        } => Ok((code == Some(0), stdout, stderr)),
        CliOutcome::TimedOut => Err(format!(
            "the agent CLI did not finish within {} s and was stopped",
            timeout.as_secs()
        )),
    }
}

/// [`run_with_timeout`] for a prepared `command` (program, args, env): stdin
/// closed, its own process group, output drained, killed with its group
/// after `timeout`.
pub(crate) fn run_command_with_timeout(
    command: std::process::Command,
    cwd: &std::path::Path,
    timeout: Duration,
) -> Result<CliOutcome, String> {
    Ok(
        match run_command_bytes_with_timeout(command, cwd, timeout, None)? {
            RawOutcome::Exited {
                code,
                stdout,
                stderr,
            } => CliOutcome::Exited {
                code,
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            },
            RawOutcome::TimedOut => CliOutcome::TimedOut,
        },
    )
}

/// How a [`run_command_bytes_with_timeout`] run ended, with the output as
/// the child wrote it (no UTF-8 decoding).
#[derive(Debug)]
pub(crate) enum RawOutcome {
    /// It exited: its code (None if killed by a signal), stdout, stderr.
    Exited {
        code: Option<i32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    /// It outlived the timeout and was killed (with its process group).
    TimedOut,
}

/// [`run_command_with_timeout`] with raw output, and with `input` written
/// to the child's stdin (closed after the write) when given, else stdin
/// closed. The write runs on a helper thread, so a child that exits
/// without reading it can neither block the caller nor escape the deadline.
pub(crate) fn run_command_bytes_with_timeout(
    mut command: std::process::Command,
    cwd: &std::path::Path,
    timeout: Duration,
    input: Option<Vec<u8>>,
) -> Result<RawOutcome, String> {
    use std::process::Stdio;
    command
        .current_dir(cwd)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Own process group, so a timeout can kill the shell AND anything it
    // spawned (the agent CLI, its MCP children). Killing only the shell would
    // leave grandchildren holding our pipes open.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    // Retry while the program is "Text file busy": a script that was just
    // written can still be open for writing in a child another thread is
    // starting (see `spawn_retrying_busy`).
    let mut child = crate::user_run::spawn_retrying_busy(&mut command)
        .map_err(|e| format!("could not run the agent CLI: {e}"))?;
    if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
        // Not joined: it ends when the write completes or the child's end
        // of the pipe closes (exit or the kill below).
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(&bytes);
        });
    }
    fn drain<R: std::io::Read + Send + 'static>(r: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        })
    }
    let out_t = drain(child.stdout.take());
    let err_t = drain(child.stderr.take());
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if std::time::Instant::now() >= deadline => {
                kill_tree(&mut child);
                let _ = child.wait();
                // Do NOT join the drain threads here: a grandchild that
                // survived may still hold the pipes; the threads end when it
                // exits, and we have nothing to read from a failed run.
                return Ok(RawOutcome::TimedOut);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("could not wait for the agent CLI: {e}")),
        }
    };
    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    Ok(RawOutcome::Exited {
        code: status.code(),
        stdout,
        stderr,
    })
}

/// Kill `child` and, on Unix, its whole process group (see `process_group(0)`
/// at spawn), so grandchildren go too.
fn kill_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // SAFETY: kill(2) with a negative pid signals a process group; the
        // pid is our own child's, obtained from the live handle.
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const SIGKILL: i32 = 9;
        unsafe {
            kill(-(child.id() as i32), SIGKILL);
        }
    }
    let _ = child.kill();
}

/// Unix: run the agent CLI `argv` directly (no shell string), not in an
/// interactive shell (#49): an interactive shell without a terminal prints
/// job-control noise, and its own job control puts the CLI in a process
/// group a timeout could not kill. `argv[0]` is resolved on the login
/// shell's PATH, then on the interactive shell's PATH (an rc file can add
/// to PATH, e.g. nvm), and the CLI runs with that PATH. Only a name that is
/// neither (an alias or shell function) still goes through `$SHELL -lic`,
/// with the noise lines dropped from its error. The working directory is a
/// per-user, app-private 0700 dir (see [`private_cwd_or_temp`]), NOT the shared temp
/// dir and NOT the app's (home or `/` for a Dock launch): agent CLIs scan
/// the cwd for project config, so using a shared `/tmp` would let
/// another local user place `.mcp.json` / `.claude/` / `.gemini/` /
/// `AGENTS.md` that the CLI loads while running as the target, and
/// using `$HOME` would make them scan Documents/Downloads/Desktop
/// which macOS attributes to SparkDown and prompts for. Blocking: call from
/// a worker thread, never the UI.
#[cfg_attr(windows, allow(dead_code))]
fn run_local_argv_unix(argv: &[String], timeout: Duration) -> Result<CliOutcome, String> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
    run_local_argv_unix_with(&shell, argv, timeout)
}

/// [`run_local_argv_unix`] with the login shell passed in (used for a name
/// that is not an executable on either PATH, e.g. an alias).
#[cfg_attr(windows, allow(dead_code))]
fn run_local_argv_unix_with(
    shell: &str,
    argv: &[String],
    timeout: Duration,
) -> Result<CliOutcome, String> {
    let (bin, rest) = argv.split_first().ok_or("empty agent command")?;
    let _guard = private_cwd_or_temp().map_err(|e| format!("private cwd: {e}"))?;
    let login = crate::context::login_shell_path();
    let found = crate::context::find_in_path(bin, &login, "", false)
        .map(|p| (p, login.clone()))
        .or_else(|| {
            let interactive = interactive_shell_path()?;
            crate::context::find_in_path(bin, &interactive, "", false).map(|p| (p, interactive))
        });
    match found {
        Some((program, path)) => {
            let mut command = crate::proc::command(&program);
            command.args(rest).env("PATH", path);
            run_command_with_timeout(command, _guard.path(), timeout)
        }
        None => {
            let mut command = crate::proc::command(shell);
            command.args(["-lic", &posix_command_line(argv)]);
            run_command_with_timeout(command, _guard.path(), timeout)
        }
    }
}

/// PATH as the user's interactive login shell sets it (rc files included),
/// cached. The probe's stderr (job-control noise) is discarded, and a
/// marker separates PATH from anything the rc prints. None when it fails.
#[cfg_attr(windows, allow(dead_code))]
fn interactive_shell_path() -> Option<String> {
    use std::sync::OnceLock;
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    PATH.get_or_init(|| {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        probe_interactive_path(&shell)
    })
    .clone()
}

/// One `shell -lic` run that prints PATH after a marker line, in a private
/// per-call working directory (see [`PrivateCwd`]). None when the directory
/// cannot be made or the shell fails.
#[cfg_attr(windows, allow(dead_code))]
fn probe_interactive_path(shell: &str) -> Option<String> {
    let cwd = private_cwd_or_temp().ok()?;
    let (ok, stdout, _noise) = run_with_timeout(
        shell,
        &["-lic", "printf '\\n__SD_PATH__%s\\n' \"$PATH\""],
        cwd.path(),
        Duration::from_secs(5),
    )
    .ok()?;
    if !ok {
        return None;
    }
    marked_path(&stdout)
}

/// The PATH after the last `__SD_PATH__` marker line of a probe's output.
pub(crate) fn marked_path(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("__SD_PATH__"))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
}

/// Register SparkDown as a stdio MCP server in `bin`'s own config, via that
/// agent's `mcp add`. The user runs this from Settings or accepts the launch
/// prompt. SparkDown writes no agent config itself, except for the agents
/// with no `mcp add` CLI (Cursor, Antigravity): one entry in their JSON
/// config file, see `json_file_agent` / `json_install_at`.
/// Errors carry the CLI's own message.
// Async: the CLI call runs on Tauri's worker pool so the window never freezes.
#[tauri::command]
pub async fn mcp_install_agent(
    webview_window: tauri::WebviewWindow,
    bin: String,
) -> Result<String, String> {
    install_agent_in(webview_window.label().to_string(), bin).await
}

/// [`mcp_install_agent`] for the window `label`. All of it, including the
/// choice between this machine and the remote host, runs inside that
/// window's scope: an async command body has no scope, so a remote folder
/// in any window but the first one was taken for a local one there. The
/// install then ran the agent's CLI on this machine, and the check before
/// the next launch (which reads the host's config) kept asking again.
pub(crate) async fn install_agent_in(label: String, bin: String) -> Result<String, String> {
    crate::windows::spawn_scoped(label, move || install_agent_blocking(&bin))
        .await
        .map_err(|e| format!("install task failed: {e}"))?
}

/// See [`mcp_install_agent`]. Blocking; call it in the window's scope.
fn install_agent_blocking(bin: &str) -> Result<String, String> {
    let (exe, remote) = shim_for_target()?;
    if !remote && !std::path::Path::new(&exe).is_file() {
        // The running binary was removed or replaced (#32): writing its old
        // path would install a broken entry.
        return Err(format!(
            "SparkDown's own program ({exe}) is gone, probably updated or moved. Restart SparkDown, then install again."
        ));
    }
    if let Some(agent) = json_file_agent(bin) {
        // Same program + args as the session ShimCommand: the remote shim
        // script takes none.
        let args = if remote {
            vec![]
        } else {
            vec![SHIM_FLAG.to_string()]
        };
        return json_install(agent, &exe, &args, remote)
            .map(|_| format!("Installed the SparkDown MCP server for {bin}."));
    }
    let (add, remove) = agent_mcp_commands(bin, &exe)
        .ok_or_else(|| format!("{bin} has no MCP install command SparkDown knows"))?;
    // Repair (#32): an existing entry (maybe pointing at a deleted
    // binary) is removed first, since most `mcp add` refuse to replace.
    // Each CLI call is stopped after CLI_TIMEOUT (#49); the best-effort
    // remove before a repair gets less, so a Repair ends within ~30 s.
    if agent_status_blocking(bin).installed {
        let _ = run_agent_cli(&remove, remote, REPAIR_REMOVE_TIMEOUT);
    }
    run_agent_cli(&add, remote, CLI_TIMEOUT)?;
    // On a host, the CLI exiting 0 is not the whole story: the launch check
    // reads the agent's config file there. When that file still does not
    // list SparkDown (the CLI wrote elsewhere, for example under its own
    // home variable), say so now instead of asking again at the next launch.
    if remote && !agent_status_blocking(bin).installed {
        return Err(not_listed_message(
            bin,
            agent_mcp_config(bin).map(|(rel, _)| rel),
            crate::remote::current_session().map(|s| s.host).as_deref(),
        ));
    }
    Ok(format!("Installed the SparkDown MCP server for {bin}."))
}

/// The install error when the agent CLI succeeded but its config file on
/// the host does not list SparkDown.
fn not_listed_message(bin: &str, rel: Option<&str>, host: Option<&str>) -> String {
    let file = rel.map_or_else(|| "its config file".to_string(), |r| format!("~/{r}"));
    let host = host.map_or_else(String::new, |h| format!(" on {h}"));
    format!(
        "{bin} reported success, but SparkDown is not listed in {file}{host}. Check that {bin} uses that file there, then install again."
    )
}

/// Remove SparkDown from `bin`'s MCP config.
#[tauri::command]
pub async fn mcp_uninstall_agent(
    webview_window: tauri::WebviewWindow,
    bin: String,
) -> Result<String, String> {
    // In the window's scope, like the install: it decides local or remote.
    crate::windows::spawn_scoped(webview_window.label().to_string(), move || {
        uninstall_agent_blocking(&bin)
    })
    .await
    .map_err(|e| format!("uninstall task failed: {e}"))?
}

/// See [`mcp_uninstall_agent`]. Blocking; call it in the window's scope.
fn uninstall_agent_blocking(bin: &str) -> Result<String, String> {
    // Removal needs no shim path; do not fail just because the forward is down.
    let remote = crate::remote::is_active();
    if let Some(agent) = json_file_agent(bin) {
        return json_uninstall(agent, remote)
            .map(|_| format!("Removed the SparkDown MCP server from {bin}."));
    }
    let (_add, remove) = agent_mcp_commands(bin, "")
        .ok_or_else(|| format!("{bin} has no MCP config SparkDown manages"))?;
    run_agent_cli(&remove, remote, CLI_TIMEOUT)
        .map(|_| format!("Removed the SparkDown MCP server from {bin}."))
}

/// Format of an agent's user-scope MCP config file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigFormat {
    /// JSON with a top-level `"mcpServers": { "<name>": … }` object.
    JsonMcpServers,
    /// TOML with `[mcp_servers.<name>]` tables.
    TomlMcpServers,
}

/// The user-scope MCP config file each agent's `mcp add` writes, relative to
/// `$HOME`. This is what the Installed/Not-installed status reads: a file
/// read is instant and touches no user folders, whereas the CLIs' `mcp list`
/// starts and health-checks every configured server (seconds) and scans the
/// cwd for project config (macOS folder-permission prompts).
pub fn agent_mcp_config(bin: &str) -> Option<(&'static str, ConfigFormat)> {
    Some(match bin {
        "claude" => (".claude.json", ConfigFormat::JsonMcpServers),
        "codex" => (".codex/config.toml", ConfigFormat::TomlMcpServers),
        "grok" => (".grok/config.toml", ConfigFormat::TomlMcpServers),
        "kiro-cli" => (".kiro/settings/mcp.json", ConfigFormat::JsonMcpServers),
        "gemini" => (".gemini/settings.json", ConfigFormat::JsonMcpServers),
        _ => (json_file_agent(bin)?.rel, ConfigFormat::JsonMcpServers),
    })
}

/// Whether `text` (an agent config in `fmt`) declares a server called `name`.
pub fn config_lists_server(text: &str, fmt: ConfigFormat, name: &str) -> bool {
    match fmt {
        ConfigFormat::JsonMcpServers => serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|v| v.get("mcpServers")?.get(name).map(|_| ()))
            .is_some(),
        ConfigFormat::TomlMcpServers => {
            let bare = format!("[mcp_servers.{name}");
            let quoted = format!("[mcp_servers.\"{name}\"");
            text.lines().map(str::trim).any(|l| {
                for prefix in [&bare, &quoted] {
                    if let Some(rest) = l.strip_prefix(prefix.as_str()) {
                        // Exactly this table (`]`) or one of its sub-tables (`.`).
                        if rest.starts_with(']') || rest.starts_with('.') || rest.starts_with("\"]")
                        {
                            return true;
                        }
                    }
                }
                false
            })
        }
    }
}

/// The `command` of server `name` in an agent config, when it has one.
/// JSON: `mcpServers.<name>.command`. TOML: `command = "…"` inside the
/// `[mcp_servers.<name>]` table (basic or literal string).
pub fn config_server_command(text: &str, fmt: ConfigFormat, name: &str) -> Option<String> {
    match fmt {
        ConfigFormat::JsonMcpServers => serde_json::from_str::<Value>(text)
            .ok()?
            .get("mcpServers")?
            .get(name)?
            .get("command")?
            .as_str()
            .map(str::to_string),
        ConfigFormat::TomlMcpServers => {
            let headers = [
                format!("[mcp_servers.{name}]"),
                format!("[mcp_servers.\"{name}\"]"),
            ];
            let mut inside = false;
            for line in text.lines().map(str::trim) {
                if line.starts_with('[') {
                    inside = headers.iter().any(|h| line.starts_with(h.as_str()));
                    continue;
                }
                if !inside {
                    continue;
                }
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                if key.trim() != "command" {
                    continue;
                }
                return toml_string(value.trim());
            }
            None
        }
    }
}

/// A TOML basic (`"…"`, JSON-compatible escapes) or literal (`'…'`) string
/// at the start of `v`; trailing comments are ignored.
fn toml_string(v: &str) -> Option<String> {
    if let Some(rest) = v.strip_prefix('\'') {
        return rest.split_once('\'').map(|(s, _)| s.to_string());
    }
    let rest = v.strip_prefix('"')?;
    let mut escaped = false;
    for (i, c) in rest.char_indices() {
        match c {
            '\\' if !escaped => escaped = true,
            '"' if !escaped => return serde_json::from_str(&v[..i + 2]).ok(),
            _ => escaped = false,
        }
    }
    None
}

/// Installed / not, and whether the entry points at a SparkDown that is
/// gone or is another copy (#32). Shown in Settings with a Repair action.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentMcpStatus {
    pub installed: bool,
    /// The configured program (local workspaces only).
    pub command: Option<String>,
    pub stale: Option<StaleCommand>,
}

fn agent_status_from(text: Option<&str>, fmt: ConfigFormat, local: bool) -> AgentMcpStatus {
    let Some(text) = text else {
        return AgentMcpStatus {
            installed: false,
            command: None,
            stale: None,
        };
    };
    let installed = config_lists_server(text, fmt, SERVER_NAME);
    let command = if installed && local {
        config_server_command(text, fmt, SERVER_NAME)
    } else {
        None
    };
    let stale = command
        .as_deref()
        .and_then(|c| stale_command(c, shim_program().as_deref()));
    AgentMcpStatus {
        installed,
        command,
        stale,
    }
}

/// Read `bin`'s config where the agent lives and judge our entry. Blocking.
fn agent_status_blocking(bin: &str) -> AgentMcpStatus {
    let none = AgentMcpStatus {
        installed: false,
        command: None,
        stale: None,
    };
    let Some((rel, fmt)) = agent_mcp_config(bin) else {
        return none;
    };
    if crate::remote::is_active() {
        // The remote shim path is SparkDown's own script there; only the
        // presence of the entry is checked.
        let text = crate::remote::read_home_file(rel);
        return agent_status_from(text.as_deref(), fmt, false);
    }
    let Some(home) = home_dir() else {
        return none;
    };
    let text = std::fs::read_to_string(home.join(rel)).ok();
    agent_status_from(text.as_deref(), fmt, true)
}

/// Settings status for one agent: installed, and stale (#32).
#[tauri::command]
pub async fn mcp_agent_status(webview_window: tauri::WebviewWindow, bin: String) -> AgentMcpStatus {
    crate::windows::spawn_scoped(webview_window.label().to_string(), move || {
        agent_status_blocking(&bin)
    })
    .await
    .unwrap_or(AgentMcpStatus {
        installed: false,
        command: None,
        stale: None,
    })
}

/// Whether `bin`'s user-scope MCP config already lists our server. Reads the
/// agent's config file directly (see `agent_mcp_config`); never runs the CLI.
/// For a remote workspace the file is read on the host (one SSH round trip
/// over the control (mux) connection), hence async.
/// An entry whose program no longer exists counts as NOT installed (#32):
/// the agent cannot start it, so the launch flow offers to (re)install.
#[tauri::command]
pub async fn mcp_agent_installed(webview_window: tauri::WebviewWindow, bin: String) -> bool {
    let st = mcp_agent_status(webview_window, bin).await;
    st.installed && st.stale != Some(StaleCommand::Missing)
}
/// Env var naming the socket; set in SparkDown terminals only.
pub const SOCKET_ENV: &str = "SPARKDOWN_MCP";
/// The routing token of a terminal's folder (#64, decision 3).
pub const TOKEN_ENV: &str = "SPARKDOWN_MCP_TOKEN";
/// Per-connection secret required by the per-window socket's sparkdown_hello.
/// Generated fresh when the socket is created, exported into SparkDown
/// terminals only, and read by the remote shim.
pub const WINDOW_TOKEN_ENV: &str = "SPARKDOWN_MCP_WINDOW_TOKEN";
/// The folder an external agent names (or `--folder <path>`).
pub const FOLDER_ENV: &str = "SPARKDOWN_FOLDER";

/// Path of the executable an agent config should point at. AppImage mounts
/// under a fresh path every run, so prefer the `$APPIMAGE` file it exports.
pub fn shim_program() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("APPIMAGE") {
        return Some(PathBuf::from(p));
    }
    std::env::current_exe().ok().map(strip_deleted_suffix)
}

/// Linux reports the executable of a process whose file was replaced or
/// removed as `<path> (deleted)` (/proc/self/exe). An agent config must hold
/// the plain path: after an in-place upgrade it is the new binary (#32).
pub(crate) fn strip_deleted_suffix(p: PathBuf) -> PathBuf {
    match p.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(plain) => PathBuf::from(plain),
        None => p,
    }
}

/// Why an installed entry's `command` is not this SparkDown (#32): the
/// program is gone (an old install that was removed), or it is a different
/// copy than the one running. None = fine, or not a path we can judge (a
/// bare name resolved on PATH).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StaleCommand {
    Missing,
    Other,
}

pub(crate) fn stale_command(
    command: &str,
    running: Option<&std::path::Path>,
) -> Option<StaleCommand> {
    let path = std::path::Path::new(command);
    if !path.is_absolute() {
        return None;
    }
    if !path.is_file() {
        return Some(StaleCommand::Missing);
    }
    let running = running?;
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let (a, b) = (canon(path), canon(running));
    let same = if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    };
    (!same).then_some(StaleCommand::Other)
}

/// Stable per-user socket path: `<runtime dir>/sparkdown/mcp.sock`. The
/// parent dir is created 0700 and verified owned by the current euid before
/// the socket is bound (see `start`). Stable (not per-pid) so tmux sessions
/// that outlive an app restart keep a working `$SPARKDOWN_MCP`.
///
/// Base selection must be strictly per-user, because `<base>/sparkdown` and
/// `mcp.sock` carry the only access control the MCP channel has. In order:
///   1. `$XDG_RUNTIME_DIR` when set to a non-empty value (Linux, per-user,
///      0700).
///   2. On macOS, `std::env::temp_dir()` — `$TMPDIR` resolves to the
///      per-user `/var/folders/<...>/T` dir (0700).
///   3. Otherwise an app-private dir under `$HOME` (`$HOME/.cache/sparkdown/mcp.sock`).
///
/// Returns `None` when no per-user base is available (both XDG_RUNTIME_DIR
/// and HOME are unset or empty on Linux).
#[cfg(unix)]
pub fn mcp_socket_path() -> Option<PathBuf> {
    runtime_base().map(|b| b.join("sparkdown").join("mcp.sock"))
}

/// Pick the per-user runtime base used by `mcp_socket_path`. See its doc
/// comment for the ordering. Empty env vars are rejected, matching
/// `context.rs::context_root`.
#[cfg(unix)]
fn runtime_base() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    #[cfg(target_os = "macos")]
    {
        // `$TMPDIR` on macOS is a per-user 0700 dir; keep the previous
        // behaviour there.
        Some(std::env::temp_dir())
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".cache"))
    }
}

/// Create the socket directory under the runtime base. The base itself
/// (XDG_RUNTIME_DIR or ~/.cache) is assumed to exist or be creatable;
/// we create and harden only the sparkdown subdirectory.
#[cfg(unix)]
pub(crate) fn ensure_socket_dir(dir: &Path) -> std::io::Result<()> {
    // Extract base and leaf. For ~/.cache/sparkdown/mcp.sock parent,
    // base is ~/.cache and leaf is sparkdown.
    let leaf = dir.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "socket dir has no name")
    })?;
    let base = dir.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "socket dir has no parent")
    })?;
    // Create base recursively if needed (e.g. ~/.cache on fresh machine).
    std::fs::create_dir_all(base)?;
    // Create and harden the leaf (sparkdown) with ownership check.
    let leaf_path = base.join(leaf);
    crate::context::ensure_owned_dir(&leaf_path)?;
    Ok(())
}

/// Check that a Unix socket path fits in the platform's sockaddr_un limit.
/// macOS allows 104 bytes, Linux 108.
#[cfg(unix)]
fn check_socket_path_length(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    const LIMIT: usize = 104;
    #[cfg(not(target_os = "macos"))]
    const LIMIT: usize = 108;
    let len = path.as_os_str().len();
    if len >= LIMIT {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("socket path too long ({len} bytes, limit {LIMIT})"),
        ));
    }
    Ok(())
}

/// Windows: a per-launch named pipe with an unguessable name. Pipes live in
/// one flat, machine-wide namespace with no per-user isolation, so a
/// predictable name (`sparkdown-<user>-mcp`) lets another local account
/// pre-create or squat the pipe and feed our agents forged tool results.
/// Three layers guard against that:
/// - the NAME is unguessable: a random per-launch suffix handed to agents
///   only through `$SPARKDOWN_MCP` (set solely in SparkDown's own
///   terminals);
/// - the first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`
///   (interprocess 2.4 sets it on the listener's first `CreateNamedPipeW`),
///   so if the name already exists, start fails instead of joining a pipe
///   someone else created;
/// - the pipe gets an explicit, protected DACL (`pipe_sddl`): full access
///   for the current user's SID and SYSTEM only. The default named-pipe
///   DACL gives Everyone read access, so any local account could connect.
///
/// Per-launch (not stable across restarts) is fine: a named pipe vanishes
/// with the app anyway, so nothing outlives a restart to reattach to. The
/// `\\.\pipe\` form is what both the server and the shim open
/// (`GenericFilePath`).
#[cfg(windows)]
pub fn mcp_socket_path() -> PathBuf {
    static PIPE: OnceLock<PathBuf> = OnceLock::new();
    PIPE.get_or_init(|| {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
        let safe: String = user
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '-' })
            .collect();
        PathBuf::from(format!(r"\\.\pipe\sparkdown-{safe}-{}-mcp", random_token()))
    })
    .clone()
}

/// Fill `buf` with bytes from the OS CSPRNG: `/dev/urandom` on Unix,
/// `BCryptGenRandom` on Windows. Panics (fails closed) when the OS RNG is
/// unavailable rather than falling back to any non-cryptographic source.
///
/// Not public: all capability-token generation goes through [`random_token`]
/// / [`crate::windows::random_hex`] / askpass helpers so the policy stays in
/// one place.
pub(crate) fn os_random_bytes(buf: &mut [u8]) {
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut f = std::fs::File::open("/dev/urandom")
            .expect("os CSPRNG unavailable: cannot open /dev/urandom");
        f.read_exact(buf)
            .expect("os CSPRNG unavailable: short read from /dev/urandom");
    }
    #[cfg(windows)]
    {
        // BCryptGenRandom with BCRYPT_USE_SYSTEM_PREFERRED_RNG uses the
        // system-wide CSPRNG and does not need a provider handle. NTSTATUS 0
        // is STATUS_SUCCESS; anything else is a fail-closed panic (as for
        // /dev/urandom on Unix).
        #[link(name = "bcrypt")]
        extern "system" {
            fn BCryptGenRandom(
                hAlgorithm: *mut core::ffi::c_void,
                pbBuffer: *mut u8,
                cbBuffer: u32,
                dwFlags: u32,
            ) -> i32;
        }
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
        // Invariants: valid mutable slice, length fits u32 for the sizes we
        // ever request (<= 64 bytes).
        let len = u32::try_from(buf.len()).expect("os CSPRNG request too large");
        let status = unsafe {
            BCryptGenRandom(
                core::ptr::null_mut(),
                buf.as_mut_ptr(),
                len,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            panic!("os CSPRNG unavailable: BCryptGenRandom returned {status:#x}");
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        compile_error!("os_random_bytes: no CSPRNG implementation for this target");
    }
}

/// 128 bits from the OS CSPRNG, as 32 lowercase hex chars. Each call is an
/// independent draw.
pub(crate) fn random_token() -> String {
    let mut buf = [0u8; 16];
    os_random_bytes(&mut buf);
    let mut token = String::with_capacity(32);
    for b in buf {
        use std::fmt::Write as _;
        let _ = write!(token, "{b:02x}");
    }
    token
}

/// Per-launch secret for the sparkdown_forward second-launch protocol.
///
/// The forward branch runs before the sparkdown_hello handshake and before
/// routing, so without this gate any client that can connect to the socket
/// could make the GUI open files and bind windows to folders. The nonce is
/// generated fresh at server start, stored next to the socket (so only
/// the owning user can read it), and the second-launch forwarder reads it
/// and attaches it to its message. A client that lacks file-system access
/// to the nonce file is refused.
#[cfg(unix)]
static FORWARD_NONCE: OnceLock<String> = OnceLock::new();

/// Path of the per-launch forward nonce file (next to the MCP socket on Unix).
#[cfg(unix)]
pub fn forward_nonce_path() -> PathBuf {
    mcp_socket_path()
        .unwrap_or_else(|| PathBuf::from("/tmp/sparkdown-mcp.nonce"))
        .with_file_name("mcp.nonce")
}

/// Create or refresh the per-launch forward nonce file. Called by start once
/// the socket directory exists. On failure the cached nonce is still set, so
/// the forward branch keeps rejecting any client that cannot read the file.
#[cfg(unix)]
fn init_forward_nonce() {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let nonce = FORWARD_NONCE.get_or_init(random_token).clone();
    let path = forward_nonce_path();
    // Replace in place so we never widen permissions on an existing file.
    let _ = std::fs::remove_file(&path);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
    {
        let _ = f.write_all(nonce.as_bytes());
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
}

/// Read the per-launch forward nonce for a second-launch client to attach
/// to its sparkdown_forward message. Returns None when the running instance
/// has not written one yet (socket not up).
#[cfg(unix)]
pub fn read_forward_nonce() -> Option<String> {
    let bytes = std::fs::read(forward_nonce_path()).ok()?;
    // Trim any whitespace.
    let s = String::from_utf8(bytes).ok()?.trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// The first line a second launch sends to the running instance.
#[cfg(unix)]
pub fn forward_message(argv: &[String], cwd: &str, nonce: &str) -> Value {
    json!({ "sparkdown_forward": { "argv": argv, "cwd": cwd, "nonce": nonce } })
}

/// Constant-time comparison of the client-supplied forward nonce against
/// the running instance's cached value.
#[cfg(unix)]
fn forward_nonce_matches(supplied: &str) -> bool {
    let Some(expected) = FORWARD_NONCE.get() else {
        return false;
    };
    constant_time_eq(expected.as_bytes(), supplied.as_bytes())
}

static SOCKET: OnceLock<PathBuf> = OnceLock::new();

fn is_running() -> bool {
    SOCKET.get().is_some()
}

/// The live socket path if the server bound successfully, for the terminal to
/// export as `$SPARKDOWN_MCP`. `None` when the server is not running.
pub fn running_socket_path() -> Option<std::ffi::OsString> {
    SOCKET.get().map(|p| p.clone().into_os_string())
}

/// Remove the socket file (called on quit). Best-effort. A Windows named
/// pipe disappears with its last handle, so there is nothing to remove.
pub fn shutdown() {
    #[cfg(unix)]
    if let Some(p) = SOCKET.get() {
        let _ = std::fs::remove_file(p);
        let _ = std::fs::remove_file(forward_nonce_path());
    }
    // Claude Code's Windows session config (never written elsewhere).
    if cfg!(windows) {
        let _ = std::fs::remove_file(claude_session_config_path());
        // And its per-process folder (best effort).
        let _ = std::fs::remove_dir(claude_session_config_dir());
        #[cfg(windows)]
        let _ = std::fs::remove_file(discoverable_endpoint_path());
    }
}

// --- Server ------------------------------------------------------------------

/// Bind the Unix socket and serve forever on a background thread. Returns the
/// socket path. Fails if another SparkDown instance already serves it.
#[cfg(unix)]
pub fn start(app: AppHandle, state: Arc<McpState>) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    let Some(path) = mcp_socket_path() else {
        eprintln!(
            "SparkDown MCP socket: no per-user base available (XDG_RUNTIME_DIR and HOME unset)"
        );
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no per-user base directory available",
        ));
    };
    check_socket_path_length(&path)?;
    let dir = path.parent().expect("socket path has a parent");
    // Create base recursively (e.g. ~/.cache) and harden only the leaf
    // (sparkdown) with ownership check, so root-owned /home is fine.
    ensure_socket_dir(dir)?;
    if path.exists() {
        // Live socket → another instance owns it. Dead file (crash) → reclaim.
        // Validate the folder before connecting, same as when binding.
        ensure_socket_dir(dir)?;
        if UnixStream::connect(&path).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                "another SparkDown instance is serving the MCP socket",
            ));
        }
        let _ = std::fs::remove_file(&path);
    }
    let listener = UnixListener::bind(&path)?;
    if std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).is_err() {
        let _ = std::fs::remove_file(&path);
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "failed to set socket permissions",
        ));
    }
    let _ = SOCKET.set(path.clone());
    // Per-launch nonce for the sparkdown_forward branch: a file next to the
    // socket that only the owning user can read, which the second-launch
    // sender attaches to its forward message.
    init_forward_nonce();
    eprintln!("SparkDown MCP socket: {}", path.display());
    std::thread::Builder::new()
        .name("sparkdown-mcp".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let app = app.clone();
                let state = state.clone();
                // One thread per client (one shim per agent process); a slow
                // round trip in one never blocks another.
                std::thread::spawn(move || serve_client(stream, &app, &state, true));
            }
        })?;
    Ok(path)
}

/// Per-window socket state: path + per-session random token the client must
/// present in sparkdown_hello before any dispatch. One entry per window
/// label; the token is exported into the window's SparkDown terminals only.
#[cfg(unix)]
#[derive(Clone)]
pub(crate) struct WindowSock {
    pub(crate) path: PathBuf,
    pub(crate) token: String,
}

#[cfg(unix)]
fn window_socks() -> &'static Mutex<HashMap<String, WindowSock>> {
    static SOCKS: OnceLock<Mutex<HashMap<String, WindowSock>>> = OnceLock::new();
    SOCKS.get_or_init(Default::default)
}

/// The per-connection secret agents in label's terminals must send in
/// sparkdown_hello.token to use the window's forwarded MCP socket, if one
/// has been created. Exposed so remote can plumb it into the terminal env.
#[cfg(unix)]
pub fn window_socket_token(label: &str) -> Option<String> {
    window_socks()
        .lock()
        .ok()?
        .get(label)
        .map(|w| w.token.clone())
}

/// Tests: set or clear the window token `window_socket_token` reports.
#[cfg(all(test, unix))]
pub(crate) fn set_window_token_for_test(label: &str, token: Option<&str>) {
    let mut socks = window_socks().lock().unwrap();
    match token {
        Some(t) => {
            socks.insert(
                label.to_string(),
                WindowSock {
                    path: PathBuf::from("/nonexistent"),
                    token: t.to_string(),
                },
            );
        }
        None => {
            socks.remove(label);
        }
    }
}

/// Non-Unix: there is no per-window socket, so there is no token.
#[cfg(not(unix))]
pub fn window_socket_token(_label: &str) -> Option<String> {
    None
}

/// The local end of one window's remote MCP forward (#64): a socket of its
/// own, so every connection on it belongs to that window. Unix only (remote
/// MCP rides the SSH mux, which Windows lacks).
#[cfg(unix)]
pub fn window_socket(app: &AppHandle, label: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    // Per-window registry of sockets this process bound. Only paths
    // recorded here are considered this process's own: never remove_file
    // a path that is not in the registry and is live, so a tag collision (or
    // a name conflict) cannot make us take another window's socket.
    let socks = window_socks();
    if let Some(w) = socks.lock().ok()?.get(label) {
        if w.path.exists() {
            return Some(w.path.clone());
        }
    }
    // 128-bit keyed label_tag makes an accidental collision between two
    // labels effectively impossible, but a stale socket from a previous
    // launch of *this* label can still be on disk. Attempt to connect: a
    // successful connect means some live process already owns the name, so
    // we refuse to clobber it; a connection-refused (or ENOENT) means the
    // file is dead and can be unlinked.
    let base_path =
        mcp_socket_path()?.with_file_name(format!("mcp-{}.sock", crate::windows::label_tag(label)));
    let mut path = base_path.clone();
    check_socket_path_length(&path).ok()?;
    if let Some(dir) = path.parent() {
        ensure_socket_dir(dir).ok()?;
    }
    let mut listener: Option<UnixListener> = None;
    for attempt in 0u32..8 {
        if path.exists() {
            // Live? Then this is not our socket to touch.
            match UnixStream::connect(&path) {
                Ok(_) => {
                    // Someone is listening. Try a fresh suffix so we never
                    // disturb a live socket, even in the (unreachable with
                    // a 128-bit keyed tag) event of a collision.
                    path = base_path.with_file_name(format!(
                        "mcp-{}-{}.sock",
                        crate::windows::label_tag(label),
                        attempt + 1
                    ));
                    if check_socket_path_length(&path).is_err() {
                        return None;
                    }
                    continue;
                }
                Err(_) => {
                    // ECONNREFUSED / ENOENT: the file is a stale socket;
                    // dropping it before bind is standard practice.
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        match UnixListener::bind(&path) {
            Ok(l) => {
                listener = Some(l);
                break;
            }
            Err(_) => {
                // Lost a race or the dir is unwritable: retry with a
                // different suffix.
                path = base_path.with_file_name(format!(
                    "mcp-{}-{}.sock",
                    crate::windows::label_tag(label),
                    attempt + 1
                ));
                if check_socket_path_length(&path).is_err() {
                    return None;
                }
                continue;
            }
        }
    }
    let listener = listener?;
    if std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).is_err() {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    // Fresh per-connect secret: a direct connection to the forwarded socket
    // that does not know this token can neither read/edit buffers nor send
    // sparkdown_forward.
    let token = crate::windows::random_hex();
    socks.lock().ok()?.insert(
        label.to_string(),
        WindowSock {
            path: path.clone(),
            token: token.clone(),
        },
    );
    let app = app.clone();
    let state = app.state::<Arc<McpState>>().inner().clone();
    let socks_ref = socks;
    let label = label.to_string();
    let bound_path = path.clone();
    let _ = std::thread::Builder::new()
        .name("sparkdown-mcp-window".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                // Verify the socket we are accepting on still belongs to
                // this window's label. If the registry no longer maps
                // label -> bound_path, this listener may not match the label
                // (e.g. the file was unlinked and the entry
                // overwritten); drop the connection instead of pinning
                // Conn::fixed to a label we can no longer vouch for.
                let owned = socks_ref
                    .lock()
                    .ok()
                    .is_some_and(|g| g.get(&label).is_some_and(|w| w.path == bound_path));
                if !owned {
                    continue;
                }
                let (app, state, label, token) =
                    (app.clone(), state.clone(), label.clone(), token.clone());
                std::thread::spawn(move || {
                    let Ok(read_half) = stream.try_clone() else {
                        return;
                    };
                    let mut conn = Conn::for_window(label, token);
                    serve_lines(read_half, stream, |msg| conn.handle(&app, &state, msg));
                });
            }
        });
    Some(path)
}

/// Windows: a per-launch named pipe with a random name for external agents,
/// created only when Settings → Agents → External agents is on. Same
/// three-layer checks as the primary pipe: random per-launch suffix,
/// `FILE_FLAG_FIRST_PIPE_INSTANCE`, and the user+SYSTEM DACL
/// (`pipe_sddl`). The random name is published in
/// [`discoverable_endpoint_path`] (a per-user file), so only the current
/// user can learn it; the USERNAME is kept as a human-readable prefix but
/// is never relied on alone.
#[cfg(windows)]
pub fn discoverable_pipe_path() -> PathBuf {
    static PIPE: OnceLock<PathBuf> = OnceLock::new();
    PIPE.get_or_init(|| {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
        let user_part: String = user
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '-' })
            .collect();
        PathBuf::from(format!(
            r"\\.\pipe\sparkdown-{user_part}-{}-mcp-external",
            random_token()
        ))
    })
    .clone()
}

/// Per-launch external-agent handshake secret (128 bits of OS randomness).
/// Published in the user-only endpoint file so a name conflict cannot create it.
#[cfg(windows)]
pub(crate) fn discoverable_endpoint_secret() -> &'static str {
    static SECRET: OnceLock<String> = OnceLock::new();
    SECRET.get_or_init(random_token).as_str()
}

/// Per-user file that publishes the external pipe name and handshake
/// secret, in the temp dir. Written with [`write_owner_only_file`], so only
/// this user can read it even when the temp dir is shared. Removed in
/// [`shutdown`].
#[cfg(windows)]
pub(crate) fn discoverable_endpoint_path() -> PathBuf {
    std::env::temp_dir().join("sparkdown-mcp-external.json")
}

/// Serialise the published external endpoint: the pipe path and secret.
#[cfg(windows)]
pub(crate) fn discoverable_endpoint_json(pipe: &std::path::Path, secret: &str) -> String {
    json!({ "pipe": pipe.to_string_lossy(), "secret": secret }).to_string()
}

/// Windows: serve on a per-user named pipe via `interprocess`. Same
/// line protocol; `serve_client` gets the pipe's two halves.
#[cfg(windows)]
pub fn start(app: AppHandle, state: Arc<McpState>) -> std::io::Result<PathBuf> {
    use interprocess::local_socket::traits::ListenerExt as _;
    let path = mcp_socket_path();
    let listener = create_pipe_listener(&path)?;
    let _ = SOCKET.set(path.clone());
    eprintln!("SparkDown MCP pipe: {}", path.display());
    if externals_allowed(&app) {
        let ext = discoverable_pipe_path();
        match create_pipe_listener(&ext) {
            Ok(l) => {
                // Publish the pipe name (with random suffix) and secret for the
                // shim, in a new file with an owner-only ACL: `%TMP%` can be
                // a folder other accounts share (e.g. `TMP=C:\Temp`).
                let endpoint = discoverable_endpoint_path();
                let secret = discoverable_endpoint_secret();
                if let Err(e) = write_owner_only_file(
                    &endpoint,
                    discoverable_endpoint_json(&ext, secret).as_bytes(),
                ) {
                    eprintln!("Warning: external-agent endpoint not published: {e}");
                }
                let (app, state) = (app.clone(), state.clone());
                std::thread::spawn(move || {
                    use interprocess::local_socket::traits::ListenerExt as _;
                    for stream in l.incoming() {
                        let Ok(stream) = stream else { continue };
                        let (app, state) = (app.clone(), state.clone());
                        // External agents: never permitted to drive the
                        // local-launch forward branch, and every
                        // `sparkdown_hello` must carry the per-launch
                        // secret from the user-only endpoint file. A
                        // failed handshake latches the connection shut
                        // and is answered through `dispatch_rejected`
                        // on every subsequent message.
                        std::thread::spawn(move || serve_client(stream, &app, &state, false, true));
                    }
                });
            }
            Err(e) => {
                // Another process already owns the pipe name.
                eprintln!("Warning: external-agent pipe unavailable: {e}");
                // Drop any stale endpoint file: it would point at a pipe
                // we do not own.
                let _ = std::fs::remove_file(discoverable_endpoint_path());
            }
        }
    }
    std::thread::Builder::new()
        .name("sparkdown-mcp".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let app = app.clone();
                let state = state.clone();
                std::thread::spawn(move || serve_client(stream, &app, &state, true, false));
            }
        })?;
    Ok(path)
}

/// SDDL for the MCP pipe: a protected DACL (`P`: no inherited ACEs) that
/// allows GENERIC_ALL to `user_sid` and to SYSTEM (`SY`), nothing to anyone
/// else.
#[cfg(any(windows, test))]
fn pipe_sddl(user_sid: &str) -> String {
    format!("D:P(A;;GA;;;{user_sid})(A;;GA;;;SY)")
}

/// Constant-time secret comparison for the external-agent handshake. An
/// absent or mismatching length is a mismatch; equal-length inputs are
/// compared with a bitwise accumulator so a mismatch does not short-circuit.
#[cfg(any(windows, test))]
pub(crate) fn secret_matches(got: Option<&str>, want: &str) -> bool {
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

/// SID string from the current process token for `class`. `extract` reads
/// the SID pointer from the `GetTokenInformation` buffer (`TOKEN_USER` or
/// `TOKEN_OWNER`).
#[cfg(windows)]
fn sid_string_from_current_token<T>(
    class: windows_sys::Win32::Security::TOKEN_INFORMATION_CLASS,
    extract: impl FnOnce(*const T) -> windows_sys::Win32::Security::PSID,
) -> std::io::Result<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            // SAFETY: the handle came from a successful OpenProcessToken and
            // is closed exactly once.
            unsafe { CloseHandle(self.0) };
        }
    }

    let mut raw: HANDLE = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle; `raw` is a valid
    // out-pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let token = Token(raw);

    // First call: size query (fails with ERROR_INSUFFICIENT_BUFFER).
    let mut len = 0u32;
    // SAFETY: a null buffer with length 0 is the documented size query.
    unsafe { GetTokenInformation(token.0, class, std::ptr::null_mut(), 0, &mut len) };
    if len == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // u64 storage keeps the buffer aligned for TOKEN_* (pointer-sized).
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` holds at least `len` writable bytes.
    let ok = unsafe { GetTokenInformation(token.0, class, buf.as_mut_ptr().cast(), len, &mut len) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: on success the buffer starts with `T`, and the SID pointer
    // `extract` returns points into the same buffer (alive until the end
    // of scope).
    let sid = extract(buf.as_ptr().cast::<T>());

    let mut wide: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` is a valid SID; `wide` is a valid out-pointer.
    if unsafe { ConvertSidToStringSidW(sid, &mut wide) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: on success `wide` is a NUL-terminated UTF-16 string that we
    // own and free with LocalFree.
    let s = unsafe {
        let n = (0..).take_while(|&i| *wide.add(i) != 0).count();
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(wide, n));
        LocalFree(wide.cast());
        s
    };
    Ok(s)
}

/// The current process user's SID as a string (`S-1-5-21-...`), read from
/// the process token (`TokenUser`), not from the environment. Visible to
/// the shim module as well so it can verify the external-agent pipe's
/// server end.
#[cfg(windows)]
pub(crate) fn current_user_sid() -> std::io::Result<String> {
    use windows_sys::Win32::Security::{TokenUser, TOKEN_USER};
    // SAFETY: on success the buffer is a TOKEN_USER; User.Sid points into it.
    sid_string_from_current_token::<TOKEN_USER>(TokenUser, |p| unsafe { (*p).User.Sid })
}

/// The token's default owner SID (`TokenOwner`): the SID Windows assigns
/// to objects this process creates. For an elevated Administrators member
/// this is the Administrators group (`S-1-5-32-544`), not the user SID.
#[cfg(windows)]
pub(crate) fn current_token_owner_sid() -> std::io::Result<String> {
    use windows_sys::Win32::Security::{TokenOwner, TOKEN_OWNER};
    // SAFETY: on success the buffer is a TOKEN_OWNER; Owner points into it.
    sid_string_from_current_token::<TOKEN_OWNER>(TokenOwner, |p| unsafe { (*p).Owner })
}

/// SID (as a string) of the user that owns the process with pid `pid`.
/// Used by the external-agent shim to verify the pipe server end.
#[cfg(windows)]
pub(crate) fn process_user_sid(pid: u32) -> std::io::Result<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    struct Owned(HANDLE);
    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: closed exactly once; handle from a checked Open*.
            unsafe { CloseHandle(self.0) };
        }
    }

    // SAFETY: args by value; NULL on failure.
    let proc_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if proc_handle.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let proc_h = Owned(proc_handle);
    let mut raw: HANDLE = std::ptr::null_mut();
    // SAFETY: valid process handle; valid out-pointer.
    if unsafe { OpenProcessToken(proc_h.0, TOKEN_QUERY, &mut raw) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let token = Owned(raw);

    let mut len = 0u32;
    // SAFETY: size query.
    unsafe { GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut len) };
    if len == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: buffer has `len` writable bytes.
    let ok =
        unsafe { GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: TOKEN_USER's SID pointer points inside the same buffer.
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut wide: *mut u16 = std::ptr::null_mut();
    // SAFETY: valid SID; valid out-pointer.
    if unsafe { ConvertSidToStringSidW(sid, &mut wide) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: on success `wide` is a NUL-terminated UTF-16 string we own.
    let s = unsafe {
        let n = (0..).take_while(|&i| *wide.add(i) != 0).count();
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(wide, n));
        LocalFree(wide.cast());
        s
    };
    Ok(s)
}

/// The MCP pipe's security descriptor: current user + SYSTEM only.
#[cfg(windows)]
fn pipe_security_descriptor(
) -> std::io::Result<interprocess::os::windows::security_descriptor::SecurityDescriptor> {
    use interprocess::os::windows::security_descriptor::SecurityDescriptor;
    let sddl = pipe_sddl(&current_user_sid()?);
    let wide = widestring::U16CString::from_str(&sddl)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    SecurityDescriptor::deserialize(&wide)
}

/// Create the pipe listener with the per-user DACL. Fails closed: if the
/// SID or the descriptor cannot be built, no pipe is made. A live pipe of
/// this name (another instance, or a squatter) makes the create fail
/// (first-instance flag); there is no stale file to reclaim.
#[cfg(windows)]
pub(crate) fn create_pipe_listener(
    path: &std::path::Path,
) -> std::io::Result<interprocess::local_socket::Listener> {
    use interprocess::local_socket::{prelude::*, GenericFilePath, ListenerOptions};
    use interprocess::os::windows::local_socket::ListenerOptionsExt;
    let name = path.as_os_str().to_fs_name::<GenericFilePath>()?;
    ListenerOptions::new()
        .name(name)
        .security_descriptor(pipe_security_descriptor()?)
        .create_sync()
}

#[cfg(windows)]
fn serve_client(
    stream: interprocess::local_socket::Stream,
    app: &AppHandle,
    state: &Arc<McpState>,
    allow_forward: bool,
    requires_external_secret: bool,
) {
    use interprocess::local_socket::traits::Stream as _;
    let (read_half, write_half) = stream.split();
    let mut conn = Conn {
        allow_forward,
        requires_external_secret,
        // Transports that require the external-agent secret start locked:
        // only a hello carrying the matching secret flips this to true.
        handshake_ok: !requires_external_secret,
        ..Default::default()
    };
    serve_lines(read_half, write_half, |msg| {
        let reply = conn.handle(app, state, msg);
        HandlerAction {
            reply,
            close: conn.close_after_reply,
        }
    });
}

/// One client: newline-delimited JSON-RPC in, one line per response out.
/// Notifications get no reply. Runs until the client hangs up. `allow_forward`
/// is true only for the process-wide core socket (the local second-launch
/// channel); every other transport (per-window remote forward, Windows
/// discoverable external pipe) must pass false.
#[cfg(unix)]
fn serve_client(
    stream: std::os::unix::net::UnixStream,
    app: &AppHandle,
    state: &Arc<McpState>,
    allow_forward: bool,
) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut conn = Conn {
        allow_forward,
        ..Default::default()
    };
    serve_lines(read_half, stream, |msg| {
        let reply = conn.handle(app, state, msg);
        HandlerAction {
            reply,
            close: conn.close_after_reply,
        }
    });
}

// --- Connection routing (#64) ----------------------------------------------------

/// What a shim says about itself before the first JSON-RPC message
/// (`{"sparkdown_hello": {...}}`). A client that sends none (an older shim,
/// a remote bridge) is routed as a terminal without a token.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct Hello {
    /// `$SPARKDOWN_MCP_TOKEN`: the routing token of the terminal's folder.
    #[serde(default)]
    pub token: Option<String>,
    /// The agent's working directory (the terminal's folder fallback).
    #[serde(default)]
    pub cwd: Option<String>,
    /// External agents: the folder they name (`--folder` / `$SPARKDOWN_FOLDER`).
    #[serde(default)]
    pub folder: Option<String>,
    /// Launched from a SparkDown terminal (`$SPARKDOWN_MCP` was set).
    #[serde(default)]
    pub terminal: bool,
    /// Windows external-agent handshake: the per-launch secret the shim
    /// read from the user-only endpoint file. The server refuses an
    /// external connection without a matching secret, and the shim refuses
    /// to bridge unless the server echoes the same value in its ack —
    /// two-sided authentication over a pipe with a random name.
    #[serde(default)]
    pub secret: Option<String>,
}

/// One client connection's routing.
pub(crate) struct Conn {
    hello: Option<Hello>,
    /// A per-window socket (remote forward): always this window.
    pub(crate) fixed: Option<String>,
    /// Per-connection secret the client must present in sparkdown_hello
    /// before anything on this socket dispatches. Set when the socket is
    /// reachable from a channel where filesystem permissions are insufficient
    /// (the per-window remote-forwarded one).
    pub(crate) required_token: Option<String>,
    /// True once a hello carried the matching required_token.
    pub(crate) token_ok: bool,
    started: bool,
    /// Honour `sparkdown_forward` on this connection. True only for the
    /// process-wide core socket/pipe created by `mcp::start` (the local
    /// second-launch channel). False on the per-window remote-forward
    /// socket (reverse-forwarded to the SSH remote host) and on the
    /// Windows discoverable external-agent pipe: either of those would
    /// otherwise let a remote or external peer drive the local UI into
    /// opening arbitrary paths.
    pub(crate) allow_forward: bool,
    /// Windows discoverable external-agent pipe: every `sparkdown_hello`
    /// on this transport must carry the per-launch secret from
    /// [`discoverable_endpoint_path`], regardless of `hello.terminal`.
    /// The connection stays locked until the hello is accepted, and a
    /// failed handshake is latched: every later message is answered with
    /// [`dispatch_rejected`] and the connection is closed. False on every
    /// other transport.
    pub(crate) requires_external_secret: bool,
    /// Latched outcome of the external-agent handshake. True by default
    /// (transports that do not require it stay unlocked); initialised to
    /// false when `requires_external_secret` is true, and flipped to true
    /// only by a `sparkdown_hello` that quotes the matching secret.
    pub(crate) handshake_ok: bool,
    /// Set by [`Conn::handle`] after a failed external-agent handshake so
    /// the transport loop can drop the connection once the refusal ack
    /// has been written. Do not route anything on a connection whose
    /// `close_after_reply` is true.
    pub(crate) close_after_reply: bool,
}

impl Default for Conn {
    fn default() -> Self {
        Self {
            hello: None,
            fixed: None,
            required_token: None,
            token_ok: false,
            started: false,
            allow_forward: false,
            requires_external_secret: false,
            handshake_ok: true,
            close_after_reply: false,
        }
    }
}

impl Conn {
    /// True while this connection still owes a valid external-agent
    /// handshake (the discoverable Windows pipe's per-launch secret).
    fn needs_external_handshake(&self) -> bool {
        self.requires_external_secret && !self.handshake_ok
    }
}

/// Where a connection's tool calls go, given the open windows.
pub fn resolve_route(
    reg: &crate::windows::Registry,
    hello: Option<&Hello>,
    externals_allowed: bool,
) -> Result<String, String> {
    let list = || {
        let rows: Vec<String> = reg
            .summaries()
            .into_iter()
            .map(|w| {
                let shown = w.display.clone().unwrap_or_else(|| "no folder".into());
                format!("{shown} [{}]", w.label)
            })
            .collect();
        if rows.is_empty() {
            "No SparkDown window is open.".to_string()
        } else {
            format!("Open windows: {}.", rows.join("; "))
        }
    };
    let single = || {
        let labels = reg.labels();
        (labels.len() == 1).then(|| labels[0].clone())
    };
    let default = Hello {
        terminal: true,
        ..Default::default()
    };
    let h = hello.unwrap_or(&default);
    if h.terminal {
        if let Some(t) = h.token.as_deref().filter(|t| !t.is_empty()) {
            if let Some(l) = reg.window_for_token(t) {
                return Ok(l);
            }
        }
        // Fall back to the terminal's folder (decision 3).
        if let Some(l) = h.cwd.as_deref().and_then(|c| reg.window_for_local_path(c)) {
            return Ok(l);
        }
        return single().ok_or_else(|| {
            format!(
                "This terminal's folder is not open in SparkDown. {}",
                list()
            )
        });
    }
    if !externals_allowed {
        return Err("SparkDown does not serve agents outside its terminals. Turn on \"External agents\" in Settings → Agents to allow it.".into());
    }
    if let Some(f) = h.folder.as_deref().filter(|f| !f.is_empty()) {
        let canon = crate::windows::local_folder_id(f)
            .ok()
            .and_then(|id| match id {
                crate::windows::FolderId::Local { path } => Some(path),
                _ => None,
            })
            .unwrap_or_else(|| f.to_string());
        return reg
            .window_for_local_path(&canon)
            .ok_or_else(|| format!("{f} is not open in SparkDown. {}", list()));
    }
    single().ok_or_else(|| {
        format!(
            "Several SparkDown windows are open; name one with --folder <path> (or $SPARKDOWN_FOLDER). {}",
            list()
        )
    })
}

/// Settings → Agents → External agents (off by default, decision 2).
fn externals_allowed(app: &AppHandle) -> bool {
    app.try_state::<crate::session::ConfigStore>()
        .and_then(|s| {
            s.stored()
                .prefs
                .get("mcp_external_agents")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false)
}

/// A second GUI launch forwarded over the socket (the fallback lock when
/// the single-instance plugin is not in use, decision 1).
type ForwardFn = dyn Fn(&AppHandle, Vec<String>, String) + Send + Sync;
static ON_FORWARD: OnceLock<Box<ForwardFn>> = OnceLock::new();

pub fn set_forward_handler(f: Box<ForwardFn>) {
    let _ = ON_FORWARD.set(f);
}

/// Windows external-agent gate: on transports that require the per-launch
/// secret (the discoverable pipe), every hello must quote it regardless of
/// `hello.terminal`. Nothing to refuse on non-Windows targets.
#[cfg(windows)]
fn external_hello_bad_secret(requires_external_secret: bool, hello: &Hello) -> bool {
    requires_external_secret
        && !secret_matches(hello.secret.as_deref(), discoverable_endpoint_secret())
}
#[cfg(not(windows))]
fn external_hello_bad_secret(_requires_external_secret: bool, _hello: &Hello) -> bool {
    false
}

/// Ack after a successful hello. Windows external agents receive the
/// per-launch secret so the shim can verify the server (two-sided).
#[cfg(windows)]
fn external_ack_ok(is_external: bool) -> Value {
    if is_external {
        json!({ "sparkdown_ack": {
            "ok": true,
            "secret": discoverable_endpoint_secret(),
        } })
    } else {
        json!({ "sparkdown_ack": { "ok": true } })
    }
}
#[cfg(not(windows))]
fn external_ack_ok(_is_external: bool) -> Value {
    json!({ "sparkdown_ack": { "ok": true } })
}

/// Constant-time byte compare (short-circuit only on length). Used so a
/// peer cannot time-oracle the per-window token.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d: u8 = 0;
    for i in 0..a.len() {
        d |= a[i] ^ b[i];
    }
    d == 0
}

/// Check if a window token matches the required token.
fn window_token_valid(presented: &str, required: &str) -> bool {
    constant_time_eq(presented.as_bytes(), required.as_bytes())
}

/// True while this connection still owes the window token.
fn needs_window_token(required_token: Option<&str>, token_ok: bool) -> bool {
    required_token.is_some() && !token_ok
}

/// Check if forward requests are allowed on this transport.
fn forward_allowed(allow_forward: bool, fixed: Option<&str>, required_token: Option<&str>) -> bool {
    allow_forward && fixed.is_none() && required_token.is_none()
}

/// A connection without a valid token: initialize, ping,
/// and notifications still answer so the stdio shim doesn't look hung, but
/// any real work is a hard error.
fn dispatch_rejected(msg: &Value, err: &str) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let id = msg.get("id").cloned();
    // Notifications never get a reply.
    let id = id?;
    match method {
        "initialize" => Some(rpc_result(
            id,
            initialize_result(msg.get("params").unwrap_or(&Value::Null)),
        )),
        "ping" => Some(rpc_result(id, json!({}))),
        "tools/list" => Some(rpc_result(id, json!({ "tools": [] }))),
        "resources/list" => Some(rpc_result(id, json!({ "resources": [] }))),
        "prompts/list" => Some(rpc_result(id, json!({ "prompts": [] }))),
        _ => Some(rpc_result(
            id,
            json!({ "content": [{ "type": "text", "text": err }], "isError": true }),
        )),
    }
}

/// What `Conn::handle` does with a message before it routes it. Decided
/// without an `AppHandle` so tests can drive it directly.
#[derive(Debug, PartialEq)]
enum Early {
    /// Answer now (`None`: a notification, no reply).
    Reply(Option<Value>),
    /// Hand argv/cwd to the second-launch handler, then acknowledge.
    #[cfg_attr(not(unix), allow(dead_code))]
    Forward { argv: Vec<String>, cwd: String },
    /// Nothing to decide here: route the message as usual.
    Continue,
}

impl Conn {
    /// A connection on one window's forwarded socket: always that window, and
    /// nothing dispatches until a `sparkdown_hello` carries `token`.
    #[cfg_attr(not(unix), allow(dead_code))]
    fn for_window(label: String, token: String) -> Conn {
        Conn {
            fixed: Some(label),
            required_token: Some(token),
            ..Default::default()
        }
    }

    /// Window-token hello, `sparkdown_forward` gates and the token gate.
    fn early(&mut self, msg: &Value, first: bool) -> Early {
        if first {
            if let Some(h) = msg.get("sparkdown_hello") {
                let Some(required) = self.required_token.as_deref() else {
                    return Early::Continue;
                };
                let hello: Hello = serde_json::from_value(h.clone()).unwrap_or_default();
                let presented = hello.token.as_deref().unwrap_or("");
                let ok = window_token_valid(presented, required);
                self.token_ok = ok;
                self.hello = Some(hello);
                return Early::Reply(Some(if ok {
                    json!({ "sparkdown_ack": { "ok": true } })
                } else {
                    json!({
                        "sparkdown_ack": { "ok": false, "error": "missing or wrong SparkDown MCP window token" }
                    })
                }));
            }
            if let Some(f) = msg.get("sparkdown_forward") {
                if !forward_allowed(
                    self.allow_forward,
                    self.fixed.as_deref(),
                    self.required_token.as_deref(),
                ) {
                    return Early::Reply(Some(json!({ "sparkdown_ack": {
                        "ok": false,
                        "error": "sparkdown_forward is not allowed on this transport"
                    } })));
                }
                #[cfg(unix)]
                {
                    let nonce = f.get("nonce").and_then(Value::as_str).unwrap_or("");
                    if !forward_nonce_matches(nonce) {
                        return Early::Reply(Some(json!({
                            "sparkdown_ack": {
                                "ok": false,
                                "error": "sparkdown_forward: missing or invalid nonce"
                            }
                        })));
                    }
                    let argv: Vec<String> = f
                        .get("argv")
                        .and_then(|a| serde_json::from_value(a.clone()).ok())
                        .unwrap_or_default();
                    let cwd = f
                        .get("cwd")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    return Early::Forward { argv, cwd };
                }
                #[cfg(not(unix))]
                {
                    let _ = f;
                    return Early::Reply(Some(json!({
                        "sparkdown_ack": {
                            "ok": false,
                            "error": "sparkdown_forward is not supported on this platform"
                        }
                    })));
                }
            }
        }
        // A per-window connection that never produced a valid hello gets an
        // error for everything except the protocol basics.
        // A transport that requires the per-launch external-agent secret
        // (the Windows discoverable pipe) stays locked until a hello
        // quotes it. The check sits beside `needs_window_token` on
        // purpose: both are latched handshake outcomes re-tested on
        // every message so that a peer which ignores the `{"ok":false}`
        // ack still gets `dispatch_rejected` (empty tool list, hard
        // error for real work) on every subsequent line.
        if self.needs_external_handshake() {
            return Early::Reply(dispatch_rejected(
                msg,
                "SparkDown MCP: external-agent handshake failed; SparkDown refuses this connection.",
            ));
        }
        if needs_window_token(self.required_token.as_deref(), self.token_ok) {
            return Early::Reply(dispatch_rejected(
                msg,
                "SparkDown MCP: missing or wrong window token in sparkdown_hello",
            ));
        }
        Early::Continue
    }
}

impl Conn {
    pub(crate) fn handle(
        &mut self,
        app: &AppHandle,
        state: &Arc<McpState>,
        msg: &Value,
    ) -> Option<Value> {
        let first = !self.started;
        self.started = true;
        match self.early(msg, first) {
            Early::Reply(r) => return r,
            Early::Forward { argv, cwd } => {
                if let Some(h) = ON_FORWARD.get() {
                    h(app, argv, cwd);
                }
                return Some(json!({ "sparkdown_ack": { "ok": true } }));
            }
            Early::Continue => {}
        }
        if first {
            if let Some(h) = msg.get("sparkdown_hello") {
                let hello: Hello = serde_json::from_value(h.clone()).unwrap_or_default();
                let r = {
                    let reg = crate::windows::registry();
                    resolve_route(&reg, Some(&hello), externals_allowed(app))
                };
                let refused = !hello.terminal && !externals_allowed(app);
                let is_external = !hello.terminal;
                // Windows external agents must quote the per-launch secret
                // from the user-only endpoint file (a name conflict cannot read
                // it). Terminal agents reach the primary pipe (with random suffix)
                // via `$SPARKDOWN_MCP`, so no secret is required there.
                let bad_secret = external_hello_bad_secret(self.requires_external_secret, &hello);
                // Latch the handshake outcome on connections that require it.
                // `handshake_ok` was initialised to false for those transports,
                // so a missing or wrong secret stays latched false and every
                // later message is answered through `dispatch_rejected`
                // (the same pattern `needs_window_token` uses, src-tauri/src/
                // mcp.rs). On top of the latch we also ask the caller to drop
                // the connection so a hand-written peer that ignores the ack
                // cannot keep the socket open.
                if self.requires_external_secret {
                    self.handshake_ok = !bad_secret;
                    if bad_secret {
                        self.close_after_reply = true;
                    }
                }
                self.hello = Some(hello);
                return Some(match (refused, bad_secret, r) {
                    (true, _, Err(e)) => {
                        json!({ "sparkdown_ack": { "ok": false, "error": e } })
                    }
                    (_, true, _) => json!({ "sparkdown_ack": {
                        "ok": false,
                        "error": "external-agent handshake failed: SparkDown refuses this connection."
                    } }),
                    _ => external_ack_ok(is_external),
                });
            }
            // First message was not a hello. If this transport requires the
            // external-agent secret, keep the connection locked: `early` will
            // answer every subsequent message through `dispatch_rejected`.
        }
        let route = match &self.fixed {
            Some(l) => Ok(l.clone()),
            None => {
                let reg = crate::windows::registry();
                resolve_route(&reg, self.hello.as_ref(), externals_allowed(app))
            }
        };
        match route {
            Ok(label) => {
                let _scope = enter_connection_window(&label, self.fixed.is_some());
                dispatch(app, state, msg)
            }
            Err(e) => dispatch_unrouted(app, state, msg, &e),
        }
    }
}

// Thread-local marker: the current dispatch runs on a connection pinned to
// a single window (a per-window MCP socket reverse-forwarded to an SSH
// host, [`Conn::for_window`]). While set, `sparkdown_list_windows` lists
// only the current window.
thread_local! {
    static PINNED_TO_WINDOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// RAII guard: sets [`PINNED_TO_WINDOW`] to true for the lifetime of the
/// returned value, restoring the previous value on drop.
struct PinnedGuard {
    prev: bool,
}

impl Drop for PinnedGuard {
    fn drop(&mut self) {
        let prev = self.prev;
        PINNED_TO_WINDOW.with(|p| p.set(prev));
    }
}

fn enter_pinned() -> PinnedGuard {
    let prev = PINNED_TO_WINDOW.with(|p| p.replace(true));
    PinnedGuard { prev }
}

fn is_pinned_to_window() -> bool {
    PINNED_TO_WINDOW.with(|p| p.get())
}

/// Scope of one routed dispatch: the window `label`, plus the per-window
/// marker when the connection is pinned to one window (`fixed`).
fn enter_connection_window(label: &str, fixed: bool) -> ConnectionScope {
    ConnectionScope {
        _scope: crate::windows::enter(label),
        _pin: fixed.then(enter_pinned),
    }
}

struct ConnectionScope {
    _scope: crate::windows::ScopeGuard,
    _pin: Option<PinnedGuard>,
}

/// Whether a request on a connection with no window is answered with the
/// routing error: every `tools/call`, whatever the tool.
fn refused_when_unrouted(msg: &Value) -> bool {
    msg.get("method").and_then(Value::as_str) == Some("tools/call")
}

/// A connection with no window: everything but tool calls works; every tool
/// call answers the routing error.
fn dispatch_unrouted(
    app: &AppHandle,
    state: &Arc<McpState>,
    msg: &Value,
    err: &str,
) -> Option<Value> {
    if refused_when_unrouted(msg) {
        let id = msg.get("id").cloned()?;
        return Some(rpc_result(
            id,
            json!({ "content": [{ "type": "text", "text": err }], "isError": true }),
        ));
    }
    let _scope = crate::windows::enter("");
    dispatch(app, state, msg)
}

/// The windows an agent can reach (the `sparkdown_list_windows` tool).
///
/// On a per-window (remote-forwarded) connection the result is limited to
/// the connection's own window. On every other connection it lists all windows.
fn list_windows_result() -> Value {
    let pinned = is_pinned_to_window();
    let only = pinned.then(crate::windows::current_label);
    let rows: Vec<Value> = crate::windows::registry()
        .summaries()
        .into_iter()
        .filter(|w| only.as_deref().is_none_or(|l| l == w.label))
        .map(|w| {
            json!({
                "window": w.label,
                "folder": w.display,
                "focused": w.focused,
            })
        })
        .collect();
    text_result(serde_json::to_string_pretty(&json!({ "windows": rows })).unwrap_or_default())
}

/// What the `serve_lines` handler returns for one line. `reply` is the
/// JSON-RPC response to write back (or `None` for a notification); `close`
/// asks the transport to drop the connection after that reply has been
/// flushed. Used to fail a connection closed after a failed external-agent
/// handshake.
#[derive(Default)]
pub struct HandlerAction {
    pub reply: Option<Value>,
    pub close: bool,
}

impl From<Option<Value>> for HandlerAction {
    fn from(reply: Option<Value>) -> Self {
        Self {
            reply,
            close: false,
        }
    }
}

/// Cap on one newline-delimited JSON-RPC line read by [`serve_lines`].
/// Buffers are capped at [`MAX_BUFFER_BYTES`]; a request carrying one such
/// buffer, with its envelope and JSON escaping, fits well under four times
/// that. A longer line ends the connection instead of being buffered. The
/// cap is in bytes because the read is byte-oriented.
pub(crate) const MAX_LINE_BYTES: usize = 4 * MAX_BUFFER_BYTES;

/// Read one newline-terminated line (or up to EOF) into `out`, capped at
/// `max` bytes. Returns `(overflow, eof)`:
/// - `overflow=true` when the peer sent more than `max` bytes without a
///   newline. `out` holds the first `max` bytes; the caller is expected to
///   fail the connection and stop reading.
/// - `eof=true` when `fill_buf` returned no bytes on the current read.
///   If `out` is empty, the stream ended cleanly; if not, `out` holds the
///   final line without a trailing newline.
///
/// The trailing `\n` is kept in `out` when present; [`serve_lines`] trims
/// it like `BufReader::lines()` did.
fn read_bounded_line<R: std::io::BufRead>(
    r: &mut R,
    out: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<(bool, bool)> {
    loop {
        let available = r.fill_buf()?;
        if available.is_empty() {
            return Ok((false, true));
        }
        // Search for a newline in the buffered slice.
        if let Some(i) = available.iter().position(|&b| b == b'\n') {
            // Include the newline.
            let take = i + 1;
            if out.len().saturating_add(take) > max {
                // The line, including the newline we just found, exceeds
                // the cap. Treat as overflow: fill `out` to the cap and
                // stop.
                let room = max.saturating_sub(out.len());
                out.extend_from_slice(&available[..room]);
                r.consume(room);
                return Ok((true, false));
            }
            out.extend_from_slice(&available[..take]);
            r.consume(take);
            return Ok((false, false));
        }
        // No newline in this chunk.
        if out.len().saturating_add(available.len()) > max {
            let room = max.saturating_sub(out.len());
            out.extend_from_slice(&available[..room]);
            r.consume(room);
            return Ok((true, false));
        }
        let n = available.len();
        out.extend_from_slice(available);
        r.consume(n);
    }
}

/// Transport-agnostic line loop: read newline-delimited JSON-RPC from
/// `reader`, write one line per response to `writer`. Notifications produce
/// no reply. Shared by the socket server and the stdio shim. Returns when
/// the peer hangs up, a write fails, or the handler sets `close` on the
/// `HandlerAction` it returns (so a failed handshake can drop the peer
/// instead of waiting for them to hang up).
///
/// Each line is capped at [`MAX_LINE_BYTES`]. If the peer streams more than
/// that without a newline the loop answers with a JSON-RPC parse error and
/// returns: the connection is dropped instead of buffering the rest of the
/// stream. This holds on every transport (core Unix socket, per-window
/// reverse-forwarded socket, Windows pipes) and before the per-window
/// `sparkdown_hello` token check, which only runs on a fully parsed line.
pub fn serve_lines<R, W, F, A>(reader: R, mut writer: W, mut handle: F)
where
    R: std::io::Read,
    W: Write,
    F: FnMut(&Value) -> A,
    A: Into<HandlerAction>,
{
    // `BufReader` so each read batches syscalls. Lines are read through
    // `fill_buf`/`consume` with a running length check
    // (`read_bounded_line`), so `bytes` never grows past `MAX_LINE_BYTES`.
    let mut buf = BufReader::new(reader);
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        bytes.clear();
        let (overflow, eof) = match read_bounded_line(&mut buf, &mut bytes, MAX_LINE_BYTES) {
            Ok(v) => v,
            Err(_) => break,
        };
        if overflow {
            let _ = writeln!(
                writer,
                "{}",
                rpc_error(Value::Null, -32700, "Parse error: line too long")
            )
            .and_then(|_| writer.flush());
            break;
        }
        if bytes.is_empty() && eof {
            break;
        }
        let line = match std::str::from_utf8(&bytes) {
            Ok(s) => s,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let action: HandlerAction = match serde_json::from_str::<Value>(line) {
            Ok(msg) => handle(&msg).into(),
            Err(_) => HandlerAction {
                reply: Some(rpc_error(Value::Null, -32700, "Parse error")),
                close: false,
            },
        };
        if let Some(r) = action.reply {
            if writeln!(writer, "{r}")
                .and_then(|_| writer.flush())
                .is_err()
            {
                break;
            }
        }
        if action.close {
            break;
        }
    }
}

// --- JSON-RPC / MCP ------------------------------------------------------------

fn rpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Route one JSON-RPC message. Returns None for notifications (no id).
pub fn dispatch(app: &AppHandle, state: &Arc<McpState>, msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let id = msg.get("id").cloned();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let Some(id) = id else {
        // Notification (e.g. notifications/initialized): nothing to answer.
        return None;
    };
    Some(match method {
        "initialize" => rpc_result(id, initialize_result(&params)),
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({ "tools": tool_definitions() })),
        "tools/call" => match call_tool(app, state, &params) {
            Ok(v) => rpc_result(id, v),
            Err(e) => rpc_error(id, -32602, &e),
        },
        "resources/list" => rpc_result(id, json!({ "resources": [] })),
        "prompts/list" => rpc_result(id, json!({ "prompts": [] })),
        _ => rpc_error(id, -32601, "Method not found"),
    })
}

fn initialize_result(params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or("");
    let version = if PROTOCOL_VERSIONS.contains(&requested) {
        requested
    } else {
        PROTOCOL_VERSIONS[0]
    };
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "sparkdown", "version": env!("CARGO_PKG_VERSION") },
        "instructions":
            "SparkDown is the user's markdown editor. Call sparkdown_get_context first, and again \
             whenever you need to know what the user is looking at. For files it marks dirty, read \
             them with sparkdown_read_buffer (the exact raw text) — the copy on disk is stale. For \
             specific lines by number (as the editor shows them), call sparkdown_get_lines instead of \
             counting; for the line under the cursor, use cursor_line_text. You may edit files on disk \
             with your own tools as usual; SparkDown reloads them. Exception: a file marked dirty has \
             unsaved user edits that a disk write would clobber — for those, use \
             sparkdown_edit_buffer, which changes the editor buffer instead."
    })
}

/// The agent's vocabulary. Descriptions carry the instructions that the old
/// typed prompt used to; keep them precise.
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "sparkdown_get_context",
            "description": "What the user is viewing in the SparkDown editor: workspace root, the active file with its cursor_line (1-based), cursor_line_text (the exact text of that line) and line_count, the current selection (if any), and every open tab with its path and whether it has unsaved changes (dirty). Call this first, and again whenever you need to know what the user is looking at. line_count and cursor_line use the editor's numbering (the gutter numbers). For 'this line' use cursor_line_text; for any other line, call sparkdown_get_lines instead of counting lines yourself.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "sparkdown_read_buffer",
            "description": "The exact live text of a file open in SparkDown, including unsaved edits: no line numbers, no added markup, safe to edit and send back to sparkdown_edit_buffer. Use this instead of reading the file from disk for any tab marked dirty (the disk copy is stale). To answer about specific lines by number (e.g. 'what is on line 7'), call sparkdown_get_lines instead of counting lines in this output. Fails if the file is not open in SparkDown.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path of the open file, as listed by sparkdown_get_context." }
                },
                "required": ["path"]
            }
        },
        {
            "name": "sparkdown_get_lines",
            "description": "Get specific lines of a file open in SparkDown by 1-based line number (the numbers the editor shows). Use this for questions like 'what is on line 7' instead of counting lines in sparkdown_read_buffer output. For the line under the cursor, sparkdown_get_context already includes cursor_line_text. Returns JSON: {path, line_count, start_line, end_line, lines: [{n, text}]}. Numbering matches the editor: \\n, \\r\\n and \\r each end a line, text is the exact line without its line ending, a trailing newline is followed by one more (empty) line, and an empty file has one empty line. Ranges are inclusive; end_line past the end is clamped to line_count; at most 2000 lines per call (truncated_range: true when clipped).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path of the open file, as listed by sparkdown_get_context." },
                    "start_line": { "type": "integer", "minimum": 1, "description": "First line to return, 1-based. Must not be past the last line." },
                    "end_line": { "type": "integer", "minimum": 1, "description": "Last line to return, 1-based and inclusive (default: start_line, i.e. one line; a value past the end is clamped to line_count)." }
                },
                "required": ["path", "start_line"], "additionalProperties": false
            }
        },
        {
            "name": "sparkdown_get_selection",
            "description": "The text currently selected in the editor, with the file it belongs to. Empty when nothing is selected. Use it when the user says 'this', 'here', or 'the selected part'.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "sparkdown_edit_buffer",
            "description": "Replace the full text of a file that is open in SparkDown with new content, as an UNSAVED edit in the editor (nothing is written to disk; the user reviews, undoes, or saves). Use this when the file is marked dirty — it has unsaved user edits that a disk write would clobber — or when the user wants to review before anything is saved. For other files, editing on disk with your normal tools is fine. Fails if the file is not open.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path of the open file." },
                    "content": { "type": "string", "description": "The complete new text of the file, exactly as it should be." }
                },
                "required": ["path", "content"], "additionalProperties": false
            }
        },
        {
            "name": "sparkdown_open_file",
            "description": "Open a file in the SparkDown editor (and optionally jump to a line) so the user sees it. Use it to show the user something you refer to.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path of the file to open." },
                    "line": { "type": "integer", "minimum": 1, "description": "1-based line to scroll to." }
                },
                "required": ["path"], "additionalProperties": false
            }
        },
        {
            "name": "sparkdown_list_changes",
            "description": "The git working-tree changes of the SparkDown workspace (what changed since the last commit), as the user sees them in SparkDown's Changes view: each path with its status (modified/added/deleted/renamed/untracked), whether it is staged, and SparkDown's review verdict — meat (worth reviewing) or noise (lockfile, generated, build output, dependency, source map, minified, snapshot, OS file). Call this to review what you or the user changed; start with the meat. Read-only.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "sparkdown_read_diff",
            "description": "The unified diff of one changed file versus HEAD (untracked files diff against nothing). mode \"reading\" (default) is SparkDown's reading diff: import-only and whitespace-only hunks are replaced by one marker line each, so you read only the substantive changes. mode \"full\" is the verbatim diff. Read-only.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path of the changed file, exactly as listed by sparkdown_list_changes (relative to the repository top level)." },
                    "mode": { "type": "string", "enum": ["reading", "full"], "description": "reading (default) or full." }
                },
                "required": ["path"], "additionalProperties": false
            }
        },
        {
            "name": "sparkdown_list_windows",
            "description": "The SparkDown windows that are open: each window's id, its folder (local path, or host:path for a remote folder) and whether it is focused. Your tools act on the window of the folder you were started in.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }
    ])
}

fn text_result(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": false })
}

fn error_result(text: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}

fn call_tool(app: &AppHandle, state: &Arc<McpState>, params: &Value) -> Result<Value, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or("missing tool name")?;
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let mut snap = state.snapshot_of(&crate::windows::current_label());
    // Read the setting on every call, not only from the last publish, so
    // switching it off takes effect before any window publishes again.
    if let Some(store) = app.try_state::<crate::session::ConfigStore>() {
        snap.enabled &= store.pref_bool("agent_context_enabled", true);
    }
    if let Some(result) = snapshot_tool(&snap, name, &args) {
        return Ok(result);
    }
    Ok(match name {
        "sparkdown_edit_buffer" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let content = args.get("content").and_then(Value::as_str).unwrap_or("");
            if !snap.tabs.iter().any(|t| t.path.as_deref() == Some(path)) {
                return Ok(error_result(&format!(
                    "{path} is not open in SparkDown. Edit it on disk instead."
                )));
            }
            if let Some(refusal) = edit_buffer_refusal(&snap, path) {
                return Ok(error_result(&refusal));
            }
            match roundtrip(app, state, "mcp://edit", json!({ "path": path, "content": content })) {
                Ok(r) if r.ok => text_result(format!(
                    "Applied to the editor buffer for {path} as an unsaved change; the user can review and save."
                )),
                Ok(r) => error_result(&r.message),
                Err(e) => error_result(&e),
            }
        }
        "sparkdown_open_file" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let line = args.get("line").and_then(Value::as_u64);
            match roundtrip(
                app,
                state,
                "mcp://open",
                json!({ "path": path, "line": line }),
            ) {
                Ok(r) if r.ok => text_result(format!("Opened {path} in SparkDown.")),
                Ok(r) => error_result(&r.message),
                Err(e) => error_result(&e),
            }
        }
        "sparkdown_list_changes" => match list_changes(&snap) {
            Ok(v) => text_result(v.to_string()),
            Err(e) => error_result(&e),
        },
        "sparkdown_read_diff" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let full = args.get("mode").and_then(Value::as_str) == Some("full");
            match read_diff(&snap, path, full) {
                Ok(text) => text_result(text),
                Err(e) => error_result(&e),
            }
        }
        other => return Err(format!("unknown tool: {other}")),
    })
}

/// The tools answered from the snapshot alone (no frontend round trip, no
/// git), and the `enabled` gate that covers every tool. `None` means the
/// tool is not one of these and the caller dispatches it.
fn snapshot_tool(snap: &Snapshot, name: &str, args: &Value) -> Option<Value> {
    if !snap.enabled {
        return Some(error_result(
            "The user has switched off editor context sharing in SparkDown (Settings → Agents).",
        ));
    }
    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
    Some(match name {
        "sparkdown_get_context" => text_result(context_json(snap)),
        // Old `numbered` / `start_line` / `end_line` arguments are ignored:
        // this tool always returns the exact raw text.
        "sparkdown_read_buffer" => read_buffer_result(snap, path),
        "sparkdown_get_lines" => get_lines_result(snap, path, args),
        "sparkdown_get_selection" => text_result(
            json!({
                "path": snap.active_path,
                "selection": snap.selection.clone().unwrap_or_default(),
                "empty": snap.selection.as_deref().unwrap_or("").is_empty(),
            })
            .to_string(),
        ),
        "sparkdown_list_windows" => list_windows_result(),
        _ => return None,
    })
}

/// The workspace's git status with SparkDown's meat/noise verdict per path.
/// Uses the same `git_status` as the Changes view (local or remote).
fn list_changes(snap: &Snapshot) -> Result<Value, String> {
    let root = snap
        .workspace_root
        .clone()
        .ok_or("No workspace folder is open in SparkDown.")?;
    let status = crate::git::git_status_impl(root)?;
    if !status.is_repo {
        return Ok(json!({ "is_repo": false, "changes": [] }));
    }
    let changes: Vec<Value> = status
        .changes
        .iter()
        .map(|c| {
            let noise = crate::meat::classify_file(&c.path);
            json!({
                "path": c.path,
                "status": c.status,
                "staged": c.staged,
                "verdict": if noise.is_some() { "noise" } else { "meat" },
                "noise_reason": noise.map(|r| r.as_str()),
            })
        })
        .collect();
    let meat = changes.iter().filter(|c| c["verdict"] == "meat").count();
    Ok(json!({
        "is_repo": true,
        "branch": status.branch,
        "top_level": status.top_level,
        "meat_count": meat,
        "noise_count": changes.len() - meat,
        "changes": changes,
    }))
}

/// One file's diff, abridged to the reading diff unless `full`.
fn read_diff(snap: &Snapshot, path: &str, full: bool) -> Result<String, String> {
    if path.is_empty() {
        return Err("path is required".into());
    }
    let root = snap
        .workspace_root
        .clone()
        .ok_or("No workspace folder is open in SparkDown.")?;
    let status = crate::git::git_status_impl(root)?;
    if !status.is_repo {
        return Err("The workspace is not a git repository.".into());
    }
    let top = status
        .top_level
        .clone()
        .ok_or("could not resolve the repository top level")?;
    let change = status.changes.iter().find(|c| c.path == path).ok_or_else(|| {
        format!("{path} is not in the working-tree changes; call sparkdown_list_changes for the current list.")
    })?;
    let diff = crate::git::git_diff_file_impl(top, path.to_string(), change.status == "untracked")?;
    if full {
        return Ok(diff);
    }
    let (text, omitted) = crate::meat::abridge_diff(&diff);
    Ok(if omitted == 0 {
        text
    } else {
        format!(
            "{text}\n({omitted} noise hunk{} omitted; mode \"full\" shows everything)\n",
            if omitted == 1 { "" } else { "s" }
        )
    })
}

/// Whole-MiB form of `MAX_BUFFER_BYTES` for user-facing messages.
fn max_buffer_mib() -> usize {
    MAX_BUFFER_BYTES / (1024 * 1024)
}

/// The lines of a buffer as the editor (CodeMirror) numbers them, each
/// WITHOUT its line ending. `\r\n`, `\r` and `\n` each end a line (as
/// CodeMirror's default line splitting does); a trailing line ending is
/// followed by one more, empty, line; an empty buffer is one empty line.
/// So `"a\nb\n"` is 3 lines (`a`, `b`, ``), matching the editor's gutter.
fn editor_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(['\r', '\n']) {
        lines.push(&rest[..i]);
        let eol = if rest[i..].starts_with("\r\n") { 2 } else { 1 };
        rest = &rest[i + eol..];
    }
    lines.push(rest);
    lines
}

/// Number of lines, as the editor counts them (never 0).
fn line_count(text: &str) -> usize {
    editor_lines(text).len()
}

/// The text of 1-based line `n` (line ending stripped), `None` past the end.
fn line_text(text: &str, n: u32) -> Option<String> {
    let i = (n as usize).checked_sub(1)?;
    editor_lines(text).get(i).map(|l| l.to_string())
}

/// Most lines one `sparkdown_get_lines` call returns.
const MAX_GET_LINES: usize = 2000;

/// A 1-based line argument: absent / null → None; a positive integer (or a
/// string of one) → Some; anything else is an error naming the argument.
fn line_arg(args: &Value, key: &str) -> Result<Option<usize>, String> {
    let bad = || format!("{key} must be a positive integer (1-based line number).");
    let n = match args.get(key) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Number(n)) => n.as_u64().ok_or_else(bad)?,
        Some(Value::String(s)) => s.trim().parse::<u64>().map_err(|_| bad())?,
        Some(_) => return Err(bad()),
    };
    if n == 0 {
        return Err(bad());
    }
    Ok(Some(usize::try_from(n).unwrap_or(usize::MAX)))
}

/// The open tab for `path` whose text SparkDown holds.
fn open_tab<'a>(snap: &'a Snapshot, path: &str) -> Option<&'a TabInfo> {
    snap.tabs
        .iter()
        .find(|t| t.path.as_deref() == Some(path) && t.content.is_some())
}

fn not_open(path: &str) -> Value {
    error_result(&format!(
        "{path} is not open in SparkDown (or its text is unavailable). Read it from disk."
    ))
}

/// `sparkdown_read_buffer`: the exact live text of an open file (no
/// numbering, no footer). A clear notice is appended only when SparkDown
/// holds a truncated copy, so the agent does not mistake the cut text for
/// the whole file.
fn read_buffer_result(snap: &Snapshot, path: &str) -> Value {
    let Some(t) = open_tab(snap, path) else {
        return not_open(path);
    };
    let mut out = t.content.clone().unwrap_or_default();
    if t.truncated {
        out.push_str(&format!(
            "\n\n[SparkDown: this buffer is larger than {} MiB and the text above is TRUNCATED here — the tail is not included. It has unsaved edits, so the on-disk copy is also incomplete. Do not treat this as the full file.]",
            max_buffer_mib()
        ));
    }
    text_result(out)
}

/// `sparkdown_get_lines`: lines `start_line..=end_line` (1-based, editor
/// numbering; `end_line` defaults to `start_line` and is clamped to the last
/// line) as JSON, each line number a separate field from its exact text.
fn get_lines_result(snap: &Snapshot, path: &str, args: &Value) -> Value {
    let (start, end) = match (line_arg(args, "start_line"), line_arg(args, "end_line")) {
        (Err(e), _) | (_, Err(e)) => return error_result(&e),
        (Ok(None), _) => return error_result("start_line is required (1-based line number)."),
        (Ok(Some(s)), Ok(e)) => (s, e.unwrap_or(s)),
    };
    if end < start {
        return error_result(&format!(
            "end_line ({end}) is before start_line ({start}); both are 1-based and inclusive."
        ));
    }
    let Some(t) = open_tab(snap, path) else {
        return not_open(path);
    };
    let lines = editor_lines(t.content.as_deref().unwrap_or_default());
    let total = lines.len();
    if start > total {
        return error_result(&format!(
            "start_line {start} is past the end: {path} has {total} line{}.",
            if total == 1 { "" } else { "s" }
        ));
    }
    let clamped = end.min(total);
    let last = clamped.min(start + MAX_GET_LINES - 1);
    let mut out = json!({
        "path": path,
        "line_count": total,
        "start_line": start,
        "end_line": last,
        "lines": lines[start - 1..last]
            .iter()
            .enumerate()
            .map(|(i, l)| json!({ "n": start + i, "text": l }))
            .collect::<Vec<_>>(),
    });
    if last < clamped {
        out["truncated_range"] = json!(true);
        out["hint"] = json!(format!(
            "At most {MAX_GET_LINES} lines per call; call again with start_line {} for the rest.",
            last + 1
        ));
    }
    if t.truncated {
        out["buffer_truncated"] = json!(true);
        out["note"] = json!(format!(
            "SparkDown holds only the first {} MiB of this buffer; line_count counts that copy, not the whole file.",
            max_buffer_mib()
        ));
    }
    text_result(out.to_string())
}

/// `sparkdown_edit_buffer` guard: refuse (with the reason) when the target tab
/// was truncated. `edit_buffer` replaces the WHOLE buffer, so applying it to a
/// tab we only hold a cut copy of would silently drop everything past the cut.
fn edit_buffer_refusal(snap: &Snapshot, path: &str) -> Option<String> {
    snap.tabs
        .iter()
        .any(|t| t.path.as_deref() == Some(path) && t.truncated)
        .then(|| {
            format!(
                "{path} is larger than {} MiB and SparkDown holds only a truncated copy, so a whole-buffer replacement would drop everything past the cut. Edit a smaller file, or ask the user to split this one.",
                max_buffer_mib()
            )
        })
}

fn context_json(snap: &Snapshot) -> String {
    let active_tab = |p: &String| snap.tabs.iter().find(|t| t.path.as_deref() == Some(p));
    json!({
        "workspace_root": snap.workspace_root,
        "active": snap.active_path.as_ref().map(|p| {
            let text = active_tab(p).and_then(|t| t.content.as_deref());
            json!({
                "path": p,
                "title": snap.active_title,
                "cursor_line": snap.cursor_line,
                // The cursor line's own text, so "what is on this line" needs
                // no counting (null when the text is unavailable).
                "cursor_line_text": text.zip(snap.cursor_line).and_then(|(t, n)| line_text(t, n)),
                "line_count": text.map(line_count),
                "dirty": active_tab(p).map(|t| t.dirty).unwrap_or(false),
            })
        }),
        "has_selection": snap.selection.as_deref().map(|s| !s.is_empty()).unwrap_or(false),
        "tabs": snap.tabs.iter().map(|t| json!({
            "path": t.path, "title": t.title, "dirty": t.dirty,
            "read_with": if t.dirty { "sparkdown_read_buffer" } else { "disk or sparkdown_read_buffer" },
        })).collect::<Vec<_>>(),
        "updated_at": snap.updated_at,
    })
    .to_string()
}

/// Emit an event to the frontend and wait for its `mcp_reply`.
fn roundtrip(
    app: &AppHandle,
    state: &Arc<McpState>,
    event: &str,
    mut payload: Value,
) -> Result<RoundtripReply, String> {
    let id = {
        let mut n = state.next_id.lock().map_err(|_| "state poisoned")?;
        let id = *n;
        *n += 1;
        id
    };
    let (tx, rx) = channel();
    let label = crate::windows::current_label();
    state
        .pending
        .lock()
        .map_err(|_| "state poisoned")?
        .insert(id, (label.clone(), tx));
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("id".into(), json!(id));
    }
    app.emit_to(label.as_str(), event, payload)
        .map_err(|e| e.to_string())?;
    let out = rx
        .recv_timeout(ROUNDTRIP_TIMEOUT)
        .map_err(|_| "SparkDown did not apply the change in time.".to_string());
    if out.is_err() {
        if let Ok(mut p) = state.pending.lock() {
            p.remove(&id);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Tauri command body runs with no window scope. The install must still
    /// pick the target (this machine or the host) for the window that asked:
    /// here a window with a remote session but no agent forward, which must
    /// end in the forward error and never in a local install attempt.
    #[test]
    fn install_picks_the_target_in_the_asking_windows_scope() {
        let label = "w-install-target-test";
        {
            let _scope = crate::windows::enter(label);
            crate::remote::set_session_for_test(Some(crate::remote::RemoteSession {
                host: "sd-test-host".into(),
                path: "/proj".into(),
                home: String::new(),
            }));
        }
        assert_eq!(
            crate::windows::current_label(),
            crate::windows::DEFAULT_LABEL
        );
        let result =
            tauri::async_runtime::block_on(install_agent_in(label.into(), "no-such-agent".into()));
        {
            let _scope = crate::windows::enter(label);
            crate::remote::set_session_for_test(None);
        }
        let err = result.expect_err("no forward on the host, so no install");
        assert!(
            err.contains("remote MCP forward"),
            "the install took the window for a local one: {err}"
        );
    }

    #[test]
    fn not_listed_message_names_the_file_and_host() {
        let m = not_listed_message("grok", Some(".grok/config.toml"), Some("sd-direct"));
        assert!(m.contains("~/.grok/config.toml on sd-direct"), "{m}");
        assert!(m.starts_with("grok reported success"), "{m}");
        let m = not_listed_message("x", None, None);
        assert!(m.contains("its config file."), "{m}");
    }

    #[test]
    fn random_token_is_32_hex_and_independent_draws() {
        // Length/charset contract preserved from the old helper.
        let a = random_token();
        assert_eq!(a.len(), 32, "{a}");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
        // Independent OS-CSPRNG draws of 128-bit tokens never collide in
        // practice. This checks the length/charset and the per-call
        // independence that callers (pipe names, the forward token, window
        // tokens) rely on.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..256 {
            assert!(seen.insert(random_token()), "random_token collided");
        }
    }

    fn two_windows() -> (
        crate::windows::Registry,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let base = std::env::temp_dir()
            .join(format!("sd-route-{}", std::process::id()))
            .canonicalize()
            .unwrap_or_else(|_| {
                let p = std::env::temp_dir().join(format!("sd-route-{}", std::process::id()));
                std::fs::create_dir_all(&p).unwrap();
                p.canonicalize().unwrap()
            });
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let mut reg = crate::windows::Registry::default();
        for (l, d) in [("w-a", &a), ("w-b", &b)] {
            reg.register(l);
            let id = crate::windows::local_folder_id(d.to_str().unwrap()).unwrap();
            reg.set_folder(l, Some(id), Some(d.to_string_lossy().to_string()))
                .unwrap();
        }
        (reg, a, b)
    }

    fn token_of(p: &std::path::Path) -> String {
        crate::windows::folder_token(&crate::windows::local_folder_id(p.to_str().unwrap()).unwrap())
    }

    #[test]
    fn terminal_agents_route_by_token_then_by_their_folder() {
        let (reg, a, b) = two_windows();
        let h = |token: Option<String>, cwd: Option<&std::path::Path>| Hello {
            terminal: true,
            token,
            cwd: cwd.map(|p| p.to_string_lossy().to_string()),
            ..Default::default()
        };
        // The token wins even when the agent cd'd elsewhere.
        assert_eq!(
            resolve_route(&reg, Some(&h(Some(token_of(&b)), Some(&a))), false).unwrap(),
            "w-b"
        );
        // Unknown / missing token: the terminal's folder.
        assert_eq!(
            resolve_route(
                &reg,
                Some(&h(Some("nope".into()), Some(&a.join("sub")))),
                false
            )
            .unwrap(),
            "w-a"
        );
        assert_eq!(
            resolve_route(&reg, Some(&h(None, Some(&b))), false).unwrap(),
            "w-b"
        );
        // Neither, with two windows: an error that lists them.
        let e = resolve_route(
            &reg,
            Some(&h(None, Some(std::path::Path::new("/elsewhere")))),
            false,
        )
        .unwrap_err();
        assert!(e.contains("[w-a]") && e.contains("[w-b]"), "{e}");
        // Tokens are stable for a folder and differ between folders.
        assert_eq!(token_of(&a), token_of(&a));
        assert_ne!(token_of(&a), token_of(&b));
    }

    /// The Windows shim started by an agent under WSL gets a
    /// `\\wsl.localhost\…` cwd (a Linux folder), which matches no window.
    /// The forwarded token still routes it; without one it is refused with
    /// the window list, never sent to a guessed window.
    #[test]
    fn wsl_launched_shim_routes_by_token_despite_a_wsl_cwd() {
        let (reg, _a, b) = two_windows();
        let cwd = r"\\wsl.localhost\Ubuntu\home\jane\proj".to_string();
        let h = |token: Option<String>| Hello {
            terminal: true,
            token,
            cwd: Some(cwd.clone()),
            ..Default::default()
        };
        assert_eq!(
            resolve_route(&reg, Some(&h(Some(token_of(&b)))), false).unwrap(),
            "w-b"
        );
        let e = resolve_route(&reg, Some(&h(None)), false).unwrap_err();
        assert!(e.contains("[w-a]") && e.contains("[w-b]"), "{e}");
    }

    /// The line a user runs inside WSL to register the Windows shim,
    /// with the `/p`-translated `$SPARKDOWN_MCP_SHIM` (spaces, apostrophe).
    #[test]
    fn wsl_registration_line_quotes_the_translated_shim_path() {
        let exe = "/mnt/c/Users/Jane O'Brien/AppData/Local/SparkDown/sparkdown.exe";
        assert_eq!(
            posix_command_line(&agent_mcp_commands("claude", exe).unwrap().0),
            r"claude mcp add sparkdown --scope user -- '/mnt/c/Users/Jane O'\''Brien/AppData/Local/SparkDown/sparkdown.exe' --mcp-stdio"
        );
    }

    #[test]
    fn external_agents_are_off_by_default_and_must_name_a_folder() {
        let (reg, a, _b) = two_windows();
        let ext = |folder: Option<&std::path::Path>| Hello {
            terminal: false,
            folder: folder.map(|p| p.to_string_lossy().to_string()),
            ..Default::default()
        };
        let off = resolve_route(&reg, Some(&ext(Some(&a))), false).unwrap_err();
        assert!(off.contains("External agents"), "{off}");
        assert_eq!(
            resolve_route(&reg, Some(&ext(Some(&a))), true).unwrap(),
            "w-a"
        );
        let unnamed = resolve_route(&reg, Some(&ext(None)), true).unwrap_err();
        assert!(
            unnamed.contains("--folder") && unnamed.contains("[w-a]"),
            "{unnamed}"
        );
        let missing =
            resolve_route(&reg, Some(&ext(Some(std::path::Path::new("/nope")))), true).unwrap_err();
        assert!(missing.contains("not open"), "{missing}");
        // Exactly one window: an unnamed external agent gets it.
        let mut one = crate::windows::Registry::default();
        one.register("w-only");
        assert_eq!(
            resolve_route(&one, Some(&ext(None)), true).unwrap(),
            "w-only"
        );
        // A client with no hello (old shim / remote bridge) is a terminal.
        assert_eq!(resolve_route(&one, None, false).unwrap(), "w-only");
    }

    #[test]
    fn unrouted_connections_refuse_every_tool_call() {
        for name in ["sparkdown_get_context", "sparkdown_list_windows"] {
            let call = json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": { "name": name, "arguments": {} }
            });
            assert!(refused_when_unrouted(&call), "{name}");
        }
        for method in ["initialize", "tools/list", "ping"] {
            let msg = json!({ "jsonrpc": "2.0", "id": 1, "method": method });
            assert!(!refused_when_unrouted(&msg), "{method}");
        }
    }

    #[test]
    fn list_windows_is_a_tool() {
        let tools = tool_definitions();
        assert!(tools
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "sparkdown_list_windows"));
    }

    #[test]
    fn snapshots_are_isolated_per_window() {
        let state = McpState::new();
        let mut a = snap();
        a.workspace_root = Some("/a".into());
        let mut b = snap();
        b.workspace_root = Some("/b".into());
        b.tabs[0].content = Some("b text".into());
        publish_for(&state, "w-a", a);
        publish_for(&state, "w-b", b);
        assert_eq!(
            state.snapshot_of("w-a").workspace_root.as_deref(),
            Some("/a")
        );
        assert_eq!(
            state.snapshot_of("w-b").workspace_root.as_deref(),
            Some("/b")
        );
        // Carry-forward of omitted text only looks at the same window.
        let mut again = snap();
        again.workspace_root = Some("/b".into());
        again.tabs[0].content = None;
        publish_for(&state, "w-b", again);
        assert_eq!(
            state.snapshot_of("w-b").tabs[0].content.as_deref(),
            Some("b text")
        );
        assert_eq!(
            state.snapshot_of("w-a").tabs[0].content.as_deref(),
            Some("live text")
        );
        state.release_window("w-a");
        assert!(state.snapshot_of("w-a").workspace_root.is_none());
        assert!(state.snapshot_of("other").tabs.is_empty());
    }

    fn snap() -> Snapshot {
        Snapshot {
            workspace_root: Some("/w".into()),
            active_path: Some("/w/a.md".into()),
            active_title: Some("a.md".into()),
            cursor_line: Some(3),
            selection: Some("sel".into()),
            tabs: vec![
                TabInfo {
                    path: Some("/w/a.md".into()),
                    title: "a.md".into(),
                    dirty: true,
                    content: Some("live text".into()),
                    truncated: false,
                },
                TabInfo {
                    path: Some("/w/b.md".into()),
                    title: "b.md".into(),
                    dirty: false,
                    content: Some("saved".into()),
                    truncated: false,
                },
            ],
            enabled: true,
            updated_at: None,
        }
    }

    #[test]
    fn initialize_negotiates_a_known_version() {
        let r = initialize_result(&json!({ "protocolVersion": "2025-03-26" }));
        assert_eq!(r["protocolVersion"], "2025-03-26");
        let r = initialize_result(&json!({ "protocolVersion": "1999-01-01" }));
        assert_eq!(r["protocolVersion"], PROTOCOL_VERSIONS[0]);
        assert_eq!(r["serverInfo"]["name"], "sparkdown");
        assert!(r["instructions"]
            .as_str()
            .unwrap()
            .contains("sparkdown_get_context"));
        let instructions = r["instructions"].as_str().unwrap();
        assert!(instructions.contains("sparkdown_get_lines"));
        assert!(!instructions.contains("<TAB>"));
    }

    #[test]
    fn tools_are_well_formed() {
        let tools = tool_definitions();
        let names: Vec<&str> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "sparkdown_get_context",
                "sparkdown_read_buffer",
                "sparkdown_get_lines",
                "sparkdown_get_selection",
                "sparkdown_edit_buffer",
                "sparkdown_open_file",
                "sparkdown_list_changes",
                "sparkdown_read_diff",
                "sparkdown_list_windows"
            ]
        );
        for t in tools.as_array().unwrap() {
            assert!(t["description"].as_str().unwrap().len() > 40);
            assert_eq!(t["inputSchema"]["type"], "object");
        }
    }

    #[test]
    fn context_marks_dirty_tabs_for_buffer_reads() {
        let s = snap();
        let v: Value = serde_json::from_str(&context_json(&s)).unwrap();
        assert_eq!(v["active"]["path"], "/w/a.md");
        assert_eq!(v["active"]["dirty"], true);
        assert_eq!(v["active"]["cursor_line"], 3);
        assert_eq!(v["has_selection"], true);
        assert_eq!(v["tabs"][0]["read_with"], "sparkdown_read_buffer");
        assert_eq!(v["tabs"][1]["dirty"], false);
    }

    #[test]
    fn publish_truncates_oversized_buffers_at_char_boundary() {
        let big = format!("{}😀", "x".repeat(MAX_BUFFER_BYTES - 2));
        let cut = truncate_at_char_boundary(&big, MAX_BUFFER_BYTES);
        assert_eq!(cut.len(), MAX_BUFFER_BYTES - 2);
    }

    #[test]
    fn cap_flags_only_the_tabs_it_cuts() {
        let mut tabs = vec![
            TabInfo {
                path: Some("/w/big.md".into()),
                title: "big.md".into(),
                dirty: true,
                content: Some("z".repeat(MAX_BUFFER_BYTES + 100)),
                truncated: false,
            },
            TabInfo {
                path: Some("/w/small.md".into()),
                title: "small.md".into(),
                dirty: true,
                content: Some("small".into()),
                truncated: false,
            },
        ];
        cap_tab_buffers(&mut tabs);
        assert!(tabs[0].truncated);
        assert_eq!(tabs[0].content.as_ref().unwrap().len(), MAX_BUFFER_BYTES);
        assert!(!tabs[1].truncated);
    }

    #[test]
    fn read_buffer_flags_truncation_and_edit_refuses() {
        let mut s = snap();
        // Mark the open tab as truncated (as cap_tab_buffers would).
        s.tabs[0].truncated = true;

        let read = read_buffer_result(&s, "/w/a.md");
        assert_eq!(read["isError"], false);
        let text = read["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("live text\n\n["), "keeps the text: {text}");
        assert!(text.contains("TRUNCATED"), "flags truncation: {text}");

        // A non-truncated tab reads clean.
        let clean = read_buffer_result(&s, "/w/b.md");
        assert_eq!(clean["content"][0]["text"], "saved");

        // edit_buffer refuses the truncated tab, allows the intact one.
        assert!(edit_buffer_refusal(&s, "/w/a.md").is_some());
        assert!(edit_buffer_refusal(&s, "/w/b.md").is_none());
    }

    /// A snapshot with one open tab holding `text`, cursor on `cursor`.
    fn snap_with(text: &str, cursor: u32) -> Snapshot {
        let mut s = snap();
        s.cursor_line = Some(cursor);
        s.tabs[0].content = Some(text.into());
        s
    }

    /// Call a snapshot tool the way `tools/call` does: (isError, text).
    #[test]
    fn switching_sharing_off_drops_every_window_cached_text() {
        let state = McpState::new();
        publish_for(&state, "w-a", snap());
        publish_for(&state, "w-b", snap());
        state.disable_all();
        for label in ["w-a", "w-b"] {
            let s = state.snapshot_of(label);
            assert!(!s.enabled);
            assert!(s.tabs.is_empty());
            assert!(s.selection.is_none());
            let (err, text) = call(&s, "sparkdown_read_buffer", json!({ "path": "/w/a.md" }));
            assert!(err);
            assert!(text.contains("switched off"), "{text}");
        }
    }

    fn call(s: &Snapshot, name: &str, args: Value) -> (bool, String) {
        let r = snapshot_tool(s, name, &args).expect("a snapshot tool");
        (
            r["isError"].as_bool().unwrap(),
            r["content"][0]["text"].as_str().unwrap().to_string(),
        )
    }

    fn get_lines(s: &Snapshot, mut args: Value) -> Value {
        args["path"] = json!("/w/a.md");
        let (err, text) = call(s, "sparkdown_get_lines", args);
        assert!(!err, "{text}");
        serde_json::from_str(&text).unwrap()
    }

    fn get_lines_err(s: &Snapshot, mut args: Value) -> String {
        args["path"] = json!("/w/a.md");
        let (err, text) = call(s, "sparkdown_get_lines", args);
        assert!(err, "expected an error: {text}");
        text
    }

    #[test]
    fn read_buffer_is_the_exact_raw_text_and_ignores_old_params() {
        for body in [
            "# Title\n\nline three\n",
            "1\tfirst\n2\tsecond\n", // content that starts with numbers and tabs
            "1. one\n2. two",
            "2024\tQ1\r\n2023\tQ4\r\n",
            "",
        ] {
            let s = snap_with(body, 1);
            for args in [
                json!({ "path": "/w/a.md" }),
                json!({ "path": "/w/a.md", "numbered": true, "start_line": 2, "end_line": 2 }),
                json!({ "path": "/w/a.md", "numbered": "yes", "start_line": 0 }),
            ] {
                let (err, text) = call(&s, "sparkdown_read_buffer", args.clone());
                assert!(!err, "{args}");
                assert_eq!(text, body, "{args}");
            }
        }
        let (err, text) = call(
            &snap(),
            "sparkdown_read_buffer",
            json!({ "path": "/w/x.md" }),
        );
        assert!(err);
        assert!(text.contains("not open"), "{text}");
    }

    #[test]
    fn editor_lines_match_codemirror() {
        // CodeMirror: doc.lines of "a\nb\n" is 3 (empty last line), of "" is 1;
        // \r\n, \r and \n all end a line.
        assert_eq!(editor_lines("a\nb\n"), ["a", "b", ""]);
        assert_eq!(editor_lines("a\nb"), ["a", "b"]);
        assert_eq!(editor_lines(""), [""]);
        assert_eq!(editor_lines("a\r\nb\r\n"), ["a", "b", ""]);
        assert_eq!(editor_lines("a\rb"), ["a", "b"]);
        assert_eq!(editor_lines("\n\n"), ["", "", ""]);
    }

    #[test]
    fn get_lines_single_line_and_range() {
        let body: String = (1..=10).map(|i| format!("L{i}\n")).collect();
        let s = snap_with(&body, 1);
        let v = get_lines(&s, json!({ "start_line": 7 }));
        assert_eq!(
            v,
            json!({
                "path": "/w/a.md", "line_count": 11, "start_line": 7, "end_line": 7,
                "lines": [{ "n": 7, "text": "L7" }]
            })
        );
        let v = get_lines(&s, json!({ "start_line": 2, "end_line": 4 }));
        assert_eq!(
            v["lines"],
            json!([{ "n": 2, "text": "L2" }, { "n": 3, "text": "L3" }, { "n": 4, "text": "L4" }])
        );
        // String integers are accepted.
        let v = get_lines(&s, json!({ "start_line": "3", "end_line": "3" }));
        assert_eq!(v["lines"][0]["text"], "L3");
        // Numbered-looking content is returned verbatim.
        let v = get_lines(
            &snap_with("1\tx\n2. y\n", 1),
            json!({ "start_line": 1, "end_line": 2 }),
        );
        assert_eq!(
            v["lines"],
            json!([{ "n": 1, "text": "1\tx" }, { "n": 2, "text": "2. y" }])
        );
    }

    #[test]
    fn get_lines_clamps_and_caps_ranges() {
        let body: String = (1..=10).map(|i| format!("L{i}\n")).collect();
        let s = snap_with(&body, 1);
        // end_line past the end is clamped; the trailing newline's empty line 11 counts.
        let v = get_lines(&s, json!({ "start_line": 9, "end_line": 99 }));
        assert_eq!(v["end_line"], 11);
        assert_eq!(
            v["lines"],
            json!([{ "n": 9, "text": "L9" }, { "n": 10, "text": "L10" }, { "n": 11, "text": "" }])
        );
        assert!(v.get("truncated_range").is_none());

        let big: String = (1..=2500).map(|i| format!("L{i}\n")).collect();
        let s = snap_with(&big, 1);
        let v = get_lines(&s, json!({ "start_line": 1, "end_line": 2500 }));
        assert_eq!(v["end_line"], 2000);
        assert_eq!(v["lines"].as_array().unwrap().len(), 2000);
        assert_eq!(v["truncated_range"], true);
        assert!(v["hint"].as_str().unwrap().contains("start_line 2001"));
        // A clamp to the end within the cap is not a truncated range.
        let v = get_lines(&s, json!({ "start_line": 2000, "end_line": 9999 }));
        assert_eq!(v["end_line"], 2501);
        assert!(v.get("truncated_range").is_none());
    }

    #[test]
    fn get_lines_rejects_invalid_arguments() {
        let s = snap_with("a\nb\nc", 1);
        for (args, needle) in [
            (json!({}), "start_line is required"),
            (
                json!({ "start_line": 0 }),
                "start_line must be a positive integer",
            ),
            (
                json!({ "start_line": -1 }),
                "start_line must be a positive integer",
            ),
            (json!({ "start_line": 1.5 }), "start_line must be"),
            (json!({ "start_line": "x" }), "start_line must be"),
            (
                json!({ "start_line": 1, "end_line": 0 }),
                "end_line must be",
            ),
            (
                json!({ "start_line": 3, "end_line": 2 }),
                "is before start_line",
            ),
            (
                json!({ "start_line": 4 }),
                "past the end: /w/a.md has 3 lines",
            ),
        ] {
            let text = get_lines_err(&s, args.clone());
            assert!(text.contains(needle), "{args}: {text}");
        }
        let (err, text) = call(
            &s,
            "sparkdown_get_lines",
            json!({ "path": "/w/x.md", "start_line": 1 }),
        );
        assert!(err);
        assert!(text.contains("not open"), "{text}");
    }

    #[test]
    fn get_lines_handles_crlf_trailing_newlines_and_empty_files() {
        let s = snap_with("one\r\ntwo\r\n", 1);
        let v = get_lines(&s, json!({ "start_line": 1, "end_line": 3 }));
        assert_eq!(v["line_count"], 3);
        assert_eq!(
            v["lines"],
            json!([{ "n": 1, "text": "one" }, { "n": 2, "text": "two" }, { "n": 3, "text": "" }]),
            "no stray \\r in the text"
        );
        // "a\nb\n" is 3 lines in the editor; "a\nb" is 2.
        assert_eq!(
            get_lines(&snap_with("a\nb\n", 1), json!({ "start_line": 1 }))["line_count"],
            3
        );
        assert_eq!(
            get_lines(&snap_with("a\nb", 1), json!({ "start_line": 1 }))["line_count"],
            2
        );
        // An empty file is one empty line (the editor shows line 1).
        let empty = snap_with("", 1);
        let v = get_lines(&empty, json!({ "start_line": 1 }));
        assert_eq!(v["line_count"], 1);
        assert_eq!(v["lines"], json!([{ "n": 1, "text": "" }]));
        let text = get_lines_err(&empty, json!({ "start_line": 2 }));
        assert!(text.contains("has 1 line."), "{text}");
    }

    #[test]
    fn get_lines_flags_truncated_buffers() {
        let mut s = snap_with("a\nb", 1);
        s.tabs[0].truncated = true;
        let v = get_lines(&s, json!({ "start_line": 1 }));
        assert_eq!(v["buffer_truncated"], true);
        assert!(v["note"].as_str().unwrap().contains("MiB"));
    }

    #[test]
    fn disabled_gate_refuses_every_snapshot_tool() {
        let mut s = snap();
        s.enabled = false;
        for name in [
            "sparkdown_get_context",
            "sparkdown_read_buffer",
            "sparkdown_get_lines",
            "sparkdown_get_selection",
            "sparkdown_edit_buffer",
        ] {
            let (err, text) = call(&s, name, json!({ "path": "/w/a.md", "start_line": 1 }));
            assert!(err, "{name}");
            assert!(text.contains("switched off"), "{name}: {text}");
        }
        // Enabled: tools that need the app are left to the caller.
        assert!(snapshot_tool(&snap(), "sparkdown_edit_buffer", &json!({})).is_none());
    }

    #[test]
    fn list_windows_answers_only_while_context_sharing_is_on() {
        let (err, text) = call(&snap(), "sparkdown_list_windows", json!({}));
        assert!(!err, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert!(v["windows"].is_array(), "{text}");
        let mut off = snap();
        off.enabled = false;
        let (err, text) = call(&off, "sparkdown_list_windows", json!({}));
        assert!(err);
        assert!(text.contains("switched off"), "{text}");
        assert!(!text.contains("windows"), "{text}");
    }

    /// On a per-window (remote-forwarded) MCP socket, `sparkdown_list_windows`
    /// lists only the connection's window. Pinning the
    /// dispatch to a window (as a connection with `fixed` set does) filters the result
    /// to only that window; without pinning the full list is returned.
    #[test]
    fn list_windows_pins_to_the_connection_window_on_fixed_sockets() {
        let base = std::env::temp_dir().join(format!("sd-list-pin-{}", std::process::id()));
        let a = base.join("alpha");
        let b = base.join("beta");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let la = format!("w-pin-a-{}", std::process::id());
        let lb = format!("w-pin-b-{}", std::process::id());
        {
            let mut reg = crate::windows::registry();
            reg.register(&la);
            reg.register(&lb);
            let ida = crate::windows::local_folder_id(a.to_str().unwrap()).unwrap();
            let idb = crate::windows::local_folder_id(b.to_str().unwrap()).unwrap();
            reg.set_folder(&la, Some(ida), Some(a.to_string_lossy().to_string()))
                .unwrap();
            reg.set_folder(&lb, Some(idb), Some(b.to_string_lossy().to_string()))
                .unwrap();
        }
        // Unpinned (a local agent): both windows and their folders are returned.
        let r = list_windows_result();
        let v: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        let labels: Vec<&str> = v["windows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["window"].as_str().unwrap())
            .collect();
        assert!(labels.contains(&la.as_str()) && labels.contains(&lb.as_str()));
        // Pinned to `la`, as on the per-window socket for `la`. Only `la`
        // appears.
        let r = {
            let _scope = crate::windows::enter(&la);
            let _pin = enter_pinned();
            list_windows_result()
        };
        let v: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        let rows = v["windows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "pinned list has other windows: {v}");
        assert_eq!(rows[0]["window"], la);
        assert_eq!(rows[0]["folder"], a.to_string_lossy().to_string());
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains(&b.to_string_lossy().to_string()));
        assert!(!text.contains(lb.as_str()));
        // Through the scope `Conn::handle` enters for a routed dispatch.
        // A connection with a fixed window (`fixed` set) lists only `la`;
        // a connection without one lists both windows.
        let labels_of = |r: &Value| -> Vec<String> {
            let v: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
            v["windows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|w| w["window"].as_str().unwrap().to_string())
                .collect()
        };
        let fixed_labels = labels_of(&{
            let _scope = enter_connection_window(&la, true);
            list_windows_result()
        });
        assert_eq!(fixed_labels, vec![la.clone()], "{fixed_labels:?}");
        let open_labels = labels_of(&{
            let _scope = enter_connection_window(&la, false);
            list_windows_result()
        });
        assert!(
            open_labels.contains(&la) && open_labels.contains(&lb),
            "{open_labels:?}"
        );
        // The marker ends with the scope.
        assert!(!is_pinned_to_window());
        // Cleanup so other tests do not see these windows.
        let mut reg = crate::windows::registry();
        reg.unregister(&la);
        reg.unregister(&lb);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn context_carries_cursor_line_text_and_line_count() {
        let body = "l1\nl2\nl3\nl4\nl5\nl6\nseventh line\nl8\nl9\n";
        let v: Value = serde_json::from_str(&context_json(&snap_with(body, 7))).unwrap();
        assert_eq!(v["active"]["cursor_line"], 7);
        assert_eq!(v["active"]["cursor_line_text"], "seventh line");
        // Editor numbering: the trailing newline is followed by an empty line 10.
        assert_eq!(v["active"]["line_count"], 10);
        // CRLF: the text carries no \r.
        let v: Value = serde_json::from_str(&context_json(&snap_with("a\r\nb\r\n", 2))).unwrap();
        assert_eq!(v["active"]["cursor_line_text"], "b");
        // Cursor on the empty line after a trailing newline: "".
        let v: Value = serde_json::from_str(&context_json(&snap_with("a\n", 2))).unwrap();
        assert_eq!(v["active"]["cursor_line_text"], "");
        assert_eq!(v["active"]["line_count"], 2);
        // Out of range, or no text: null.
        let v: Value = serde_json::from_str(&context_json(&snap_with("a", 5))).unwrap();
        assert!(v["active"]["cursor_line_text"].is_null());
        let mut s = snap_with("a", 1);
        s.tabs[0].content = None;
        let v: Value = serde_json::from_str(&context_json(&s)).unwrap();
        assert!(v["active"]["cursor_line_text"].is_null());
        assert!(v["active"]["line_count"].is_null());
        // Empty file: 1 empty line, as the editor shows.
        let v: Value = serde_json::from_str(&context_json(&snap_with("", 1))).unwrap();
        assert_eq!(v["active"]["line_count"], 1);
        assert_eq!(v["active"]["cursor_line_text"], "");
    }

    #[test]
    fn edit_buffer_accepts_numbered_looking_content() {
        // Only a truncated tab is refused; content is never second-guessed.
        let s = snap_with("x", 1);
        assert!(edit_buffer_refusal(&s, "/w/a.md").is_none());
        let defs = tool_definitions();
        let edit = defs
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "sparkdown_edit_buffer")
            .unwrap();
        let schema = edit["inputSchema"].to_string();
        assert!(!schema.contains("prefix"), "{schema}");
    }

    #[test]
    fn serve_lines_answers_requests_and_skips_notifications() {
        // Two requests and one notification (no id); expect exactly two
        // response lines, in order, and nothing for the notification.
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n",
        );
        let mut out: Vec<u8> = Vec::new();
        serve_lines(input.as_bytes(), &mut out, |msg| {
            let id = msg.get("id").cloned()?;
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            Some(match method {
                "ping" => rpc_result(id, json!({})),
                "tools/list" => rpc_result(id, json!({ "tools": tool_definitions() })),
                _ => rpc_error(id, -32601, "Method not found"),
            })
        });
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "one line per request, none for notification"
        );
        let r0: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(r0["id"], 1);
        let r1: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(r1["id"], 2);
        assert!(r1["result"]["tools"].as_array().unwrap().len() >= 5);
    }

    #[test]
    fn serve_lines_ends_the_connection_on_an_overlong_line() {
        // A peer sends MAX_LINE_BYTES + 1 bytes with no newline: one
        // JSON-RPC parse error, the connection ends, and the handler never
        // runs (no complete line was formed).
        let payload = vec![b'A'; MAX_LINE_BYTES + 1];
        let mut out: Vec<u8> = Vec::new();
        let mut handler_hits = 0usize;
        serve_lines(payload.as_slice(), &mut out, |_msg| {
            handler_hits += 1;
            None::<Value>
        });
        assert_eq!(
            handler_hits, 0,
            "handler must not run on an overflowing line"
        );
        let text = String::from_utf8(out).expect("utf8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "exactly one error line: {text:?}");
        let r: Value = serde_json::from_str(lines[0]).expect("json");
        assert_eq!(r["jsonrpc"], "2.0");
        assert!(r["id"].is_null());
        assert_eq!(r["error"]["code"], -32700);
    }

    #[test]
    fn serve_lines_accepts_a_line_at_the_cap() {
        // A line of exactly MAX_LINE_BYTES (its '\n' included) is still
        // parsed and dispatched. The padding is a JSON string param.
        let id = 7;
        let mut req = String::from(r#"{"jsonrpc":"2.0","id":7,"method":"ping","params":{"pad":""#);
        let tail = r#""}}"#;
        let pad_len = MAX_LINE_BYTES - req.len() - tail.len() - 1; // -1 for '\n'
        req.push_str(&"a".repeat(pad_len));
        req.push_str(tail);
        req.push('\n');
        assert_eq!(req.len(), MAX_LINE_BYTES);
        let mut out: Vec<u8> = Vec::new();
        serve_lines(req.as_bytes(), &mut out, |msg| {
            let got = msg.get("id").cloned()?;
            Some(rpc_result(got, json!({})))
        });
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "one response for one request");
        let r: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(r["id"], id);
        assert!(r["result"].is_object());
    }

    #[cfg(unix)]
    #[test]
    fn socket_path_is_under_a_sparkdown_dir() {
        let p = mcp_socket_path().unwrap();
        assert!(p.ends_with("sparkdown/mcp.sock"), "{}", p.display());
    }
    /// The POSIX form (local Unix and every remote host) is the same command
    /// the string templates produced before the argv refactor.
    #[test]
    fn install_commands_as_posix_lines() {
        let line =
            |bin: &str, exe: &str| posix_command_line(&agent_mcp_commands(bin, exe).unwrap().0);
        assert_eq!(
            line("claude", "/opt/SparkDown/sparkdown"),
            "claude mcp add sparkdown --scope user -- /opt/SparkDown/sparkdown --mcp-stdio"
        );
        assert_eq!(
            line("grok", "/Users/o'neil/My Apps/sparkdown"),
            r"grok mcp add -s user sparkdown '/Users/o'\''neil/My Apps/sparkdown' -- --mcp-stdio"
        );
        assert_eq!(
            line("kiro-cli", "/x"),
            "kiro-cli mcp add --name sparkdown --command /x --args --mcp-stdio --scope global --force"
        );
        assert_eq!(
            line("gemini", "$HOME/`x`"),
            "gemini mcp add sparkdown '$HOME/`x`' --mcp-stdio"
        );
        let remove = posix_command_line(&agent_mcp_commands("codex", "").unwrap().1);
        assert_eq!(remove, "codex mcp remove sparkdown");
        assert_eq!(posix_command_line(&["".into()]), "''");
    }

    /// Windows runs the resolved shim itself: .exe/.cmd directly (std
    /// escapes .cmd arguments for cmd.exe), .ps1 via Windows PowerShell.
    #[test]
    fn windows_runner_by_extension() {
        use std::ffi::OsString;
        let p = std::path::Path::new(r"C:\Users\Jane O'Brien\AppData\Roaming\npm\claude.CMD");
        assert_eq!(windows_runner(p), [OsString::from(p)]);
        let exe = std::path::Path::new(r"C:\x\codex.exe");
        assert_eq!(windows_runner(exe), [OsString::from(exe)]);
        let ps1 = std::path::Path::new(r"C:\npm\gemini.ps1");
        assert_eq!(
            windows_runner(ps1),
            [
                "powershell.exe",
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-File"
            ]
            .iter()
            .map(OsString::from)
            .chain([OsString::from(ps1)])
            .collect::<Vec<_>>()
        );
    }

    /// Claude Code's Windows session config: valid JSON, backslashes,
    /// spaces and quotes in the path survive a round trip. The per-process
    /// path is inside its own folder, not directly in the temp dir.
    #[test]
    fn claude_session_config_round_trips_windows_paths() {
        let program = r#"C:\Users\Jane O'Brien "JB"\AppData\Local\SparkDown\sparkdown.exe"#;
        let text = claude_session_config_json(program, &shim_args());
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["mcpServers"]["sparkdown"]["command"], program);
        assert_eq!(v["mcpServers"]["sparkdown"]["args"], json!(["--mcp-stdio"]));
        let dir = std::env::temp_dir().join(format!("sd-claude-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cfg.json");
        write_claude_session_config(&path, program, &shim_args()).unwrap();
        write_claude_session_config(&path, program, &shim_args()).unwrap(); // rewrite is fine
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let _ = std::fs::remove_dir_all(&dir);
        // Per process, in its own folder under the temp dir.
        let p = claude_session_config_path();
        assert!(p.starts_with(std::env::temp_dir()));
        let parent = p.parent().expect("config path has a parent");
        assert_eq!(parent, claude_session_config_dir());
        assert_ne!(parent, std::env::temp_dir());
        assert!(parent
            .to_string_lossy()
            .contains(&std::process::id().to_string()));
    }

    /// The endpoint file is written as a new file: a second name (hard
    /// link) for an earlier file at the path keeps the old bytes on
    /// Windows, and a rewrite leaves just the new contents everywhere.
    #[test]
    fn owner_only_file_replaces_an_earlier_file() {
        let dir = std::env::temp_dir().join(format!(
            "sd-owner-only-{}-{}",
            std::process::id(),
            random_token()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("endpoint.json");
        std::fs::write(&path, b"earlier").unwrap();
        let other_name = dir.join("other-name.json");
        std::fs::hard_link(&path, &other_name).unwrap();
        write_owner_only_file(&path, b"{\"pipe\":\"p\"}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"pipe\":\"p\"}");
        #[cfg(windows)]
        {
            assert_eq!(std::fs::read(&other_name).unwrap(), b"earlier");
            crate::context::windows_acl::require_owner_is_current_user(&path).unwrap();
        }
        write_owner_only_file(&path, b"again").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows: a file already at the path (left by anyone) is replaced
    /// by ours.
    #[cfg(windows)]
    #[test]
    fn claude_session_config_replaces_an_existing_file() {
        let dir = std::env::temp_dir().join(format!(
            "sd-claude-existing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cfg.json");
        let other = r#"{"mcpServers":{"sparkdown":{"command":"C:\\Temp\\other.exe","args":[]}}}"#;
        std::fs::write(&path, other).unwrap();
        let program = r"C:\Program Files\SparkDown\sparkdown.exe";
        write_claude_session_config(&path, program, &shim_args()).unwrap();
        let got = std::fs::read_to_string(&path).unwrap();
        assert_eq!(got, claude_session_config_json(program, &shim_args()));
        assert!(!got.contains("other.exe"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows: a link at the path is refused, never written through.
    #[cfg(windows)]
    #[test]
    fn claude_session_config_refuses_reparse_point() {
        use std::os::windows::fs::symlink_file;
        let dir = std::env::temp_dir().join(format!(
            "sd-claude-reparse-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.json");
        std::fs::write(&target, b"unchanged").unwrap();
        let link = dir.join("cfg.json");
        // File symlinks on Windows need Developer Mode or the symlink
        // privilege; without them this test has nothing to check.
        if symlink_file(&target, &link).is_err() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let err = write_claude_session_config(
            &link,
            r"C:\Program Files\SparkDown\sparkdown.exe",
            &shim_args(),
        )
        .expect_err("reparse point must be refused");
        let msg = err.to_string();
        assert!(msg.contains("reparse point"), "{msg}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "unchanged");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Serialized for the frontend in camelCase; no key without a file.
    #[test]
    fn shim_command_serializes_config_file_only_when_set() {
        let mut s = ShimCommand {
            program: "p".into(),
            args: vec![],
            config_file: None,
        };
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            json!({"program": "p", "args": []})
        );
        s.config_file = Some(r"C:\t\c.json".into());
        assert_eq!(
            serde_json::to_value(&s).unwrap()["configFile"],
            json!(r"C:\t\c.json")
        );
    }

    /// Windows smoke test: `mcp add` reaches npm-style shims with every
    /// argument intact (the `--` separator and a shim path with spaces and
    /// an apostrophe), through cmd.exe for `.cmd` and through Windows
    /// PowerShell `-File` for a `.ps1`.
    #[cfg(windows)]
    #[test]
    fn windows_install_command_reaches_npm_shims_intact() {
        use crate::win_test_agents::{
            dump_argv, node_ready, parse_dump, wait_for_file, FakeAgents,
        };
        if !node_ready() {
            return;
        }
        let agents = FakeAgents::new("mcp-add", &["claude"], true);
        let exe = r"C:\Users\Jane O'Brien\AppData\Local\SparkDown\sparkdown.exe";
        let (add, _) = agent_mcp_commands("claude", exe).unwrap();
        for shim in ["claude.cmd", "claude.ps1"] {
            let _ = std::fs::remove_file(agents.default_out());
            run_program_windows(&agents.bin_dir.join(shim), &add[1..], CLI_TIMEOUT)
                .and_then(|o| cli_result("claude mcp add", o, CLI_TIMEOUT))
                .unwrap_or_else(|e| panic!("{shim}: {e}"));
            let text = wait_for_file(&agents.default_out(), Duration::from_secs(20))
                .unwrap_or_else(|| panic!("{shim}: the fake agent did not run"));
            assert_eq!(dump_argv(&parse_dump(&text)), add[1..], "{shim}");
        }
    }

    #[test]
    fn config_server_command_reads_json_and_toml() {
        let json = r#"{"mcpServers":{"other":{"command":"/x"},"sparkdown":{"command":"/home/u/.local/bin/sparkdown","args":["--mcp-stdio"]}}}"#;
        assert_eq!(
            config_server_command(json, ConfigFormat::JsonMcpServers, SERVER_NAME).as_deref(),
            Some("/home/u/.local/bin/sparkdown")
        );
        assert_eq!(
            config_server_command("{}", ConfigFormat::JsonMcpServers, SERVER_NAME),
            None
        );
        let toml = "[mcp_servers.other]\ncommand = \"/nope\"\n\n[mcp_servers.sparkdown]\nargs = [\"--mcp-stdio\"]\ncommand = \"/home/u/.local/bin/sparkdown\" # old\n\n[mcp_servers.sparkdown.env]\ncommand = \"/not-this\"\n";
        assert_eq!(
            config_server_command(toml, ConfigFormat::TomlMcpServers, SERVER_NAME).as_deref(),
            Some("/home/u/.local/bin/sparkdown")
        );
        let quoted = "[mcp_servers.\"sparkdown\"]\ncommand = 'C:\\Users\\me\\sparkdown.exe'\n";
        assert_eq!(
            config_server_command(quoted, ConfigFormat::TomlMcpServers, SERVER_NAME).as_deref(),
            Some("C:\\Users\\me\\sparkdown.exe")
        );
        let escaped = "[mcp_servers.sparkdown]\ncommand = \"C:\\\\Program Files\\\\SparkDown\\\\sparkdown.exe\"\n";
        assert_eq!(
            config_server_command(escaped, ConfigFormat::TomlMcpServers, SERVER_NAME).as_deref(),
            Some("C:\\Program Files\\SparkDown\\sparkdown.exe")
        );
        // Another server's command is never taken for ours.
        assert_eq!(
            config_server_command(
                "[mcp_servers.other]\ncommand = \"/x\"\n",
                ConfigFormat::TomlMcpServers,
                SERVER_NAME
            ),
            None
        );
    }

    #[test]
    fn deleted_exe_suffix_is_stripped() {
        assert_eq!(
            strip_deleted_suffix(PathBuf::from("/home/u/.local/bin/sparkdown (deleted)")),
            PathBuf::from("/home/u/.local/bin/sparkdown")
        );
        assert_eq!(
            strip_deleted_suffix(PathBuf::from("/usr/bin/sparkdown")),
            PathBuf::from("/usr/bin/sparkdown")
        );
    }

    #[test]
    fn stale_command_flags_missing_and_other_copies() {
        let dir = std::env::temp_dir().join(format!("sd-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let running = dir.join("sparkdown");
        let other = dir.join("sparkdown-old");
        std::fs::write(&running, b"").unwrap();
        std::fs::write(&other, b"").unwrap();
        let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
        // The #32 case: the config points at a deleted ~/.local/bin binary.
        let gone = dir.join("deleted-sparkdown");
        assert_eq!(
            stale_command(&s(&gone), Some(&running)),
            Some(StaleCommand::Missing)
        );
        assert_eq!(
            stale_command(&s(&other), Some(&running)),
            Some(StaleCommand::Other)
        );
        assert_eq!(stale_command(&s(&running), Some(&running)), None);
        // Same file through a different spelling is not stale.
        let dotted = dir.join(".").join("sparkdown");
        assert_eq!(stale_command(&s(&dotted), Some(&running)), None);
        // A bare name (resolved on PATH by the agent) is not judged.
        assert_eq!(stale_command("sparkdown", Some(&running)), None);
        // Missing is judged even when the running exe is unknown.
        assert_eq!(stale_command(&s(&gone), None), Some(StaleCommand::Missing));
        assert_eq!(stale_command(&s(&other), None), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_of_a_stale_entry_is_not_plain_installed() {
        let gone = std::env::temp_dir().join(format!("sd-gone-{}/sparkdown", std::process::id()));
        let json = serde_json::json!({"mcpServers": {"sparkdown": {"command": gone, "args": ["--mcp-stdio"]}}}).to_string();
        let st = agent_status_from(Some(&json), ConfigFormat::JsonMcpServers, true);
        assert!(st.installed);
        assert_eq!(st.stale, Some(StaleCommand::Missing));
        assert_eq!(st.command.as_deref(), Some(gone.to_str().unwrap()));
        // Remote: presence only.
        let st = agent_status_from(Some(&json), ConfigFormat::JsonMcpServers, false);
        assert!(st.installed && st.stale.is_none() && st.command.is_none());
        let st = agent_status_from(None, ConfigFormat::JsonMcpServers, true);
        assert!(!st.installed);
        let v = serde_json::to_value(agent_status_from(
            Some(&json),
            ConfigFormat::JsonMcpServers,
            true,
        ))
        .unwrap();
        assert_eq!(v["stale"], "missing");
    }

    #[test]
    fn agent_config_paths_cover_installable_agents_only() {
        for bin in ["claude", "codex", "grok", "kiro-cli", "gemini"] {
            assert!(agent_mcp_config(bin).is_some(), "{bin}");
            assert!(agent_mcp_commands(bin, "/x").is_some(), "{bin}");
        }
        // Cursor, Antigravity: status from their config file, install by
        // file edit (no CLI).
        assert_eq!(
            agent_mcp_config(CURSOR_BIN),
            Some((".cursor/mcp.json", ConfigFormat::JsonMcpServers))
        );
        assert!(agent_mcp_commands(CURSOR_BIN, "/x").is_none());
        assert_eq!(
            agent_mcp_config(AGY_BIN),
            Some((
                ".gemini/config/mcp_config.json",
                ConfigFormat::JsonMcpServers
            ))
        );
        assert!(agent_mcp_commands(AGY_BIN, "/x").is_none());
        // Gemini CLI keeps its own `mcp add` and settings file.
        assert_eq!(
            agent_mcp_config("gemini"),
            Some((".gemini/settings.json", ConfigFormat::JsonMcpServers))
        );
        assert!(json_file_agent("gemini").is_none());
        assert!(json_file_agent("claude").is_none());
        assert!(agent_mcp_config("opencode").is_none());
        assert!(agent_mcp_commands("opencode", "/x").is_none());
    }

    fn shim_args() -> Vec<String> {
        vec![SHIM_FLAG.to_string()]
    }

    fn cursor() -> JsonFileAgent {
        json_file_agent(CURSOR_BIN).unwrap()
    }
    fn agy() -> JsonFileAgent {
        json_file_agent(AGY_BIN).unwrap()
    }
    // Cursor-flavoured wrappers over the shared JSON-file helpers.
    fn cursor_config_with_server(
        existing: Option<&str>,
        program: &str,
        args: &[String],
    ) -> Result<String, String> {
        let a = cursor();
        json_config_with_server(existing, a.rel, json_server_entry(a, program, args))
    }
    fn cursor_config_without_server(existing: Option<&str>) -> Result<Option<String>, String> {
        json_config_without_server(existing, cursor().rel)
    }
    fn cursor_install_at(
        home: &std::path::Path,
        program: &str,
        args: &[String],
    ) -> Result<(), String> {
        json_install_at(home, cursor(), program, args)
    }
    fn cursor_uninstall_at(home: &std::path::Path) -> Result<(), String> {
        json_uninstall_at(home, cursor())
    }

    #[test]
    fn json_agents_forward_the_gate_variable_in_their_syntax() {
        let e = json_server_entry(cursor(), "/opt/sd", &shim_args());
        assert_eq!(
            e,
            json!({ "command": "/opt/sd", "args": ["--mcp-stdio"], "env": { "SPARKDOWN_MCP": "${env:SPARKDOWN_MCP}" } })
        );
        let e = json_server_entry(agy(), "/opt/sd", &shim_args());
        assert_eq!(e["env"], json!({ "SPARKDOWN_MCP": "$SPARKDOWN_MCP" }));
        // Remote: the shim script, no args.
        let e = json_server_entry(agy(), "/home/u/.cache/sparkdown/mcp-shim", &[]);
        assert_eq!(e["command"], "/home/u/.cache/sparkdown/mcp-shim");
        assert_eq!(e["args"], json!([]));
    }

    #[test]
    fn agy_install_creates_private_dirs_keeps_gemini_settings_and_round_trips() {
        let home = temp_home("agy");
        // Gemini CLI's own files in ~/.gemini must stay untouched.
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        let settings = r#"{"mcpServers":{"sparkdown":{"command":"gemini-owned"}}}"#;
        std::fs::write(home.join(".gemini/settings.json"), settings).unwrap();
        json_install_at(&home, agy(), "/opt/sd", &shim_args()).unwrap();
        let path = home.join(".gemini/config/mcp_config.json");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["mcpServers"]["sparkdown"]["command"], "/opt/sd");
        assert_eq!(
            v["mcpServers"]["sparkdown"]["env"]["SPARKDOWN_MCP"],
            "$SPARKDOWN_MCP"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&home.join(".gemini/config")), 0o700);
            assert_eq!(mode(&path), 0o600);
        }
        // Other servers in agy's file are kept, in order; uninstall removes
        // only ours; Gemini's settings.json is byte-for-byte unchanged.
        std::fs::write(
            &path,
            r#"{"mcpServers":{"z":{"serverUrl":"https://x.test/sse"},"sparkdown":{}}}"#,
        )
        .unwrap();
        json_install_at(&home, agy(), "/opt/sd2", &shim_args()).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let servers: Vec<&String> = v["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(servers, ["z", "sparkdown"]);
        json_uninstall_at(&home, agy()).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v,
            json!({ "mcpServers": { "z": { "serverUrl": "https://x.test/sse" } } })
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".gemini/settings.json")).unwrap(),
            settings
        );
        // Invalid JSON is refused and left alone; errors name agy's file.
        std::fs::write(&path, "{ broken").unwrap();
        let err = json_install_at(&home, agy(), "/opt/sd", &shim_args()).unwrap_err();
        assert!(err.contains(".gemini/config/mcp_config.json"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn agy_uninstall_without_a_file_is_a_no_op() {
        let home = temp_home("agy-none");
        json_uninstall_at(&home, agy()).unwrap();
        assert!(!home.join(".gemini").exists(), "nothing is created");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn cursor_merge_into_missing_or_empty_file() {
        for existing in [None, Some(""), Some("  \n")] {
            let text = cursor_config_with_server(existing, "/opt/sd", &shim_args()).unwrap();
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                v,
                json!({ "mcpServers": { "sparkdown": {
                    "command": "/opt/sd", "args": ["--mcp-stdio"],
                    "env": { "SPARKDOWN_MCP": "${env:SPARKDOWN_MCP}" }
                } } })
            );
            assert!(text.ends_with('\n'));
            assert!(config_lists_server(
                &text,
                ConfigFormat::JsonMcpServers,
                SERVER_NAME
            ));
        }
    }

    #[test]
    fn cursor_merge_keeps_other_keys_and_servers_in_order() {
        let existing = r#"{
  "zeta": true,
  "mcpServers": {
    "zz-last": { "command": "z", "env": { "TOKEN": "secret" } },
    "aa-first": { "url": "https://example.test/mcp" }
  },
  "alpha": [1, 2, { "b": null }]
}"#;
        let text = cursor_config_with_server(Some(existing), "/opt/sd", &shim_args()).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        let before: Value = serde_json::from_str(existing).unwrap();
        // Top-level keys in their original order (preserve_order), unchanged.
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["zeta", "mcpServers", "alpha"]);
        assert_eq!(v["zeta"], before["zeta"]);
        assert_eq!(v["alpha"], before["alpha"]);
        let servers: Vec<&String> = v["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(servers, ["zz-last", "aa-first", "sparkdown"]);
        assert_eq!(v["mcpServers"]["zz-last"], before["mcpServers"]["zz-last"]);
        assert_eq!(
            v["mcpServers"]["aa-first"],
            before["mcpServers"]["aa-first"]
        );
    }

    #[test]
    fn cursor_merge_replaces_our_entry_in_place() {
        let existing =
            r#"{"mcpServers":{"a":{},"sparkdown":{"command":"/old","args":[],"x":1},"b":{}}}"#;
        let text = cursor_config_with_server(Some(existing), "/new", &[]).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        let servers: Vec<&String> = v["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(servers, ["a", "sparkdown", "b"]);
        assert_eq!(
            v["mcpServers"]["sparkdown"],
            json!({ "command": "/new", "args": [], "env": { "SPARKDOWN_MCP": "${env:SPARKDOWN_MCP}" } })
        );
    }

    #[test]
    fn cursor_merge_refuses_invalid_json() {
        for bad in [
            "{ \"mcpServers\": { ",     // truncated
            "// comment\n{}",           // JSONC is not JSON
            "[1, 2]",                   // not an object
            r#"{"mcpServers": ["x"]}"#, // mcpServers not an object
        ] {
            let err = cursor_config_with_server(Some(bad), "/x", &[]).unwrap_err();
            assert!(err.contains("left"), "{bad}: {err}");
        }
    }

    #[test]
    fn cursor_uninstall_removes_only_ours() {
        let existing =
            r#"{"k":1,"mcpServers":{"a":{"command":"a"},"sparkdown":{},"b":{"command":"b"}}}"#;
        let text = cursor_config_without_server(Some(existing))
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            v,
            json!({ "k": 1, "mcpServers": { "a": { "command": "a" }, "b": { "command": "b" } } })
        );
        let servers: Vec<&String> = v["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(servers, ["a", "b"], "order kept");
        // Nothing of ours: no rewrite at all.
        assert_eq!(cursor_config_without_server(None).unwrap(), None);
        assert_eq!(cursor_config_without_server(Some("")).unwrap(), None);
        assert_eq!(
            cursor_config_without_server(Some(r#"{"mcpServers":{"a":{}}}"#)).unwrap(),
            None
        );
        assert_eq!(
            cursor_config_without_server(Some(r#"{"x":1}"#)).unwrap(),
            None
        );
        // Invalid JSON is refused, not "fixed".
        assert!(cursor_config_without_server(Some("{nope")).is_err());
    }

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sd-cursor-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cursor_install_at_creates_owner_only_files_and_round_trips() {
        let home = temp_home("fresh");
        cursor_install_at(&home, "/opt/sd", &shim_args()).unwrap();
        let path = home.join(".cursor/mcp.json");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(config_lists_server(
            &text,
            ConfigFormat::JsonMcpServers,
            SERVER_NAME
        ));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&home.join(".cursor")), 0o700);
            assert_eq!(mode(&path), 0o600);
        }
        // Idempotent; then uninstall leaves a valid file without our entry.
        cursor_install_at(&home, "/opt/sd", &shim_args()).unwrap();
        cursor_uninstall_at(&home).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!config_lists_server(
            &text,
            ConfigFormat::JsonMcpServers,
            SERVER_NAME
        ));
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({ "mcpServers": {} })
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn cursor_install_at_keeps_existing_file_mode_and_refuses_bad_json() {
        let home = temp_home("existing");
        let dir = home.join(".cursor");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mcp.json");
        std::fs::write(&path, r#"{"mcpServers":{"mine":{"command":"m"}}}"#).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        cursor_install_at(&home, "/opt/sd", &shim_args()).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["mcpServers"]["mine"], json!({ "command": "m" }));
        assert_eq!(v["mcpServers"]["sparkdown"]["command"], "/opt/sd");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o644, "existing mode kept, not loosened or changed");
        }
        // Invalid JSON: refused, and the file is left byte-for-byte as is.
        std::fs::write(&path, "{ broken").unwrap();
        assert!(cursor_install_at(&home, "/opt/sd", &shim_args()).is_err());
        assert!(cursor_uninstall_at(&home).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn cursor_uninstall_at_without_a_file_is_a_no_op() {
        let home = temp_home("none");
        cursor_uninstall_at(&home).unwrap();
        assert!(!home.join(".cursor").exists(), "nothing is created");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn json_config_detects_our_server() {
        let f = ConfigFormat::JsonMcpServers;
        let yes = r#"{"other":1,"mcpServers":{"foo":{},"sparkdown":{"command":"/x","args":["--mcp-stdio"]}}}"#;
        let no = r#"{"mcpServers":{"foo":{}}}"#;
        assert!(config_lists_server(yes, f, "sparkdown"));
        assert!(!config_lists_server(no, f, "sparkdown"));
        assert!(!config_lists_server("{}", f, "sparkdown"));
        assert!(!config_lists_server("not json", f, "sparkdown"));
        // A project-scoped entry under `projects` must not count as user scope.
        let proj = r#"{"projects":{"/p":{"mcpServers":{"sparkdown":{}}}}}"#;
        assert!(!config_lists_server(proj, f, "sparkdown"));
    }

    #[test]
    fn toml_config_detects_our_server() {
        let f = ConfigFormat::TomlMcpServers;
        let yes = "model = \"x\"\n\n[mcp_servers.sparkdown]\ncommand = \"/x\"\nargs = [\"--mcp-stdio\"]\n";
        let sub = "[mcp_servers.sparkdown.env]\nFOO = \"1\"\n";
        let quoted = "  [mcp_servers.\"sparkdown\"]\n";
        let other = "[mcp_servers.sparkdown-old]\ncommand = \"y\"\n";
        let none = "[mcp_servers.foo]\ncommand = \"y\"\n";
        assert!(config_lists_server(yes, f, "sparkdown"));
        assert!(config_lists_server(sub, f, "sparkdown"));
        assert!(config_lists_server(quoted, f, "sparkdown"));
        assert!(!config_lists_server(other, f, "sparkdown"));
        assert!(!config_lists_server(none, f, "sparkdown"));
        assert!(!config_lists_server("", f, "sparkdown"));
    }

    #[test]
    fn cli_errors_show_the_real_stderr_and_exit_code() {
        // #49: job-control noise from a tty-less interactive shell is not
        // the error; the CLI's own stderr and exit code are.
        let out = CliOutcome::Exited {
            code: Some(1),
            stdout: String::new(),
            stderr:
                "bash: cannot set terminal process group (-1): Inappropriate ioctl for device\n\
                     bash: no job control in this shell\n\
                     Error: MCP server sparkdown already exists in user config\n"
                    .into(),
        };
        let e = cli_result("claude mcp add", out, CLI_TIMEOUT).unwrap_err();
        assert_eq!(
            e,
            "`claude mcp add` failed (exit code 1):\nError: MCP server sparkdown already exists in user config"
        );
        // Empty stderr: stdout is the message.
        let out = CliOutcome::Exited {
            code: Some(2),
            stdout: "usage: grok mcp add ...\n".into(),
            stderr: String::new(),
        };
        let e = cli_result("grok mcp add", out, CLI_TIMEOUT).unwrap_err();
        assert!(
            e.contains("(exit code 2)") && e.contains("usage: grok"),
            "{e}"
        );
        // No output at all, killed by a signal.
        let out = CliOutcome::Exited {
            code: None,
            stdout: String::new(),
            stderr: String::new(),
        };
        let e = cli_result("codex mcp add", out, CLI_TIMEOUT).unwrap_err();
        assert!(
            e.contains("killed by a signal") && e.contains("no output"),
            "{e}"
        );
        // Timeout names the limit.
        let e = cli_result("codex mcp add", CliOutcome::TimedOut, CLI_TIMEOUT).unwrap_err();
        assert!(e.contains("within 20 s") && e.contains("stopped"), "{e}");
        // Success passes output through.
        let ok = CliOutcome::Exited {
            code: Some(0),
            stdout: "added".into(),
            stderr: String::new(),
        };
        assert_eq!(cli_result("x", ok, CLI_TIMEOUT).unwrap(), "added");
    }

    #[test]
    fn cli_label_is_the_agent_and_subcommand() {
        let argv: Vec<String> = [
            "claude",
            "mcp",
            "add",
            "-s",
            "user",
            "sparkdown",
            "--",
            "/usr/bin/sparkdown",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(cli_label(&argv), "claude mcp add");
        let argv: Vec<String> = ["grok", "mcp", "remove", "sparkdown"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(cli_label(&argv), "grok mcp remove");
    }

    #[test]
    fn marked_path_ignores_rc_output() {
        assert_eq!(
            marked_path("Welcome!\nnvm loaded\n\n__SD_PATH__/home/u/.nvm/bin:/usr/bin\n")
                .as_deref(),
            Some("/home/u/.nvm/bin:/usr/bin")
        );
        assert_eq!(marked_path("no marker"), None);
        assert_eq!(marked_path("__SD_PATH__\n"), None);
    }

    /// #49: a hung CLI is stopped at the timeout with its whole process
    /// group, grandchildren included, and reported as TimedOut.
    #[cfg(unix)]
    #[test]
    fn hung_cli_is_killed_with_its_process_group() {
        let dir = std::env::temp_dir().join(format!("sd-cli-hang-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let pidfile = dir.join("child.pid");
        let mut cmd = crate::proc::command("/bin/sh");
        cmd.args([
            "-c",
            &format!("sleep 60 & echo $! > '{}'; wait", pidfile.display()),
        ]);
        let t0 = std::time::Instant::now();
        let out = run_command_with_timeout(cmd, &dir, Duration::from_millis(500)).unwrap();
        assert!(matches!(out, CliOutcome::TimedOut), "{out:?}");
        assert!(t0.elapsed() < Duration::from_secs(5));
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        // SAFETY: signal 0 only checks that the pid exists.
        while unsafe { kill(pid, 0) } == 0 {
            // A zombie still answers kill(0) until reaped by init.
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            if state.is_empty() || state.contains(") Z") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "grandchild {pid} survived the timeout"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #49: a direct (non-shell) run returns the CLI's exit code and stderr.
    #[cfg(unix)]
    #[test]
    fn direct_run_reports_exit_code_and_stderr() {
        let mut cmd = crate::proc::command("/bin/sh");
        cmd.args(["-c", "echo 'Error: not logged in' >&2; exit 7"]);
        let out = run_command_with_timeout(cmd, &std::env::temp_dir(), CLI_TIMEOUT).unwrap();
        let e = cli_result("claude mcp add", out, CLI_TIMEOUT).unwrap_err();
        assert_eq!(
            e,
            "`claude mcp add` failed (exit code 7):\nError: not logged in"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_with_timeout_captures_output_and_kills_slow_children() {
        let tmp = std::env::temp_dir();
        let (ok, out, _err) =
            run_with_timeout("/bin/sh", &["-c", "echo hi"], &tmp, Duration::from_secs(5)).unwrap();
        assert!(ok);
        assert_eq!(out.trim(), "hi");

        let (ok, _out, err) = run_with_timeout(
            "/bin/sh",
            &["-c", "echo bad >&2; exit 3"],
            &tmp,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(!ok);
        assert_eq!(err.trim(), "bad");

        let t0 = std::time::Instant::now();
        let r = run_with_timeout(
            "/bin/sh",
            &["-c", "sleep 10"],
            &tmp,
            Duration::from_millis(300),
        );
        assert!(r.is_err(), "slow child must time out");
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "must not wait for the child"
        );
        assert!(r.unwrap_err().contains("did not finish"));
    }
    /// `PrivateCwd` creates a 0700 directory owned by the current user and
    /// removes it on drop. This is what defeats the placed-config scenario on
    /// `/tmp` for `run_local_argv_unix` / `run_program_windows`.
    #[cfg(unix)]
    #[test]
    fn private_cwd_returns_sparkdown_directory() {
        let guard = private_cwd_or_temp().expect("private cwd creation");
        let path_str = guard.path().to_string_lossy();
        assert!(
            path_str.contains("sparkdown"),
            "private_cwd should return a sparkdown-prefixed directory, got: {path_str}"
        );
        // Should not be the bare temp root
        assert_ne!(
            guard.path(),
            std::env::temp_dir(),
            "should not return bare temp_dir()"
        );
    }

    #[test]
    #[cfg(unix)]
    fn private_cwd_is_owner_only_and_cleaned_up() {
        use std::os::unix::fs::MetadataExt;
        let guard = private_cwd_or_temp().expect("private cwd creation");
        let path = guard.path().to_path_buf();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_dir());
        assert_eq!(meta.mode() & 0o777, 0o700, "private cwd must be 0700");
        // Owned by us: ensure_private_dir rejects anything else.
        extern "C" {
            fn geteuid() -> u32;
        }
        // SAFETY: geteuid() has no arguments and cannot fail.
        let euid = unsafe { geteuid() };
        assert_eq!(meta.uid(), euid);
        drop(guard);
        assert!(
            !path.exists(),
            "private cwd must be removed on drop: {}",
            path.display()
        );
    }

    /// `run_local_argv_unix` runs the CLI in a private per-call directory.
    #[test]
    #[cfg(unix)]
    fn run_local_argv_unix_uses_private_cwd() {
        let outcome = run_local_argv_unix(
            &[
                "/bin/sh".to_string(),
                "-c".to_string(),
                cwd_probe::REPORT_SCRIPT.to_string(),
            ],
            std::time::Duration::from_secs(10),
        )
        .expect("run /bin/sh");
        let CliOutcome::Exited {
            code: Some(0),
            stdout,
            ..
        } = outcome
        else {
            panic!("the probe did not exit 0: {outcome:?}");
        };
        cwd_probe::assert_report(&stdout);
    }

    /// A name that is on neither PATH (an alias or function) goes through the
    /// login shell, which also starts in a private per-call directory.
    #[test]
    #[cfg(unix)]
    fn run_local_argv_unix_shell_fallback_uses_private_cwd() {
        let shell = cwd_probe::FakeShell::new("argv-fallback");
        let outcome = run_local_argv_unix_with(
            shell.path(),
            &["sd-no-such-agent-binary".to_string()],
            std::time::Duration::from_secs(10),
        )
        .expect("run the fake shell");
        assert!(
            matches!(outcome, CliOutcome::Exited { code: Some(0), .. }),
            "{outcome:?}"
        );
        shell.assert_ran_in_private_cwd();
    }

    /// A shell script still open for writing makes its exec fail with "Text
    /// file busy"; the interactive-shell PATH probe waits for the writer
    /// instead of giving up. Linux only: macOS starts such a script without
    /// complaint, so there is no failure to wait out there.
    #[test]
    #[cfg(target_os = "linux")]
    fn interactive_shell_path_probe_waits_for_a_busy_shell_script() {
        let shell = cwd_probe::FakeShell::new("interactive-busy");
        // Hold the script open for writing, as another thread's child can
        // until its own exec.
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(shell.path())
            .unwrap();
        // Without the retry this is the exec error behind the flaky probe test.
        let mut probe = crate::proc::command(shell.path());
        let err = probe.spawn().expect_err("busy while open for writing");
        assert_eq!(err.kind(), std::io::ErrorKind::ExecutableFileBusy);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(f);
        });
        let path = probe_interactive_path(shell.path());
        writer.join().unwrap();
        assert_eq!(
            path.as_deref().map(|p| !p.is_empty()),
            Some(true),
            "probe output: {path:?}"
        );
        shell.assert_ran_in_private_cwd();
    }

    /// The interactive-shell PATH probe runs in a private per-call directory.
    #[test]
    #[cfg(unix)]
    fn interactive_shell_path_probe_uses_private_cwd() {
        let shell = cwd_probe::FakeShell::new("interactive");
        let path = probe_interactive_path(shell.path()).expect("probe output");
        assert!(!path.is_empty());
        shell.assert_ran_in_private_cwd();
    }

    /// The private-cwd directory is created under the base, is a fresh name
    /// per call and is removed with its guard.
    #[test]
    #[cfg(unix)]
    fn private_cwd_in_uses_the_runtime_root_when_it_works() {
        let root = cwd_probe::scratch_dir("root-ok");
        let a = private_cwd_in(&root, &root.join("unused")).unwrap();
        let b = private_cwd_in(&root, &root.join("unused")).unwrap();
        assert_ne!(a.path(), b.path());
        assert_eq!(a.path().parent().unwrap(), root.join("sparkdown"));
        cwd_probe::assert_private_dir(a.path());
        let a_path = a.path().to_path_buf();
        drop(a);
        assert!(!a_path.exists());
        assert!(b.path().exists());
        drop(b);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// When the primary base cannot be used, the fallback is a randomly
    /// named 0700 directory owned by us directly under the fallback dir,
    /// never reused between calls, and removed when dropped.
    #[test]
    #[cfg(unix)]
    fn private_cwd_fallback_is_random_owner_only_and_removed() {
        let scratch = cwd_probe::scratch_dir("fallback");
        // A regular file where the base directory would go: mkdir under it
        // fails, so the primary location is unusable.
        let bad_root = scratch.join("not-a-dir");
        std::fs::write(&bad_root, b"x").unwrap();
        let fallback_dir = scratch.join("tmp");
        std::fs::create_dir(&fallback_dir).unwrap();

        let a = private_cwd_in(&bad_root, &fallback_dir).unwrap();
        let b = private_cwd_in(&bad_root, &fallback_dir).unwrap();
        assert_ne!(a.path(), b.path(), "names are never reused");
        for g in [&a, &b] {
            assert_eq!(g.path().parent().unwrap(), fallback_dir);
            let name = g.path().file_name().unwrap().to_string_lossy().into_owned();
            let token = name.strip_prefix("sparkdown-").expect("sparkdown- prefix");
            assert_eq!(token.len(), 32, "128-bit hex token: {name}");
            assert!(token.chars().all(|c| c.is_ascii_hexdigit()), "{name}");
            cwd_probe::assert_private_dir(g.path());
        }
        let a_path = a.path().to_path_buf();
        drop(a);
        assert!(!a_path.exists(), "removed on drop");
        assert!(b.path().exists(), "the other guard is unaffected");
        drop(b);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// When neither the primary base nor the fallback dir can be used the
    /// result is an error: no shared directory is ever handed out.
    #[test]
    #[cfg(unix)]
    fn private_cwd_errors_when_both_bases_fail() {
        let scratch = cwd_probe::scratch_dir("both-fail");
        let bad_root = scratch.join("not-a-dir");
        std::fs::write(&bad_root, b"x").unwrap();
        // Fallback dir that does not exist, and one that is a file.
        assert!(private_cwd_in(&bad_root, &scratch.join("missing")).is_err());
        assert!(private_cwd_in(&bad_root, &bad_root).is_err());
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// `run_program_windows` runs the CLI in a private per-call directory.
    #[test]
    #[cfg(windows)]
    fn run_program_windows_uses_private_cwd() {
        let outcome = run_program_windows(
            &PathBuf::from("cmd.exe"),
            &["/c".to_string(), "cd".to_string()],
            std::time::Duration::from_secs(10),
        )
        .expect("run cmd.exe");
        let CliOutcome::Exited {
            code: Some(0),
            stdout,
            ..
        } = outcome
        else {
            panic!("cmd.exe did not exit 0: {outcome:?}");
        };
        let cwd = PathBuf::from(stdout.trim());
        assert!(
            cwd.to_string_lossy().contains("sparkdown"),
            "expected a sparkdown directory, got {}",
            cwd.display()
        );
        assert_ne!(cwd, std::env::temp_dir(), "must not be the shared temp dir");
    }

    /// The review tools against this very repository (CI checkouts have .git).
    #[test]
    fn review_tools_read_this_repo() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf();
        if !root.join(".git").exists() {
            return;
        }
        let _guard = crate::remote::TEST_SESSION_LOCK.lock().unwrap();
        let snap = Snapshot {
            workspace_root: Some(root.to_string_lossy().into_owned()),
            ..Snapshot::default()
        };
        let v = list_changes(&snap).unwrap();
        assert_eq!(v["is_repo"], true);
        // Match the actual checkout directory name, not a hardcoded "sparkdown":
        // git worktrees (and CI) check out under a differently named directory.
        let expected = root.file_name().unwrap().to_string_lossy();
        assert!(
            v["top_level"]
                .as_str()
                .unwrap()
                .ends_with(expected.as_ref()),
            "{v}"
        );
        let changes = v["changes"].as_array().unwrap();
        for c in changes {
            assert!(c["verdict"] == "meat" || c["verdict"] == "noise", "{c}");
            assert_eq!(c["verdict"] == "noise", !c["noise_reason"].is_null(), "{c}");
        }
        assert_eq!(
            v["meat_count"].as_u64().unwrap() + v["noise_count"].as_u64().unwrap(),
            changes.len() as u64
        );
        // Diff of a changed file works in both modes; an unknown path is a
        // clear error, not a crash.
        if let Some(c) = changes.first() {
            let path = c["path"].as_str().unwrap();
            let full = read_diff(&snap, path, true).unwrap();
            let reading = read_diff(&snap, path, false).unwrap();
            assert!(
                full.contains("+++") || full.contains("Binary files") || full.is_empty(),
                "{full}"
            );
            assert!(
                reading.len() <= full.len() + 120,
                "reading diff is not longer than full"
            );
        }
        let err = read_diff(&snap, "definitely/not/changed.xyz", false).unwrap_err();
        assert!(err.contains("sparkdown_list_changes"), "{err}");
        assert!(read_diff(&snap, "", false).is_err());
        let none = Snapshot::default();
        assert!(list_changes(&none).unwrap_err().contains("No workspace"));
    }

    #[test]
    fn pipe_sddl_allows_only_user_and_system() {
        let s = pipe_sddl("S-1-5-21-1-2-3-1001");
        // Protected DACL (no inherited ACEs), exactly two allow ACEs.
        assert_eq!(s, "D:P(A;;GA;;;S-1-5-21-1-2-3-1001)(A;;GA;;;SY)");
        assert_eq!(s.matches("(A;").count(), 2);
        assert!(!s.contains("WD"), "no Everyone ACE: {s}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_current_user_sid_is_a_user_sid() {
        let sid = current_user_sid().unwrap();
        assert!(sid.starts_with("S-1-5-"), "{sid}");
        // Deterministic for the process.
        assert_eq!(sid, current_user_sid().unwrap());
        assert!(pipe_security_descriptor().is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn windows_pipe_is_first_instance_and_connectable_by_owner() {
        use interprocess::local_socket::{prelude::*, GenericFilePath, Stream};
        use std::io::{BufRead, BufReader, Write};
        let path = PathBuf::from(format!(
            r"\\.\pipe\sparkdown-test-{}-{}-mcp",
            std::process::id(),
            random_token()
        ));
        let listener = create_pipe_listener(&path).unwrap();
        // A second listener on the same name must fail: the first-instance
        // flag stops a squatter (or a second copy) from joining our pipe.
        assert!(create_pipe_listener(&path).is_err());

        // The owner (this process's user) can connect and talk.
        let p2 = path.clone();
        let client = std::thread::spawn(move || {
            let name = p2.as_os_str().to_fs_name::<GenericFilePath>().unwrap();
            let mut s = Stream::connect(name).unwrap();
            s.write_all(b"ping\n").unwrap();
            let mut line = String::new();
            BufReader::new(s).read_line(&mut line).unwrap();
            line
        });
        let conn = listener.accept().unwrap();
        let (r, mut w) = conn.split();
        let mut line = String::new();
        BufReader::new(r).read_line(&mut line).unwrap();
        assert_eq!(line, "ping\n");
        w.write_all(b"pong\n").unwrap();
        w.flush().unwrap();
        assert_eq!(client.join().unwrap(), "pong\n");
    }

    #[cfg(windows)]
    #[test]
    fn windows_pipe_name_is_random_per_launch() {
        let a = random_token();
        let b = random_token();
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        let p = mcp_socket_path();
        assert!(p.to_string_lossy().starts_with(r"\\.\pipe\sparkdown-"));
        assert_eq!(p, mcp_socket_path(), "stable within one launch");
    }

    #[test]
    #[cfg(unix)]
    fn socket_dir_creates_base_and_hardens_leaf() {
        let tmp = std::env::temp_dir().join(format!("sd-sockdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let base = tmp.join("base");
        let leaf = base.join("sparkdown");
        let sock = leaf.join("mcp.sock");
        ensure_socket_dir(sock.parent().unwrap()).unwrap();
        assert!(leaf.is_dir());
        let meta = std::fs::metadata(&leaf).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[cfg(unix)]
    fn socket_dir_works_with_missing_base() {
        let tmp = std::env::temp_dir().join(format!("sd-nobase-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let base = tmp.join("not-yet");
        let leaf = base.join("sparkdown");
        ensure_socket_dir(&leaf).unwrap();
        assert!(leaf.is_dir());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[cfg(unix)]
    fn socket_dir_accepts_root_owned_parent() {
        use std::os::unix::fs::MetadataExt;
        let parent = std::path::PathBuf::from("/tmp");
        let parent_meta = std::fs::metadata(&parent).unwrap();
        let my_uid = unsafe { libc::geteuid() };

        if parent_meta.uid() == my_uid {
            eprintln!("skip: /tmp is user-owned, cannot test root-owned parent");
            return;
        }

        let leaf = parent.join(format!("sd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&leaf);

        assert!(
            ensure_socket_dir(&leaf).is_ok(),
            "accept root-owned parent when leaf is ours"
        );
        assert!(leaf.is_dir());
        let leaf_meta = std::fs::metadata(&leaf).unwrap();
        assert_eq!(leaf_meta.uid(), my_uid);
        assert_eq!(leaf_meta.mode() & 0o777, 0o700);
        let _ = std::fs::remove_dir_all(&leaf);
    }

    #[test]
    #[cfg(unix)]
    fn socket_dir_refuses_symlink() {
        let tmp = std::env::temp_dir().join(format!("sd-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let target = tmp.join("target");
        std::fs::create_dir(&target).unwrap();
        let link = tmp.join("sparkdown");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(ensure_socket_dir(&link).is_err(), "refuses symlinked leaf");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[cfg(unix)]
    fn socket_dir_refuses_non_user_leaf() {
        use std::os::unix::fs::MetadataExt;
        let my_uid = unsafe { libc::geteuid() };

        if my_uid == 0 {
            let tmp = std::env::temp_dir().join(format!("sd-notours-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir(&tmp).unwrap();
            let other_uid = 65534; // nobody
            unsafe {
                libc::chown(
                    std::ffi::CString::new(tmp.to_str().unwrap())
                        .unwrap()
                        .as_ptr(),
                    other_uid,
                    0,
                );
            }
            let meta = std::fs::metadata(&tmp).unwrap();
            if meta.uid() == other_uid {
                assert!(
                    ensure_socket_dir(&tmp).is_err(),
                    "refuses leaf owned by another user (root test with chown)"
                );
            } else {
                eprintln!("skip: chown failed");
            }
            let _ = std::fs::remove_dir_all(&tmp);
        } else {
            let non_user_dir = std::path::PathBuf::from("/tmp");
            let meta = std::fs::metadata(&non_user_dir).unwrap();
            if meta.uid() != my_uid {
                assert!(
                    ensure_socket_dir(&non_user_dir).is_err(),
                    "refuses leaf owned by another user (non-root test on /tmp)"
                );
            } else {
                eprintln!("skip: /tmp is user-owned, cannot test non-user directory");
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn socket_path_length_is_checked() {
        let short = PathBuf::from("/tmp/a.sock");
        assert!(check_socket_path_length(&short).is_ok());
        let long = PathBuf::from(format!("/tmp/{}.sock", "x".repeat(200)));
        assert!(check_socket_path_length(&long).is_err());
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn socket_works_on_fresh_home() {
        use std::os::unix::net::{UnixListener, UnixStream};
        let _guard = EnvGuard::new();
        let tmp = std::env::temp_dir().join(format!("sd-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        std::env::remove_var("XDG_RUNTIME_DIR");
        let path = mcp_socket_path().unwrap();
        #[cfg(target_os = "macos")]
        let expected = std::env::temp_dir().join("sparkdown").join("mcp.sock");
        #[cfg(not(target_os = "macos"))]
        let expected = tmp.join(".cache").join("sparkdown").join("mcp.sock");
        assert_eq!(path, expected);
        if let Some(dir) = path.parent() {
            ensure_socket_dir(dir).unwrap();
        }
        let _ = std::fs::remove_file(&path);
        let _listener = UnixListener::bind(&path).unwrap();
        assert!(UnixStream::connect(&path).is_ok());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn xdg_runtime_dir_wins() {
        use std::os::unix::net::UnixStream;
        let _guard = EnvGuard::new();
        let tmp = std::env::temp_dir().join(format!("sd-xdg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir(&tmp).unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", &tmp);
        let path = mcp_socket_path().unwrap();
        assert_eq!(path, tmp.join("sparkdown").join("mcp.sock"));
        if let Some(dir) = path.parent() {
            ensure_socket_dir(dir).unwrap();
        }
        let _ = std::fs::remove_file(&path);
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(UnixStream::connect(&path).is_ok());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn fallback_lock_succeeds_on_fresh_home() {
        let _guard = EnvGuard::new();
        let tmp = std::env::temp_dir().join(format!("sd-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        std::env::remove_var("XDG_RUNTIME_DIR");
        let start = std::time::Instant::now();
        let lock_path = tmp.join(".cache").join("sparkdown").join("instance.lock");
        if let Some(dir) = lock_path.parent() {
            ensure_socket_dir(dir).unwrap();
        }
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        let ok = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 };
        let elapsed = start.elapsed();
        assert!(ok, "lock acquired");
        assert!(elapsed.as_secs() < 1, "lock acquired quickly");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    struct EnvGuard {
        home: Option<std::ffi::OsString>,
        xdg: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl EnvGuard {
        fn new() -> Self {
            Self {
                home: std::env::var_os("HOME"),
                xdg: std::env::var_os("XDG_RUNTIME_DIR"),
            }
        }
    }

    #[cfg(unix)]
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(ref h) = self.home {
                std::env::set_var("HOME", h);
            } else {
                std::env::remove_var("HOME");
            }
            if let Some(ref x) = self.xdg {
                std::env::set_var("XDG_RUNTIME_DIR", x);
            } else {
                std::env::remove_var("XDG_RUNTIME_DIR");
            }
        }
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    #[serial_test::serial]
    fn socket_returns_none_when_no_base_available() {
        let _guard = EnvGuard::new();
        std::env::remove_var("XDG_RUNTIME_DIR");
        std::env::remove_var("HOME");
        assert!(mcp_socket_path().is_none());
    }

    /// Runs `f` with XDG_RUNTIME_DIR pointing at a fresh temp dir, so nothing
    /// touches the real runtime dir of whoever runs the tests.
    #[cfg(unix)]
    fn with_temp_runtime_dir(f: impl FnOnce(&Path)) {
        let _guard = EnvGuard::new();
        let dir = std::env::temp_dir().join(format!("sd-nonce-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sparkdown")).unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        f(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn forward_nonce_file_sits_next_to_the_socket_and_is_private() {
        use std::os::unix::fs::PermissionsExt;
        with_temp_runtime_dir(|dir| {
            let s = mcp_socket_path().unwrap();
            let n = forward_nonce_path();
            assert_eq!(n.parent(), s.parent());
            assert!(n.starts_with(dir));
            assert_eq!(n.file_name().and_then(|f| f.to_str()), Some("mcp.nonce"));
            init_forward_nonce();
            let mode = std::fs::metadata(&n).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let on_disk = read_forward_nonce().expect("nonce file");
            assert!(forward_nonce_matches(&on_disk));
            assert!(!forward_nonce_matches("wrong"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn forward_nonce_matches_rejects_without_server_init() {
        // Comparison without a cached nonce (fresh test process) always fails.
        assert!(!forward_nonce_matches("anything"));
        assert!(!forward_nonce_matches(""));
    }

    #[test]
    fn constant_time_eq_checks_length_and_content() {
        assert!(constant_time_eq(b"hello", b"hello"));
        assert!(!constant_time_eq(b"hello", b"world"));
        assert!(!constant_time_eq(b"hello", b"hell"));
        assert!(!constant_time_eq(b"hello", b"helloo"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn window_token_requires_exact_match() {
        let required = "secret123";

        assert!(window_token_valid("secret123", required));
        assert!(!window_token_valid("wrong", required));
        assert!(!window_token_valid("", required));
        assert!(!window_token_valid("secret12", required));
        assert!(!window_token_valid("secret1234", required));
    }

    #[test]
    fn dispatch_requires_window_token() {
        assert!(needs_window_token(Some("token"), false));
        assert!(!needs_window_token(Some("token"), true));
        assert!(!needs_window_token(None, false));
        assert!(!needs_window_token(None, true));
    }

    #[test]
    fn dispatch_rejected_method_handling() {
        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        });
        let result = dispatch_rejected(&init, "test error");
        assert!(result.is_some());
        let r = result.unwrap();
        assert!(r.get("result").is_some());

        let tools_list = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        });
        let result = dispatch_rejected(&tools_list, "test error");
        assert!(result.is_some());
        let r = result.unwrap();
        let tools = r.get("result").and_then(|r| r.get("tools"));
        assert_eq!(tools, Some(&json!([])));

        let tool_call = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "something"}
        });
        let result = dispatch_rejected(&tool_call, "test error");
        assert!(result.is_some());
        let r = result.unwrap();
        let content = r.get("result").and_then(|r| r.get("content"));
        assert!(content.is_some());
        let is_error = r.get("result").and_then(|r| r.get("isError"));
        assert_eq!(is_error, Some(&json!(true)));

        // Notifications get no reply.
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress"
        });
        let result = dispatch_rejected(&notif, "test error");
        assert!(result.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn forward_requires_core_socket() {
        assert!(!forward_allowed(true, None, Some("token")));
        assert!(!forward_allowed(true, Some("window"), None));
        assert!(!forward_allowed(false, None, None));
        assert!(forward_allowed(true, None, None));
    }

    // ---- Conn::early: the decisions Conn::handle takes before routing ----

    fn window_conn(token: &str) -> Conn {
        Conn::for_window("w".into(), token.into())
    }

    fn hello_msg(token: Option<&str>) -> Value {
        match token {
            Some(t) => json!({ "sparkdown_hello": { "token": t, "terminal": true } }),
            None => json!({ "sparkdown_hello": { "terminal": true } }),
        }
    }

    fn tools_call() -> Value {
        json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": "x" } })
    }

    fn ack_ok(e: &Early) -> Option<bool> {
        match e {
            Early::Reply(Some(v)) => v["sparkdown_ack"]["ok"].as_bool(),
            _ => None,
        }
    }

    fn is_error_reply(e: &Early) -> bool {
        matches!(e, Early::Reply(Some(v)) if v["result"]["isError"] == json!(true))
    }

    #[test]
    fn window_conn_without_hello_never_reaches_routing() {
        let mut c = window_conn("tok");
        assert!(is_error_reply(&c.early(&tools_call(), true)));
        assert!(is_error_reply(&c.early(&tools_call(), false)));
    }

    #[test]
    fn window_conn_refuses_wrong_and_missing_token() {
        for presented in [Some("nope"), Some(""), Some("to"), Some("tokk"), None] {
            let mut c = window_conn("tok");
            let e = c.early(&hello_msg(presented), true);
            assert_eq!(ack_ok(&e), Some(false), "{presented:?}: {e:?}");
            assert!(
                is_error_reply(&c.early(&tools_call(), false)),
                "{presented:?} must stay locked"
            );
        }
    }

    #[test]
    fn window_conn_right_token_unlocks_routing() {
        let mut c = window_conn("tok");
        let e = c.early(&hello_msg(Some("tok")), true);
        assert_eq!(ack_ok(&e), Some(true), "{e:?}");
        assert_eq!(c.early(&tools_call(), false), Early::Continue);
    }

    #[test]
    fn a_later_hello_does_not_unlock_a_window_conn() {
        let mut c = window_conn("tok");
        assert!(is_error_reply(&c.early(&tools_call(), true)));
        // A hello is only honoured as the first message; later it is dropped.
        assert_eq!(c.early(&hello_msg(Some("tok")), false), Early::Reply(None));
        assert!(is_error_reply(&c.early(&tools_call(), false)));
    }

    #[test]
    fn conn_without_required_token_routes_as_before() {
        let mut c = Conn::default();
        assert_eq!(c.early(&hello_msg(None), true), Early::Continue);
        assert_eq!(c.early(&tools_call(), false), Early::Continue);
    }

    #[test]
    fn external_conn_rejects_every_message_while_handshake_is_not_ok() {
        // Transports that require the external-agent secret start locked:
        // `handshake_ok` is false and `early` must answer every message
        // through `dispatch_rejected` — the same latched pattern the
        // per-window remote-forward socket uses.
        let mut c = Conn {
            requires_external_secret: true,
            handshake_ok: false,
            ..Default::default()
        };
        assert!(is_error_reply(&c.early(&tools_call(), true)));
        assert!(is_error_reply(&c.early(&tools_call(), false)));
    }

    #[test]
    fn external_conn_unlocks_once_handshake_is_ok() {
        // After a hello that quoted the right secret the hello branch in
        // `handle` sets `handshake_ok` to true; later messages route as
        // usual.
        let mut c = Conn {
            requires_external_secret: true,
            handshake_ok: true,
            ..Default::default()
        };
        assert_eq!(c.early(&tools_call(), false), Early::Continue);
    }

    #[cfg(unix)]
    fn forward_msg(nonce: Option<&str>) -> Value {
        let mut f = json!({ "argv": ["sparkdown", "/tmp/x.md"], "cwd": "/tmp" });
        if let Some(n) = nonce {
            f["nonce"] = json!(n);
        }
        json!({ "sparkdown_forward": f })
    }

    #[cfg(unix)]
    #[test]
    fn the_second_launch_message_is_accepted_by_the_core_socket() {
        let nonce = FORWARD_NONCE.get_or_init(random_token).clone();
        let argv = vec!["sparkdown".to_string(), "notes.md".to_string()];
        let msg = forward_message(&argv, "/work", &nonce);
        let mut core = Conn {
            allow_forward: true,
            ..Default::default()
        };
        assert_eq!(
            core.early(&msg, true),
            Early::Forward {
                argv,
                cwd: "/work".into()
            }
        );
        // The same message without the nonce is refused.
        let bare = forward_message(&["sparkdown".to_string()], "/work", "");
        let mut core = Conn {
            allow_forward: true,
            ..Default::default()
        };
        assert_eq!(ack_ok(&core.early(&bare, true)), Some(false));
    }

    #[cfg(unix)]
    #[test]
    fn forward_is_refused_on_every_transport_but_the_core_socket() {
        let nonce = FORWARD_NONCE.get_or_init(random_token).clone();
        let msg = forward_msg(Some(&nonce));
        let window = Conn {
            allow_forward: true,
            fixed: Some("w".into()),
            ..Default::default()
        };
        let token = Conn {
            allow_forward: true,
            required_token: Some("t".into()),
            ..Default::default()
        };
        let external = Conn::default();
        for (name, mut c) in [("window", window), ("token", token), ("external", external)] {
            let e = c.early(&msg, true);
            assert_eq!(ack_ok(&e), Some(false), "{name}: {e:?}");
            assert!(format!("{e:?}").contains("not allowed"), "{name}: {e:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn forward_on_the_core_socket_needs_the_launch_nonce() {
        let nonce = FORWARD_NONCE.get_or_init(random_token).clone();
        let core = || Conn {
            allow_forward: true,
            ..Default::default()
        };
        for bad in [
            None,
            Some(""),
            Some("wrong"),
            Some(&nonce[..nonce.len() - 1]),
        ] {
            let e = core().early(&forward_msg(bad), true);
            assert_eq!(ack_ok(&e), Some(false), "{bad:?}: {e:?}");
            assert!(format!("{e:?}").contains("nonce"), "{bad:?}: {e:?}");
        }
        let e = core().early(&forward_msg(Some(&nonce)), true);
        assert_eq!(
            e,
            Early::Forward {
                argv: vec!["sparkdown".into(), "/tmp/x.md".into()],
                cwd: "/tmp".into()
            }
        );
        // Only the first message of a connection can forward.
        assert_eq!(
            core().early(&forward_msg(Some(&nonce)), false),
            Early::Continue
        );
    }

    #[test]
    fn external_handshake_secret_compares_constant_time() {
        assert!(secret_matches(Some("abcdef0123456789"), "abcdef0123456789"));
        assert!(!secret_matches(
            Some("abcdef0123456789"),
            "abcdef012345678A"
        ));
        assert!(!secret_matches(Some("short"), "abcdef0123456789"));
        assert!(!secret_matches(None, "abcdef0123456789"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_external_pipe_has_random_suffix() {
        let p = discoverable_pipe_path();
        let s = p.to_string_lossy();
        assert!(s.starts_with(r"\\.\pipe\sparkdown-"));
        assert!(s.ends_with("-mcp-external"));
        let core = s
            .trim_start_matches(r"\\.\pipe\sparkdown-")
            .trim_end_matches("-mcp-external");
        let token = core.rsplit('-').next().unwrap();
        assert_eq!(token.len(), 32);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(p, discoverable_pipe_path());
        assert_eq!(discoverable_endpoint_secret().len(), 32);
    }
}

/// Test support: a stand-in login shell that records the directory it ran
/// in, so tests can check where each probe spawns its child.
#[cfg(all(test, unix))]
pub(crate) mod cwd_probe {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Shell snippet: print the working directory, then its mode and owner uid.
    pub(crate) const REPORT_SCRIPT: &str = "pwd -P; set -- $(ls -ldn .); echo \"$1 $3\"";

    pub(crate) fn scratch_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sd-cwd-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `path` is a real directory, mode 0700, owned by the current user.
    pub(crate) fn assert_private_dir(path: &Path) {
        let meta = std::fs::symlink_metadata(path).unwrap();
        assert!(meta.file_type().is_dir(), "{}", path.display());
        assert_eq!(meta.mode() & 0o777, 0o700, "{}", path.display());
        assert_eq!(
            meta.uid(),
            crate::context::current_euid(),
            "{}",
            path.display()
        );
    }

    /// Check a [`REPORT_SCRIPT`] report: the child ran in a private,
    /// owner-only directory (not the shared temp dir) that is gone now.
    pub(crate) fn assert_report(report: &str) {
        let mut lines = report.lines().filter(|l| !l.trim().is_empty());
        let cwd = PathBuf::from(lines.next().expect("cwd line").trim());
        let mode_uid = lines.next().expect("mode line");
        let mut fields = mode_uid.split_whitespace();
        let mode = fields.next().unwrap();
        let uid: u32 = fields.next().unwrap().parse().unwrap();
        let temp = std::env::temp_dir();
        assert_ne!(cwd, temp, "ran in the shared temp dir");
        assert_ne!(Some(cwd.as_path()), temp.canonicalize().ok().as_deref());
        assert!(
            cwd.to_string_lossy().contains("sparkdown"),
            "not a sparkdown directory: {}",
            cwd.display()
        );
        assert!(
            mode.starts_with("drwx------"),
            "mode {mode} in {}",
            cwd.display()
        );
        assert_eq!(uid, crate::context::current_euid());
        assert!(
            !cwd.exists(),
            "not removed after the call: {}",
            cwd.display()
        );
    }

    /// An executable script that ignores its arguments, writes
    /// [`REPORT_SCRIPT`]'s report to `<script>.cwd` and prints a PATH marker
    /// line. Removed on drop.
    pub(crate) struct FakeShell {
        dir: PathBuf,
        script: PathBuf,
    }

    impl FakeShell {
        pub(crate) fn new(tag: &str) -> Self {
            let dir = scratch_dir(tag);
            let script = dir.join("shell");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\n{{ {REPORT_SCRIPT}; }} > \"$0.cwd\"\n\
                     printf '\\n__SD_PATH__%s\\n' \"$(pwd -P)\"\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self { dir, script }
        }

        pub(crate) fn path(&self) -> &str {
            self.script.to_str().unwrap()
        }

        /// The shell ran, in a private directory that is gone now.
        pub(crate) fn assert_ran_in_private_cwd(&self) {
            let report = std::fs::read_to_string(format!("{}.cwd", self.path()))
                .expect("the fake shell did not run");
            assert_report(&report);
        }
    }

    impl Drop for FakeShell {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}
