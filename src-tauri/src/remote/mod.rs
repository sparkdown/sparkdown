//! Remote sessions v1 (#36): one SSH workspace at a time.
//!
//! Local-first: SparkDown never hosts the files. We shell out to the user's
//! `ssh` (BatchMode, existing keys only) so we don't add a crypto stack or a
//! cloud. Editor / explorer / git / watch / PTY all go through this module
//! when a session is active, behind the same Tauri commands as local.

use crate::commands::{AppError, FileEntry};
use crate::file_index::FileListing;
use crate::git::{branch_status_from, parse_porcelain, GitBranchStatus, GitStatus};
use portable_pty::CommandBuilder;
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter};

pub mod hostkey;
pub(crate) mod ssh;
pub use ssh::display_home_path;
use ssh::{
    classify_remote_watch_delta, close_mux, load_ssh_hosts, map_ssh_failure, mux_options,
    shell_quote, ssh_git, ssh_run, ssh_run_bytes, ssh_run_status, ssh_run_stdin,
    validate_host_alias, validate_remote_input, validate_remote_path,
};
pub use ssh::{RemoteSession, SshHost};

/// One SSH session per window (#60 decision 6), keyed by window label. Every
/// lookup goes through the caller's window scope (`crate::windows`).
static SESSIONS: OnceLock<Mutex<HashMap<String, RemoteSession>>> = OnceLock::new();
/// Per-window watch stop flags and generations (remote polling watcher).
static WATCH_STOP: OnceLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();
static WATCH_GENERATION: OnceLock<Mutex<HashMap<String, Arc<AtomicU64>>>> = OnceLock::new();
/// Serializes the whole connect (probe + forward setup) and disconnect
/// sequences against each other, per window. connect runs on a worker thread
/// and disconnect/shutdown on another; without one lock a disconnect landing
/// mid-`mcp_forward_start`, or two overlapping connects, leak the SSH control
/// (mux) connection and its `-R` forward.
static LIFECYCLE: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

/// Every window label whose session wrote context on a remote host, and the
/// session it wrote it under. Populated by `agent_context_update` on a
/// successful write and drained on disconnect / release / wholesale clear.
/// Lets the pref-off handler (which fires on any window — see
/// `context::remove_all_context_dirs`) reach sibling windows' remote residue
/// without needing the owning page to cooperate.
static PUBLISHED_REMOTE: OnceLock<Mutex<HashMap<String, RemoteSession>>> = OnceLock::new();

fn published_remote() -> std::sync::MutexGuard<'static, HashMap<String, RemoteSession>> {
    PUBLISHED_REMOTE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn sessions() -> std::sync::MutexGuard<'static, HashMap<String, RemoteSession>> {
    SESSIONS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn per_label<T: Default>(cell: &'static OnceLock<Mutex<HashMap<String, Arc<T>>>>) -> Arc<T> {
    let label = crate::windows::current_label();
    cell.get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(label)
        .or_default()
        .clone()
}

fn lifecycle_lock() -> Arc<Mutex<()>> {
    per_label(&LIFECYCLE)
}

fn watch_stop_flag() -> Arc<AtomicBool> {
    per_label(&WATCH_STOP)
}

fn watch_generation() -> Arc<AtomicU64> {
    per_label(&WATCH_GENERATION)
}

pub fn is_active() -> bool {
    sessions().contains_key(&crate::windows::current_label())
}

pub fn current_session() -> Option<RemoteSession> {
    sessions().get(&crate::windows::current_label()).cloned()
}

fn set_session(session: Option<RemoteSession>) {
    let label = crate::windows::current_label();
    let mut g = sessions();
    match session {
        Some(s) => {
            g.insert(label, s);
        }
        None => {
            g.remove(&label);
        }
    }
}

/// Tests: mark (or clear) a session for the current window scope only.
#[cfg(test)]
pub(crate) fn set_session_for_test(session: Option<RemoteSession>) {
    set_session(session);
}

/// Labels of windows with a live session (shutdown releases them all).
fn session_labels() -> Vec<String> {
    sessions().keys().cloned().collect()
}

/// Whether a window other than the current one has a session on `host`.
fn host_shared_with_other_window(host: &str) -> bool {
    let me = crate::windows::current_label();
    sessions()
        .iter()
        .any(|(label, s)| *label != me && s.host == host)
}

/// Preflight + store. `probe` is `ssh host 'cd path && pwd -P'` in production.
pub fn connect_with(
    hosts: &[SshHost],
    host: &str,
    path: &str,
    probe: impl Fn(&str, &str) -> Result<String, String>,
) -> Result<RemoteSession, String> {
    validate_host_alias(host)?;
    // A ~/.ssh/config alias, or a typed `[user@]host[:port]` (#22) that ssh
    // resolves with the user's normal config, keys and agent.
    let entry = hosts.iter().find(|h| h.alias == host);
    if entry.is_some_and(|e| e.password_only) {
        return Err(format!(
            "Host '{host}' is configured for password authentication. SparkDown v1 uses existing SSH keys only — add an IdentityFile (or load a key in ssh-agent) in ~/.ssh/config. There is no password prompt."
        ));
    }
    let path = if path.trim().is_empty() {
        "~"
    } else {
        path.trim()
    };
    // The dialog input may still be `~`/`~/sub` here (resolved to an absolute
    // path by the probe below); only reject control chars at this stage. The
    // resolved `pwd`/`home` are checked with the strict absolute validator.
    validate_remote_input(path)?;
    // quote_cd_target lets a leading `~` expand (quoting would suppress it —
    // and `~` is the dialog's default). `pwd -P` resolves symlinks: on many
    // hosts /home/user is a symlink (e.g. → /local/home/user),
    // and storing the logical path breaks every later `find` on the session
    // root, which does not follow symlinked arguments by default.
    // Second line: the remote $HOME, for the per-user context-bridge dir.
    // `CDPATH= cd … >/dev/null`: a CDPATH set in the user's environment makes
    // `cd` echo the resolved directory to stdout, which would land ahead of
    // `pwd -P` and be mistaken for the home path — sending the context /
    // `rm -rf` cleanup to the wrong place. Clearing it and silencing cd's
    // output closes that.
    let probe_cmd = format!(
        "CDPATH= cd -- {} >/dev/null && pwd -P && printf '%s\\n' \"$HOME\"",
        ssh::quote_cd_target(path)
    );
    let out = match probe(host, &probe_cmd) {
        Ok(s) => s,
        Err(e) => return Err(map_ssh_failure(host, &e)),
    };
    let mut lines = out.lines().map(str::trim).filter(|l| !l.is_empty());
    let pwd = lines.next().unwrap_or("").to_string();
    let home = lines.next().unwrap_or("").to_string();
    if pwd.is_empty() {
        return Err(format!("Host '{host}' did not return a working directory."));
    }
    validate_remote_path(&pwd)?;
    if !home.is_empty() {
        validate_remote_path(&home)?;
    }
    // One workspace at a time: replace any previous session. Close the old
    // host's SSH control (mux) connection too — no reason to keep it warm.
    watch_stop();
    if let Some(prev) = current_session() {
        mcp_forward_stop(&prev);
        // The previous session's shadow buffers (unsaved text) must not
        // outlive it — replacing a session skipped this, so switching hosts
        // left unsaved copies on the old host. Do it before closing the
        // control connection so the cleanup still has a live link.
        clear_all_context(&prev);
        forget_published(&crate::windows::current_label());
        if prev.host != host {
            close_mux(&prev.host);
        }
    }
    let session = RemoteSession {
        host: host.to_string(),
        path: pwd,
        home,
    };
    set_session(Some(session.clone()));
    Ok(session)
}

// --- Agent layer on the remote: CLI detection + context bridge -------------

/// Remote `command -v` probe body. Always ends with `true` so a missing last
/// bin does not make the whole SSH call fail (`ssh_run` treats non-zero as Err).
fn detect_agent_probe_inner(names: &[&str]) -> String {
    format!(
        "for b in {}; do command -v \"$b\" >/dev/null 2>&1 && echo \"$b\"; done; true",
        names.join(" ")
    )
}

/// Which of `bins` the remote login shell can run (`command -v`, so aliases
/// and functions count, same as the local check). One round trip. None when
/// no session is active or the probe fails.
pub fn detect_agent_bins(bins: &[&str]) -> Option<Vec<String>> {
    let session = current_session()?;
    let wanted: Vec<&str> = bins
        .iter()
        .copied()
        .filter(|b| {
            b.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        })
        .collect();
    let out = ssh_run(&session.host, &detect_agent_probe(&wanted)).ok()?;
    Some(
        out.lines()
            .map(str::trim)
            .filter(|l| wanted.contains(l))
            .map(str::to_string)
            .collect(),
    )
}

/// Starts an agent chip's command in a remote terminal. Same contract as the
/// local PTY (terminal.rs `AGENT_RUN_POSIX` / `AGENT_RUN_FISH`: the agent
/// runs once the login shell is ready, a login shell follows a normal end,
/// and a start failure ends the pane with its status), carried in
/// $SPARKDOWN_LAUNCH so it needs no quoting into the wrapper. This text is
/// POSIX sh (tmux, or the fallback, runs it under /bin/sh); it picks the
/// login shell's syntax at run time:
/// - fish: `fish -lic` with the fish body. Before, fish was handed the sh
///   body, failed to parse it and the pane ended at once.
/// - others: the shell itself runs the sh body. We source the interactive rc
///   EXPLICITLY: a `-c` shell comes up non-interactive and never reads
///   ~/.zshrc, dropping the PATH additions that hold the agent binary (so it
///   would fail with "command not found"). The rc file is chosen by the
///   remote $SHELL; sourcing errors are dropped.
fn agent_wrap() -> String {
    use crate::terminal::{AGENT_RUN_FISH, AGENT_RUN_POSIX};
    format!(
        r#"case "${{SHELL:-}}" in *fish) exec "$SHELL" -lic '{AGENT_RUN_FISH}';; *) exec ${{SHELL:-/bin/sh}} -lic 'case "${{SHELL:-}}" in *zsh) [ -f "${{ZDOTDIR:-$HOME}}/.zshrc" ] && . "${{ZDOTDIR:-$HOME}}/.zshrc" 2>/dev/null;; *bash) [ -f "$HOME/.bashrc" ] && . "$HOME/.bashrc" 2>/dev/null;; esac; {AGENT_RUN_POSIX}';; esac"#
    )
}

/// fish body of the agent probe: fish has no `do`/`done`, and `type -q`
/// counts functions (fish's aliases) as well as commands.
fn detect_agent_probe_fish(names: &[&str]) -> String {
    format!(
        "for b in {}; if type -q $b; echo $b; end; end; true",
        names.join(" ")
    )
}

/// The whole probe, run by `/bin/sh` on the host: the user's interactive
/// login shell (so rc-file PATH additions and aliases apply) runs a loop
/// in its own syntax. Before, a fish login shell got the POSIX loop,
/// failed to parse it, and the window showed no agent chips.
fn detect_agent_probe(names: &[&str]) -> String {
    format!(
        "case \"${{SHELL:-}}\" in *fish) \"$SHELL\" -lic {} ;; *) \"${{SHELL:-/bin/sh}}\" -lic {} ;; esac",
        shell_quote(&detect_agent_probe_fish(names)),
        shell_quote(&detect_agent_probe_inner(names)),
    )
}

/// Name of the host's login shell (`$SHELL`'s last part, e.g. "fish"),
/// for terminal tab names; cached per host. None when no session is
/// active or the host doesn't answer.
pub fn login_shell_name() -> Option<String> {
    static NAMES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let session = current_session()?;
    let names = NAMES.get_or_init(Default::default);
    if let Some(n) = names
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session.host)
    {
        return Some(n.clone());
    }
    let out = ssh_run(&session.host, "printf '%s\\n' \"${SHELL:-/bin/sh}\"").ok()?;
    let name = shell_basename(out.lines().map(str::trim).find(|l| !l.is_empty())?)?;
    names
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session.host.clone(), name.clone());
    Some(name)
}

/// "/usr/bin/fish" → "fish"; None for an empty or unusable value.
fn shell_basename(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?.trim();
    let ok = !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
    ok.then(|| name.to_string())
}

/// A stable-per-install id for THIS SparkDown client, so two clients sharing
/// one remote user don't collide on the socket / shim / context dirs (and so
/// one client's disconnect `rm -rf` only removes its own cache). Derived from
/// the local hostname + user + home — pid-independent, so a relaunch reuses
/// (and can clean up) the same remote dir. Hashed with the stable FNV-1a
/// `workspace_key` (not `DefaultHasher`, whose output may change across Rust
/// releases and would orphan the old remote dir after an app upgrade).
fn client_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_default();
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default();
        crate::context::workspace_key(&format!("{}\0{user}\0{home}", local_hostname()))
    })
    .as_str()
}

fn local_hostname() -> String {
    if let Ok(h) = std::env::var("HOSTNAME") {
        if !h.is_empty() {
            return h;
        }
    }
    crate::proc::command("hostname")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// This client's private cache root on the remote:
/// `<home>/.cache/sparkdown/<client-id>`. The MCP socket + shim and every
/// workspace context dir live under it; only this client writes here.
fn client_cache_dir(session: &RemoteSession) -> String {
    let base = if session.home.is_empty() {
        format!("{}/.sparkdown-cache", session.path.trim_end_matches('/'))
    } else {
        format!("{}/.cache/sparkdown", session.home.trim_end_matches('/'))
    };
    format!("{base}/{}", client_id())
}

/// Remote context dir for a workspace root:
/// `<home>/.cache/sparkdown/<client-id>/<key>`. Falls back to the workspace
/// itself when the probe returned no $HOME.
pub fn context_dir_for(root: &str) -> Option<String> {
    let session = current_session()?;
    Some(format!(
        "{}/{}",
        client_cache_dir(&session),
        crate::context::workspace_key(root)
    ))
}

/// A heredoc delimiter that does not occur in any of `bodies`.
fn heredoc_delimiter(bodies: &[&str]) -> String {
    let mut n = 0u32;
    loop {
        let d = format!("__SPARKDOWN_EOF_{n}__");
        if bodies.iter().all(|b| !b.contains(&d)) {
            return d;
        }
        n += 1;
    }
}

/// Message printed by [`owned_dirs_prelude`] when a folder is not usable.
pub(crate) const CACHE_DIR_REFUSED: &str =
    "A SparkDown cache folder on this host is a link or belongs to another user.";

/// The two folders SparkDown creates above a workspace's context dir: the
/// per-user `sparkdown` root and this client's folder below it.
fn cache_levels(session: &RemoteSession) -> (String, String) {
    let cache = client_cache_dir(session);
    let root = cache
        .rsplit_once('/')
        .map(|(p, _)| p.to_string())
        .unwrap_or_else(|| cache.clone());
    (root, cache)
}

/// POSIX sh that creates each folder in `levels` (parents first, mode 0700)
/// and stops with exit status 4 unless every one is a real directory, not a
/// link, owned by the ssh user. It runs before anything is written there, so
/// a link or a folder owned by someone else cannot redirect the writes.
/// The parent of the first level is created as needed and is not checked.
fn owned_dirs_prelude(levels: &[String]) -> String {
    let parent = levels
        .first()
        .and_then(|l| l.trim_end_matches('/').rsplit_once('/'))
        .map(|(p, _)| if p.is_empty() { "/" } else { p })
        .unwrap_or("/");
    let list: Vec<String> = levels.iter().map(|l| shell_quote(l)).collect();
    format!(
        "umask 077; mkdir -p -- {parent}\n\
         for sd_d in {list}; do\n\
         mkdir -m 700 -- \"$sd_d\" 2>/dev/null\n\
         if [ -L \"$sd_d\" ] || [ ! -d \"$sd_d\" ] || [ ! -O \"$sd_d\" ]; then echo '{CACHE_DIR_REFUSED}'; exit 4; fi\n\
         done\n",
        parent = shell_quote(parent),
        list = list.join(" "),
    )
}

/// Build the `sh -s` script that (re)writes a whole context dir in ONE round
/// trip: create and check the folders (`owned_levels`, parents first, then
/// the context dir and `buffers`), then context.json, README, and wipe +
/// rewrite the shadow buffers. Quoted heredocs keep every byte literal; the
/// delimiter is chosen to be absent from all payloads. Each file is removed
/// before it is written and written with noclobber, so an entry that is
/// already there is never followed.
pub fn context_write_script(
    dir: &str,
    files: &[(String, String)],
    owned_levels: &[String],
) -> String {
    let bodies: Vec<&str> = files.iter().map(|(_, c)| c.as_str()).collect();
    let eof = heredoc_delimiter(&bodies);
    let d = shell_quote(dir);
    let mut levels: Vec<String> = owned_levels.to_vec();
    levels.push(dir.to_string());
    levels.push(format!("{dir}/buffers"));
    let mut s = owned_dirs_prelude(&levels);
    s.push_str(&format!("rm -f -- {d}/buffers/* 2>/dev/null\n"));
    for (name, content) in files {
        // Heredoc bodies always end in a newline; a trailing newline in the
        // payload would be doubled, so strip exactly one if present and let
        // the heredoc supply it.
        let body = content.strip_suffix('\n').unwrap_or(content);
        let q = shell_quote(name);
        s.push_str(&format!(
            "rm -f -- {d}/{q}\n(set -C; cat > {d}/{q} <<'{eof}'\n{body}\n{eof}\n)\n"
        ));
    }
    s
}

/// Write the context snapshot on the remote host (see context.rs for the
/// local twin). Returns the remote dir path.
pub fn agent_context_update(
    root: &str,
    context_json: &str,
    readme: &str,
    buffers: &[(String, String)],
) -> Result<String, String> {
    let session = current_session().ok_or_else(|| "no remote session".to_string())?;
    let dir = context_dir_for(root).ok_or_else(|| "no remote session".to_string())?;
    validate_remote_path(&dir)?;
    let mut files: Vec<(String, String)> = vec![
        ("context.json".into(), context_json.to_string()),
        ("README.md".into(), readme.to_string()),
    ];
    for (name, content) in buffers {
        files.push((format!("buffers/{name}"), content.clone()));
    }
    let (sd_root, cache) = cache_levels(&session);
    validate_remote_path(&cache)?;
    validate_remote_path(&sd_root)?;
    let script = context_write_script(&dir, &files, &[sd_root, cache]);
    ssh_run_stdin(&session.host, "sh -s", Some(script.as_bytes()))?;
    // Remember this label published on this session so the pref-off handler
    // (which may fire from another window) can wipe the remote residue even
    // when the owning page cannot cooperate (page reload, crashed webview).
    published_remote().insert(crate::windows::current_label(), session.clone());
    Ok(dir)
}

/// Remove the remote context dir for `root` (quit / bridge disabled).
pub fn agent_context_clear(root: &str) -> Result<(), String> {
    let session = current_session().ok_or_else(|| "no remote session".to_string())?;
    let dir = context_dir_for(root).ok_or_else(|| "no remote session".to_string())?;
    validate_remote_path(&dir)?;
    ssh_run(&session.host, &format!("rm -rf {}", shell_quote(&dir))).map(|_| ())
}

/// Remove every context dir THIS client wrote on this host (disconnect). Only
/// this client writes under its per-client cache dir, so wholesale removal is
/// safe and never touches another SparkDown client sharing the remote user.
fn clear_all_context(session: &RemoteSession) {
    if session.home.is_empty() {
        return;
    }
    let base = client_cache_dir(session);
    let _ = ssh_run(&session.host, &format!("rm -rf {}", shell_quote(&base)));
}

/// Pref-off / startup / exit hook (`context::remove_all_context_dirs`): wipe
/// the per-client cache dir on every remote session that has published
/// context, regardless of which window fires the hook. The local tree is
/// still purged by the caller; this is the remote twin.
pub fn clear_all_published_contexts() {
    let sessions: Vec<RemoteSession> = {
        let mut g = published_remote();
        let v = g.values().cloned().collect();
        g.clear();
        v
    };
    for s in &sessions {
        clear_all_context(s);
    }
}

/// Drop one window's remote-published entry (window closed / session
/// replaced). The caller is responsible for the actual SSH wipe when it
/// still has a live session; this just keeps the tracker from carrying a
/// stale entry.
pub fn forget_published(label: &str) {
    published_remote().remove(label);
}

/// Tests: observe and prime the published-remote tracker so a test in
/// another module can assert that `context::remove_all_context_dirs`
/// drains it.
#[cfg(test)]
pub(crate) fn test_published_remote_len() -> usize {
    published_remote().len()
}

#[cfg(test)]
pub(crate) fn test_insert_published_remote(label: &str, host: &str) {
    published_remote().insert(
        label.into(),
        RemoteSession {
            host: host.into(),
            path: "/proj".into(),
            // Empty $HOME so `clear_all_context` short-circuits before any
            // real ssh call — the tracker drain is still observable.
            home: String::new(),
        },
    );
}

#[cfg(test)]
pub(crate) fn test_published_remote_clear() {
    published_remote().clear();
}

#[tauri::command]
pub fn ssh_config_hosts() -> Result<Vec<SshHost>, String> {
    load_ssh_hosts()
}

// Async: the connect probe and the MCP forward are SSH round trips; run them
// on the worker pool so the window stays responsive.
#[tauri::command]
pub async fn remote_connect(
    app: tauri::AppHandle,
    webview_window: tauri::WebviewWindow,
    host: String,
    path: String,
) -> Result<RemoteSession, String> {
    let label = webview_window.label().to_string();
    tauri::async_runtime::spawn_blocking(move || {
        let _scope = crate::windows::enter(&label);
        // Held across the whole connect (probe + forward setup) so a disconnect
        // or a second connect can't interleave and orphan the SSH control
        // (mux) connection or its forward.
        let lifecycle = lifecycle_lock();
        let _guard = lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hosts = load_ssh_hosts()?;
        // #27: a fresh askpass endpoint and token for this connection, so a
        // passphrase-protected key can be unlocked in the app. If it can't
        // be set up, ssh runs in BatchMode and the agent message (#25) is
        // the fallback.
        let previous = crate::askpass::current();
        let broker = std::env::current_exe().ok().and_then(|exe| {
            crate::askpass::Broker::start(
                crate::askpass::ui_provider(app.clone(), label.clone()),
                exe,
            )
            .ok()
        });
        crate::askpass::set_current(broker.clone());
        let result = connect_with(&hosts, &host, &path, ssh_run).map_err(|e| {
            let outcome = broker
                .as_ref()
                .map(|b| b.take_outcome())
                .unwrap_or_default();
            passphrase_outcome_message(
                &host,
                e,
                outcome,
                || ssh::encrypted_key_without_agent(&host),
                || ssh::tried_keys(&host),
            )
        });
        if result.is_err() {
            // The live session (if any) keeps its own endpoint.
            crate::askpass::set_current(previous);
        }
        let session = result?;
        // Fresh connect: remove what a previous run left in this client's
        // cache dir on the host when it ended without a clean disconnect
        // (killed, power loss), so stale `buffers/` don't carry over. Not
        // while another window of this app is connected to the same host:
        // the dir holds that window's live context too. Best effort.
        if !host_shared_with_other_window(&session.host) {
            clear_all_context(&session);
        }
        // Phase 4: give remote agents the live MCP server by reverse-forwarding
        // the local socket over the SSH control (mux) connection. Best effort
        // — when it fails (no mux, old sshd, no home) the remote keeps the
        // file bridge.
        // The local end is this window's own socket (#64), so remote agents
        // reach this window's folder only.
        // Drop the previous machine's editor snapshot before the new forward
        // starts; the frontend publishes the new one after the switch.
        {
            use tauri::Manager;
            if let Some(state) = app.try_state::<Arc<crate::mcp::McpState>>() {
                state.clear_window_snapshot(&label);
            }
        }
        #[cfg(unix)]
        let local = crate::mcp::running_socket_path()
            .and_then(|_| crate::mcp::window_socket(&app, &label))
            .map(|p| p.into_os_string());
        #[cfg(not(unix))]
        let local = crate::mcp::running_socket_path();
        if let Some(local) = local {
            if let Err(e) = mcp_forward_start(&session, Path::new(&local)) {
                eprintln!("remote MCP unavailable, using the file bridge: {e}");
            }
        }
        Ok(session)
    })
    .await
    .map_err(|e| format!("connect task failed: {e}"))?
}

/// The connect error after an askpass round (#25, #27, #50):
/// - the prompt was cancelled: say no passphrase was entered;
/// - a passphrase was given and the key still refused: wrong passphrase;
/// - askpass could not run (no endpoint) or was refused, and a
///   passphrase-locked key no agent holds is configured: the agent hint;
/// - otherwise the server rejected the key: say so, naming the keys tried.
///
/// `needs_agent` and `tried` probe the local ssh setup only when needed.
pub(crate) fn passphrase_outcome_message(
    host: &str,
    err: String,
    outcome: crate::askpass::Outcome,
    needs_agent: impl FnOnce() -> Option<String>,
    tried: impl FnOnce() -> Vec<String>,
) -> String {
    if outcome.cancelled {
        return format!("Not connected to '{host}': no passphrase was entered for your SSH key.");
    }
    if !ssh::is_key_refusal(host, &err) {
        return err;
    }
    if let Some(key) = &outcome.refused_key {
        return refused_key_message(host, key);
    }
    if outcome.answered {
        return format!(
            "Not connected to '{host}': the key passphrase was wrong, or the server did not accept the key."
        );
    }
    // With a working askpass, ssh would have asked for the passphrase had
    // the server accepted the public key; it didn't ask, so the server
    // rejected the key before any passphrase was needed.
    if !outcome.ready || outcome.refused {
        if let Some(key) = needs_agent() {
            return ssh::needs_agent_message(&key);
        }
    }
    ssh::key_rejected_message(host, &tried())
}

/// ssh asked for the passphrase of a key that is not one of the key files it
/// uses for this host, so SparkDown did not answer. Names the key and points
/// to the terminal.
fn refused_key_message(host: &str, key: &str) -> String {
    format!(
        "Not connected to '{host}': ssh asked for the passphrase of {key}, which is not one of the key files ssh lists for this host, so SparkDown did not answer. Run the command in the terminal instead: `ssh {host}`, enter the passphrase there (or `ssh-add {key}` first), then connect again."
    )
}

/// Tear down the active session synchronously. Serialized against connect via
/// the lifecycle lock. Shared by the async command, the tests, and
/// [`shutdown`].
fn disconnect_now() {
    let lifecycle = lifecycle_lock();
    let _guard = lifecycle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    watch_stop();
    if let Some(prev) = current_session() {
        mcp_forward_stop(&prev);
        // Shadow buffers (unsaved text) must not outlive the session.
        clear_all_context(&prev);
        forget_published(&crate::windows::current_label());
        close_mux(&prev.host);
    }
    set_session(None);
    // Close the askpass endpoint and wipe the session's cached passphrase.
    crate::askpass::set_current(None);
}

// Async + spawn_blocking: disconnect shells out to ssh (`-O cancel`, `-O exit`,
// `rm -rf`). A synchronous #[tauri::command] runs on the main thread in Tauri
// 2, so on a half-open control (mux) connection those calls would freeze the
// UI for minutes.
#[tauri::command]
pub async fn remote_disconnect(webview_window: tauri::WebviewWindow) -> Result<(), String> {
    crate::windows::blocking(webview_window.label().to_string(), disconnect_now).await
}

/// Release one window's session (the window closed). Synchronous.
pub fn release_window(label: &str) {
    let _scope = crate::windows::enter(label);
    if is_active() || crate::askpass::current().is_some() {
        disconnect_now();
    }
}

/// App-exit / crash-safe teardown hook. The ControlPersist control (mux)
/// connection and its `-R` MCP forward outlive the process otherwise; a
/// relaunch then finds the forward already registered on the warm mux and the
/// remote MCP is silently offline (see [`mcp_forward_start`]). main.rs calls
/// this on `RunEvent::Exit`. Best effort and synchronous.
pub fn shutdown() {
    for label in session_labels() {
        release_window(&label);
    }
    // Unscoped leftovers (tests, or a session made before scoping).
    disconnect_now();
}

#[tauri::command]
pub fn remote_session(webview_window: tauri::WebviewWindow) -> Option<RemoteSession> {
    let _scope = crate::windows::enter(webview_window.label());
    current_session()
}

const MAX_REMOTE_FILE_BYTES: u64 = 50 * 1024 * 1024;

pub fn read_file(path: &str, folder_only: bool) -> Result<String, AppError> {
    let session = current_session().ok_or_else(|| AppError::Other("no remote session".into()))?;
    validate_remote_path(path).map_err(AppError::Other)?;
    // Paths from a document link, terminal output or an agent must be
    // inside this window's folder on the remote host, same as the local
    // branch and the other routed path operations (`delete_file`,
    // `create_entry`, `read_image`). Paths the user picked locally are
    // not checked.
    if folder_only {
        remote_deletable(&session.path, path).map_err(AppError::InvalidPath)?;
    }
    // One round trip: a status line, then (only on OK) the contents. The
    // old shape was two ssh calls (size probe, then cat) — every file open
    // paid the connection latency twice.
    let cmd = remote_read_file_script(&session.path, path, folder_only);
    // Bytes, not lossy text: a lossy decode would swap invalid bytes for
    // U+FFFD and the next save would silently corrupt the file.
    let raw = ssh_run_bytes(&session.host, &cmd, None).map_err(AppError::Other)?;
    parse_read_payload(&raw, path)
}

/// POSIX sh script behind [`read_file`]. When `folder_only` is set the host
/// resolves the target through symlinks (`readlink -f`; without it, the
/// physical parent folder plus the name, and a final symlink is not read)
/// and answers `__SD_OUT__` when the result is not inside the folder, the
/// same way as `remote_image_script`. The lexical `remote_deletable` check
/// in `read_file` stays as a quick first filter.
///
/// When `folder_only` is false the script reads the path as given and
/// follows symlinks, as for paths the user picked.
pub(crate) fn remote_read_file_script(root: &str, path: &str, folder_only: bool) -> String {
    if folder_only {
        let p = shell_quote(path);
        let r = shell_quote(root.trim_end_matches('/'));
        format!(
            "root={r}; rt=$(CDPATH= cd -- \"$root\" 2>/dev/null && pwd -P); \
             r=$(readlink -f -- {p} 2>/dev/null); \
             if [ -z \"$r\" ]; then \
               d=$(CDPATH= cd -- \"$(dirname -- {p})\" 2>/dev/null && pwd -P); \
               if [ -n \"$d\" ]; then r=\"$d/$(basename -- {p})\"; [ -L \"$r\" ] && r=; fi; \
             fi; \
             ok=; \
             if [ -n \"$r\" ]; then \
               case \"$r\" in \"$root\"/*) ok=1;; esac; \
               if [ -n \"$rt\" ]; then case \"$r\" in \"$rt\"/*) ok=1;; esac; fi; \
             fi; \
             [ -n \"$ok\" ] || {{ echo __SD_OUT__; exit 0; }}; \
             if [ -d \"$r\" ]; then echo __SD_DIR__; \
             elif [ ! -f \"$r\" ]; then echo __SD_NF__; \
             else s=$(wc -c < \"$r\"); if [ \"$s\" -gt {max} ]; then echo __SD_BIG__ \"$s\"; \
             else echo __SD_OK__; cat -- \"$r\"; fi; fi",
            r = r,
            p = p,
            max = MAX_REMOTE_FILE_BYTES
        )
    } else {
        format!(
            "if [ -d {p} ]; then echo __SD_DIR__; \
             elif [ ! -f {p} ]; then echo __SD_NF__; \
             else s=$(wc -c < {p}); if [ \"$s\" -gt {max} ]; then echo __SD_BIG__ \"$s\"; \
             else echo __SD_OK__; cat -- {p}; fi; fi",
            p = shell_quote(path),
            max = MAX_REMOTE_FILE_BYTES
        )
    }
}

/// Split a read_file payload into its status line + contents. Contents must
/// be valid UTF-8; otherwise this fails with the same error kind as the
/// local read_file (`fs::read_to_string` → InvalidData).
fn parse_read_payload(raw: &[u8], path: &str) -> Result<String, AppError> {
    let (status, rest) = match raw.iter().position(|&b| b == b'\n') {
        Some(i) => (&raw[..i], &raw[i + 1..]),
        None => (raw, &raw[raw.len()..]),
    };
    let status = String::from_utf8_lossy(status);
    let status = status.trim();
    if status == "__SD_OK__" {
        return String::from_utf8(rest.to_vec()).map_err(|_| {
            AppError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            ))
        });
    }
    if status == "__SD_DIR__" {
        return Err(AppError::InvalidPath(format!(
            "Path is a directory: {path}"
        )));
    }
    if status == "__SD_OUT__" {
        return Err(AppError::InvalidPath(format!(
            "{path} is not inside this window's folder"
        )));
    }
    if let Some(size) = status.strip_prefix("__SD_BIG__") {
        let size: u64 = size.trim().parse().unwrap_or(0);
        return Err(AppError::FileTooLarge {
            size_mb: size / 1024 / 1024,
            max_mb: MAX_REMOTE_FILE_BYTES / 1024 / 1024,
        });
    }
    // __SD_NF__ or anything unexpected.
    Err(AppError::InvalidPath(format!(
        "Invalid or inaccessible path: {path}"
    )))
}

/// #121: a remote explorer delete may only name a file strictly inside the
/// session's folder, spelled without `.`/`..` segments.
pub(crate) fn remote_deletable(root: &str, path: &str) -> Result<(), String> {
    validate_remote_path(path)?;
    if path.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(format!("Refusing a relative path segment: {path}"));
    }
    let root = root.trim_end_matches('/');
    let path = path.trim_end_matches('/');
    if path == root || !path.starts_with(&format!("{root}/")) {
        return Err(format!("{path} is not inside this window's folder"));
    }
    Ok(())
}

/// POSIX sh snippet that confines `check_path` to `root` on the host.
///
/// Mirrors the pattern used by `ssh_git` at `src-tauri/src/remote/ssh.rs:1160`:
/// `CDPATH= cd -- <root> && pwd -P` canonicalizes the root through any
/// symlinks, then the target's dirname is resolved the same way. The two
/// physical paths are compared with `case`.
///
/// Additionally: every component of `check_path` strictly below `root` is
/// tested with `[ -L ]` (on its raw, non-resolved spelling) so a symlinked
/// directory *inside* the opened folder cannot carry the operation outside
/// it. `check_path` may equal `root` (used by `New File`/`New Folder` on
/// the window's root); the walk is a no-op in that case.
///
/// Markers printed on stderr/stdout and dedicated exit codes let the
/// caller distinguish refusal reasons from genuine `rm`/`mkdir` errors:
///   __SD_OUT__  (exit 2) — path escapes the window's folder.
///   __SD_LINK__ (exit 4) — a component below the root is a symlink.
fn remote_confine_prelude(root: &str, check_path: &str) -> String {
    let r = shell_quote(root);
    let p = shell_quote(check_path);
    format!(
        "root={r}; path={p}; \
         root_phys=$(CDPATH= cd -- \"$root\" && pwd -P) || {{ echo __SD_OUT__; exit 2; }}; \
         if [ \"$path\" = \"$root\" ]; then rel=''; \
         else case \"$path\" in \"$root\"/*) rel=${{path#\"$root\"/}} ;; *) echo __SD_OUT__; exit 2 ;; esac; fi; \
         rest=$rel; cur=$root; \
         while [ -n \"$rest\" ]; do \
         case \"$rest\" in */*) comp=${{rest%%/*}}; rest=${{rest#*/}} ;; *) comp=$rest; rest='' ;; esac; \
         [ -z \"$comp\" ] && continue; \
         cur=\"$cur/$comp\"; \
         if [ -L \"$cur\" ]; then echo __SD_LINK__; exit 4; fi; \
         done; \
         tgt_dir=$(CDPATH= cd -- \"$(dirname -- \"$path\")\" && pwd -P) || {{ echo __SD_OUT__; exit 2; }}; \
         target_phys=\"$tgt_dir/$(basename -- \"$path\")\"; \
         if [ -z \"$rel\" ]; then \
           : ; \
         else \
           case \"$target_phys\" in \"$root_phys\"/*) ;; *) echo __SD_OUT__; exit 2 ;; esac; \
         fi;"
    )
}

/// POSIX sh: remove one file (or symlink); refuse a directory (exit 3).
///
/// Also refuses to run if `path` is not strictly inside `root` once the
/// host has resolved both ends through symlinks (exit 2 / `__SD_OUT__`),
/// or if any component of `path` below `root` is itself a symlink
/// (exit 4 / `__SD_LINK__`). The Rust-side `remote_deletable` is kept as
/// a cheap pre-filter; this is the enforcing check.
pub(crate) fn remote_delete_script(root: &str, path: &str) -> String {
    let prelude = remote_confine_prelude(root, path);
    let q = shell_quote(path);
    format!(
        "{prelude} if [ -d {q} ] && [ ! -L {q} ]; then echo __SD_DIR__; exit 3; fi; rm -f -- {q}"
    )
}

/// Explorer New File / New Folder: `parent` must be this window's folder or
/// inside it (same rules as [`remote_deletable`], but the root itself is ok).
pub(crate) fn remote_creatable(root: &str, parent: &str) -> Result<(), String> {
    validate_remote_path(parent)?;
    if parent.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(format!("Refusing a relative path segment: {parent}"));
    }
    let root = root.trim_end_matches('/');
    let p = parent.trim_end_matches('/');
    if p != root && !p.starts_with(&format!("{root}/")) {
        return Err(format!("{parent} is not inside this window's folder"));
    }
    Ok(())
}

/// POSIX sh: create one empty file or folder, never replacing anything
/// (exit 3 + marker when the name is taken; `set -C` closes the race).
///
/// Also refuses the operation when `parent` escapes `root` after the host
/// resolves it (exit 2 / `__SD_OUT__`) or when any component of `parent`
/// below `root` is a symlink (exit 4 / `__SD_LINK__`). The Rust-side
/// `remote_creatable` is kept as a cheap pre-filter.
pub(crate) fn remote_create_script(root: &str, parent: &str, name: &str, is_dir: bool) -> String {
    let prelude = remote_confine_prelude(root, parent);
    // Build the target path from the host-resolved `parent` plus `name`,
    // but perform the create at the originally-requested spelling so an
    // operation under a non-symlinked parent still works even if the root
    // itself is reached via a symlinked prefix.
    let path = format!("{}/{}", parent.trim_end_matches('/'), name);
    let q = shell_quote(&path);
    let make = if is_dir {
        format!("mkdir -- {q}")
    } else {
        format!("set -C; : > {q}")
    };
    format!("{prelude} if [ -e {q} ] || [ -L {q} ]; then echo __SD_EXISTS__; exit 3; fi; {make}")
}

/// Explorer New File / New Folder on the remote host.
pub fn create_entry(parent: &str, name: &str, is_dir: bool) -> Result<String, AppError> {
    let session = current_session().ok_or_else(|| AppError::Other("no remote session".into()))?;
    crate::commands::valid_entry_name(name).map_err(AppError::InvalidPath)?;
    remote_creatable(&session.path, parent).map_err(AppError::InvalidPath)?;
    let path = format!("{}/{}", parent.trim_end_matches('/'), name);
    let (code, out, err) = ssh_run_status(
        &session.host,
        &remote_create_script(&session.path, parent, name, is_dir),
    )
    .map_err(AppError::Other)?;
    match code {
        0 => Ok(path),
        2 if out.contains("__SD_OUT__") || out.contains("__SD_LINK__") => Err(
            AppError::InvalidPath(format!("{parent} is not inside this window's folder")),
        ),
        4 if out.contains("__SD_LINK__") => Err(AppError::InvalidPath(format!(
            "{parent} is not inside this window's folder"
        ))),
        3 if out.contains("__SD_EXISTS__") => {
            Err(AppError::Other(format!("“{name}” already exists")))
        }
        _ => Err(AppError::Other(format!(
            "Couldn't create {path}: {}",
            err.trim()
        ))),
    }
}

#[cfg(test)]
mod create_tests {
    use super::*;

    #[test]
    fn remote_creatable_allows_root_and_inside_only() {
        assert!(remote_creatable("/home/u/proj", "/home/u/proj").is_ok());
        assert!(remote_creatable("/home/u/proj/", "/home/u/proj/docs").is_ok());
        assert!(remote_creatable("/home/u/proj", "/home/u/projx").is_err());
        assert!(remote_creatable("/home/u/proj", "/home/u").is_err());
        assert!(remote_creatable("/home/u/proj", "/home/u/proj/../x").is_err());
        assert!(remote_creatable("/home/u/proj", "rel").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn remote_create_script_never_replaces() {
        let dir = std::env::temp_dir().join(format!("sd_remote_create_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |p: &std::path::Path, d: bool| {
            crate::proc::command("sh")
                .arg("-c")
                .arg(remote_create_script(
                    dir.to_str().unwrap(),
                    p.parent().unwrap().to_str().unwrap(),
                    p.file_name().unwrap().to_str().unwrap(),
                    d,
                ))
                .output()
                .unwrap()
        };
        let f = dir.join("it's a -n.md");
        assert!(run(&f, false).status.success());
        std::fs::write(&f, "keep").unwrap();
        let again = run(&f, false);
        assert_eq!(again.status.code(), Some(3));
        assert!(String::from_utf8_lossy(&again.stdout).contains("__SD_EXISTS__"));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "keep");
        let d = dir.join("sub dir");
        assert!(run(&d, true).status.success());
        assert!(d.is_dir());
        assert_eq!(run(&d, true).status.code(), Some(3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn remote_create_script_refuses_symlinked_parent_escape() {
        // A symlinked parent *inside* the opened folder must not
        // let `mkdir`/`: >` land outside it.
        use std::os::unix::fs::symlink;
        let base =
            std::env::temp_dir().join(format!("sd_remote_create_link_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("escape")).unwrap();
        let parent = root.join("escape");
        let out = crate::proc::command("sh")
            .arg("-c")
            .arg(remote_create_script(
                root.to_str().unwrap(),
                parent.to_str().unwrap(),
                "other.txt",
                false,
            ))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(4));
        assert!(String::from_utf8_lossy(&out.stdout).contains("__SD_LINK__"));
        assert!(!outside.join("other.txt").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}

/// #121: delete a remote file for good (SSH has no trash).
pub fn delete_file(path: &str) -> Result<(), AppError> {
    let session = current_session().ok_or_else(|| AppError::Other("no remote session".into()))?;
    remote_deletable(&session.path, path).map_err(AppError::InvalidPath)?;
    let (code, out, err) =
        ssh_run_status(&session.host, &remote_delete_script(&session.path, path))
            .map_err(AppError::Other)?;
    match code {
        0 => Ok(()),
        2 if out.contains("__SD_OUT__") || out.contains("__SD_LINK__") => Err(
            AppError::InvalidPath(format!("{path} is not inside this window's folder")),
        ),
        4 if out.contains("__SD_LINK__") => Err(AppError::InvalidPath(format!(
            "{path} is not inside this window's folder"
        ))),
        3 if out.contains("__SD_DIR__") => Err(AppError::InvalidPath(
            "Deleting folders on a remote host isn't supported".into(),
        )),
        _ => Err(AppError::Other(format!(
            "Couldn't delete {path}: {}",
            err.trim()
        ))),
    }
}

pub fn write_file(path: &str, content: &str) -> Result<(), AppError> {
    let session = current_session().ok_or_else(|| AppError::Other("no remote session".into()))?;
    validate_remote_path(path).map_err(AppError::Other)?;
    // #47: a trailing separator names a directory; never write to one.
    if path.ends_with('/') {
        return Err(AppError::InvalidPath(format!(
            "Path is a directory: {path}"
        )));
    }
    let parent = Path::new(path)
        .parent()
        .and_then(|p| p.to_str())
        .filter(|p| !p.is_empty())
        .unwrap_or(".");
    let cmd = remote_write_script(path, parent, content.len());
    ssh_run_stdin(&session.host, &cmd, Some(content.as_bytes())).map_err(AppError::Other)?;
    Ok(())
}

/// POSIX sh script that atomically replaces `path` with stdin.
///
/// - A symlinked target is resolved first (`readlink`, max 40 hops), so the
///   link stays a link and its target gets the new contents.
/// - The temp file lives in the target's directory (same filesystem, so the
///   final `mv -f` is a rename). Its name carries a fresh random id for
///   each save, and it is created exclusively with `set -C` (O_EXCL) under
///   `umask 077`; nothing already at that name is removed first. Before
///   each later open, `$t` must still be a regular file, not a symlink,
///   and owned by this user (`sd_ok`), so `cp` and `cat` only ever write
///   the new file in that directory. For an existing file the already-created temp is overwritten by
///   `cp -p`, which duplicates the original's mode bits without GNU-only
///   `stat`/`chmod --reference`; `cat` then replaces the contents. New
///   files keep the temp file's owner-only mode (0600).
/// - Length check: `len` is the exact payload size. If the SSH channel
///   closes early (network drop, ServerAlive kill, our write timeout), the
///   remote `cat` sees EOF and exits 0 with a short file; without a check
///   the partial file would replace the original. So the received size is
///   compared (`wc -c`, POSIX) with `len` before anything touches the
///   target, and a short/long temp file is removed with exit 1.
/// - The temp file is removed on any failure.
/// - Fallback when atomic replace is not possible (no temp file can be
///   created in the target's directory, e.g. directory not writable or
///   original not readable; or the symlink cannot be resolved, no
///   `readlink`): stdin is first staged in a private file in `$TMPDIR` (or
///   `/tmp`), size-checked, and only then copied in place with
///   `cat stage > target`. The network can no longer truncate the target.
///   Against a local error (disk full) during that last copy, the original
///   is first copied to a second private file (in a new private folder, same
///   `set -C` / `umask 077`, its size checked against the original); if the
///   in-place copy fails or the result is not `len` bytes, the original is
///   restored from that backup (`cat backup > target`, a partial new file
///   is removed) and the script exits 1. If the stage or backup file cannot
///   be made, the write fails before the target is touched: an unchecked
///   in-place `cat >` is never done. Both files are removed on every path,
///   except when the restore itself fails: then the backup is the only
///   intact copy, so it is kept and its path is printed on stderr.
///
/// Limits: the new file is owned by the SSH user (a file owned by another
/// user loses that owner), hard links to the old file are split off, and no
/// fsync is done on the remote side.
///
/// All in a subshell: an `exit` must not skip the output END marker.
pub(crate) fn remote_write_script(path: &str, parent: &str, len: usize) -> String {
    format!(
        "(\n\
         f={path}\n\
         N={len}\n\
         if [ -d \"$f\" ]; then echo \"sparkdown: $f is a directory\" >&2; exit 1; fi\n\
         mkdir -p -- {parent} || exit 1\n\
         n=0\n\
         while [ -L \"$f\" ] && [ \"$n\" -lt 40 ]; do\n\
         l=$(readlink -- \"$f\" 2>/dev/null) || break\n\
         case \"$l\" in /*) f=$l ;; *) f=$(dirname -- \"$f\")/$l ;; esac\n\
         n=$((n + 1))\n\
         done\n\
         sd_sz() {{ wc -c < \"$1\" | tr -d ' \\t'; }}\n\
         sd_full() {{ [ \"$(sd_sz \"$1\")\" -eq \"$N\" ]; }}\n\
         sd_ok() {{ [ -f \"$1\" ] && [ ! -L \"$1\" ] && [ -O \"$1\" ]; }}\n\
         if [ ! -L \"$f\" ]; then\n\
         t=\"$(dirname -- \"$f\")/.$(basename -- \"$f\").sparkdown-tmp-{save_id}\"\n\
         if (set -C; umask 077; : > \"$t\") 2>/dev/null && sd_ok \"$t\"; then\n\
         if {{ if [ -e \"$f\" ]; then cp -p -- \"$f\" \"$t\"; fi; }} 2>/dev/null && sd_ok \"$t\"; then\n\
         if cat > \"$t\" && sd_full \"$t\" && sd_ok \"$t\" && mv -f -- \"$t\" \"$f\"; then exit 0; fi\n\
         rm -f -- \"$t\"; exit 1\n\
         fi\n\
         rm -f -- \"$t\"\n\
         fi\n\
         fi\n\
         d=\"${{TMPDIR:-/tmp}}/.sparkdown-save-{save_id}\"\n\
         (umask 077; mkdir -- \"$d\") 2>/dev/null || exit 1\n\
         s=\"$d/.sparkdown-stage-file\"\n\
         b=\"$d/.sparkdown-backup-file\"\n\
         sd_clean() {{ rm -f -- \"$s\" \"$b\"; rmdir -- \"$d\"; }}\n\
         (set -C; umask 077; : > \"$s\") 2>/dev/null || {{ sd_clean; exit 1; }}\n\
         if ! {{ cat > \"$s\" && sd_full \"$s\"; }}; then sd_clean; exit 1; fi\n\
         had=0\n\
         if [ -e \"$f\" ]; then\n\
         had=1\n\
         (set -C; umask 077; : > \"$b\") 2>/dev/null || {{ sd_clean; exit 1; }}\n\
         if ! {{ cat -- \"$f\" > \"$b\" && [ \"$(sd_sz \"$f\")\" -eq \"$(sd_sz \"$b\")\" ]; }}; then\n\
         sd_clean; exit 1\n\
         fi\n\
         fi\n\
         if cat -- \"$s\" > \"$f\" && sd_full \"$f\"; then sd_clean; exit 0; fi\n\
         rm -f -- \"$s\"\n\
         if [ \"$had\" = 1 ]; then\n\
         if cat -- \"$b\" > \"$f\" && [ \"$(sd_sz \"$f\")\" -eq \"$(sd_sz \"$b\")\" ]; then sd_clean\n\
         else echo \"sparkdown: write failed; original kept in $b\" >&2; fi\n\
         else\n\
         if [ ! -L \"$f\" ]; then rm -f -- \"$f\"; fi\n\
         sd_clean\n\
         fi\n\
         exit 1\n\
         )",
        path = shell_quote(path),
        save_id = crate::windows::random_hex(),
        parent = shell_quote(parent),
    )
}

pub fn is_directory(path: &str) -> bool {
    let Some(session) = current_session() else {
        return false;
    };
    if validate_remote_path(path).is_err() {
        return false;
    }
    ssh_run(
        &session.host,
        &format!(
            "if [ -d {} ]; then echo yes; else echo no; fi",
            shell_quote(path)
        ),
    )
    .map(|s| s.trim() == "yes")
    .unwrap_or(false)
}

pub fn list_directory(path: &str, include_hidden: bool) -> Result<Vec<FileEntry>, AppError> {
    let session = current_session().ok_or_else(|| AppError::Other("no remote session".into()))?;
    validate_remote_path(path).map_err(AppError::Other)?;
    // type \t name  — d = dir, everything else = file. One level. `-H`
    // follows a symlinked path argument (e.g. /home/user → /local/home/user
    // on some hosts; without it find lists nothing). No GNU-only `-printf`:
    // `-exec sh -c` emits the type via `[ -d ]` (which dereferences, so a
    // symlinked child dir still browses as a dir) and the basename via
    // `${f##*/}`. NOTDIR is printed on stdout and the command exits 0, so the
    // sentinel is visible to the parser instead of being swallowed as an ssh
    // failure (a non-zero exit would surface the generic banner error).
    let cmd = format!(
        "if [ ! -d {p} ]; then printf '%s\\n' NOTDIR; else \
         find -H {p} -mindepth 1 -maxdepth 1 -exec sh -c \
         'for f do if [ -d \"$f\" ]; then printf \"d\\t%s\\n\" \"${{f##*/}}\"; else printf \"f\\t%s\\n\" \"${{f##*/}}\"; fi; done' sh {{}} +; fi",
        p = shell_quote(path)
    );
    let raw = match ssh_run(&session.host, &cmd) {
        Ok(s) => s,
        Err(e) => return Err(AppError::Other(e)),
    };
    if raw.trim_start().starts_with("NOTDIR") {
        return Err(AppError::InvalidPath(format!(
            "Path is not a directory: {path}"
        )));
    }
    let mut entries = Vec::new();
    for line in raw.lines() {
        let Some((kind, name)) = line.split_once('\t') else {
            continue;
        };
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        let child = format!("{}/{}", path.trim_end_matches('/'), name);
        entries.push(FileEntry {
            name: name.to_string(),
            path: child,
            is_dir: kind.starts_with('d'),
            is_symlink: kind.starts_with('l'),
            symlink_target: None,
        });
    }
    // If find %y is 'l', we currently treat as file. Fine for v1.
    entries.sort_by(|a, b| match (a.is_dir, b.is_dir) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    });
    Ok(entries)
}

/// Single-quote `s` for the remote POSIX shell (for scripts built outside
/// this module, e.g. search.rs).
pub(crate) fn quote(s: &str) -> String {
    shell_quote(s)
}

/// Run a search script (see `search::remote_search_script`) for the folder
/// `root` on the active host and return its raw output.
pub fn search_in_files(root: &str, script: &str) -> Result<String, String> {
    let session = current_session().ok_or_else(|| "no remote session".to_string())?;
    validate_remote_path(root)?;
    ssh_run(&session.host, script)
}

/// One `find` for Quick open: every file under `root`, pruning the watcher's
/// ignored names (and dot-entries unless `include_hidden`), at most `cap + 1`
/// records so the caller can tell a truncated list. POSIX only (`-H`,
/// `-prune`, `-path`). `! -path root` keeps the root itself from being
/// pruned when its own name is hidden or ignored (e.g. a workspace at
/// `~/.config`). `-print0` ends each path with a NUL, so a newline inside a
/// folder name cannot split one path into two entries. `tr` then swaps NUL
/// and newline so `head -n` can still cap the record count; a newline that
/// was inside a name shows up as a NUL byte in that path, and
/// `parse_workspace_files` drops it.
pub(crate) fn workspace_files_script(root: &str, include_hidden: bool, cap: usize) -> String {
    let r = shell_quote(root);
    let mut names: Vec<String> = crate::watcher::IGNORED_DIR_NAMES
        .iter()
        .map(|n| format!("-name {}", shell_quote(n)))
        .collect();
    if !include_hidden {
        names.push("-name '.*'".to_string());
    }
    format!(
        "find -H {r} ! -path {r} \\( {names} \\) -prune -o -type f -print0 2>/dev/null \
         | tr '\\0\\n' '\\n\\0' | head -n {limit}",
        names = names.join(" -o "),
        limit = cap + 1,
    )
}

/// Parse [`workspace_files_script`] output into root-relative paths. The
/// script swaps NUL and newline after `find -print0`, so every record ends
/// with a newline, and a newline that was inside a name appears as a NUL
/// byte in that path. Paths with ASCII control characters are dropped.
pub(crate) fn parse_workspace_files(raw: &str, root: &str, cap: usize) -> FileListing {
    let prefix = format!("{}/", root.trim_end_matches('/'));
    let mut files: Vec<String> = raw
        .lines()
        .filter(|l| !l.is_empty())
        .filter(|l| !l.bytes().any(|b| b < 0x20 || b == 0x7f))
        .filter_map(|l| l.strip_prefix(&prefix))
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let truncated = files.len() > cap;
    files.truncate(cap);
    files.sort_unstable();
    FileListing { files, truncated }
}

/// Quick open's file list on the SSH host (see `file_index`).
pub fn list_workspace_files(
    root: &str,
    include_hidden: bool,
    cap: usize,
) -> Result<FileListing, AppError> {
    let session = current_session().ok_or_else(|| AppError::Other("no remote session".into()))?;
    validate_remote_path(root).map_err(AppError::Other)?;
    // `find /r/` would print `/r//a`; list from the slash-free form.
    let root = match root.trim_end_matches('/') {
        "" => "/",
        r => r,
    };
    let script = workspace_files_script(root, include_hidden, cap);
    let raw = ssh_run(&session.host, &script).map_err(AppError::Other)?;
    Ok(parse_workspace_files(&raw, root, cap))
}

const GIT_SECTION_SEP: &str = "__SD_SEP__";

pub fn git_status(root: &str) -> Result<GitStatus, String> {
    let session = current_session().ok_or_else(|| "no remote session".to_string())?;
    validate_remote_path(root)?;
    let script = git_status_script(root)?;
    let raw = ssh_run(&session.host, &script)?;
    Ok(parse_status_sections(&raw, root))
}

fn git_status_script(root: &str) -> Result<String, String> {
    // One round trip for all the git questions (repo? top-level, the way up
    // to it, branch, porcelain status), sectioned by a sentinel line. The old
    // shape was up to four ssh calls — and the Changes badge asks on every
    // watcher tick. The `--show-cdup` section (see parse_status_sections)
    // lets the top level keep the root's spelling through symlinks.
    let (filters, diffs) = ssh::remote_collect_driver_names(root)?;
    let neutralizers = ssh::remote_filter_neutralizers_env(&filters, &diffs);
    let r = shell_quote(root);
    Ok(format!(
        "env -u GIT_EXTERNAL_DIFF -u GIT_DIFF_OPTS -u GIT_PAGER GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_NO_LAZY_FETCH=1 GIT_ALLOW_PROTOCOL= {neutralizers}git --no-optional-locks -c core.fsmonitor=false -c core.hooksPath=/dev/null -c diff.external= -c protocol.allow=never -c fetch.negotiationAlgorithm=noop -C {r} rev-parse --is-inside-work-tree 2>/dev/null; echo {sep}; \
         env -u GIT_EXTERNAL_DIFF -u GIT_DIFF_OPTS -u GIT_PAGER GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_NO_LAZY_FETCH=1 GIT_ALLOW_PROTOCOL= {neutralizers}git --no-optional-locks -c core.fsmonitor=false -c core.hooksPath=/dev/null -c diff.external= -c protocol.allow=never -c fetch.negotiationAlgorithm=noop -C {r} rev-parse --show-toplevel 2>/dev/null; echo {sep}; \
         c=$(env -u GIT_EXTERNAL_DIFF -u GIT_DIFF_OPTS -u GIT_PAGER GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_NO_LAZY_FETCH=1 GIT_ALLOW_PROTOCOL= {neutralizers}git --no-optional-locks -c core.fsmonitor=false -c core.hooksPath=/dev/null -c diff.external= -c protocol.allow=never -c fetch.negotiationAlgorithm=noop -C {r} rev-parse --show-cdup 2>/dev/null) && printf 'cdup=%s\\n' \"$c\" && (cd {r} && cd \"./$c\" && printf 'phys=%s\\n' \"$(pwd -P)\") 2>/dev/null; echo {sep}; \
         env -u GIT_EXTERNAL_DIFF -u GIT_DIFF_OPTS -u GIT_PAGER GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_NO_LAZY_FETCH=1 GIT_ALLOW_PROTOCOL= {neutralizers}git --no-optional-locks -c core.fsmonitor=false -c core.hooksPath=/dev/null -c diff.external= -c protocol.allow=never -c fetch.negotiationAlgorithm=noop -C {r} rev-parse --abbrev-ref HEAD 2>/dev/null; echo {sep}; \
         env -u GIT_EXTERNAL_DIFF -u GIT_DIFF_OPTS -u GIT_PAGER GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_NO_LAZY_FETCH=1 GIT_ALLOW_PROTOCOL= {neutralizers}git --no-optional-locks -c core.fsmonitor=false -c core.hooksPath=/dev/null -c diff.external= -c protocol.allow=never -c fetch.negotiationAlgorithm=noop -C {r} status --ignore-submodules=all --porcelain -z --untracked-files=all 2>/dev/null; true",
        sep = GIT_SECTION_SEP
    ))
}

/// Parse the sectioned git_status payload (see GIT_SECTION_SEP script).
/// Sections: is-inside-work-tree, show-toplevel (canonical), `cdup=`/`phys=`
/// lines, branch, porcelain. The top level is reported in `root`'s spelling
/// (root + cdup, joined lexically) when that lands on the same physical
/// directory git named; otherwise git's canonical answer is kept (same rule
/// as the local `git::top_level_in_root_spelling`).
fn parse_status_sections(raw: &str, root: &str) -> GitStatus {
    let mut sections = raw.split(GIT_SECTION_SEP);
    let is_repo = sections.next().map(|s| s.trim() == "true").unwrap_or(false);
    if !is_repo {
        return GitStatus {
            is_repo: false,
            branch: None,
            top_level: None,
            changes: vec![],
            conflict_op: None,
        };
    }
    let clean = |s: Option<&str>| {
        s.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let canonical = clean(sections.next());
    let way_up = sections.next().unwrap_or("");
    let field = |key: &str| {
        way_up
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(str::to_string)
    };
    let top_level = canonical.map(|canonical| match (field("cdup="), field("phys=")) {
        (Some(cdup), Some(phys)) if phys == canonical => {
            crate::git::lexical_join_posix(root, cdup.trim())
        }
        _ => canonical,
    });
    let branch = clean(sections.next());
    // Porcelain is NUL-separated; strip only the newlines the sentinel
    // echoes added around it.
    let porcelain = sections.next().unwrap_or("").trim_matches('\n');
    let changes = parse_porcelain(porcelain);
    let conflict_op = if changes.iter().any(|c| c.status == "conflicted") {
        Some("other".into())
    } else {
        None
    };
    GitStatus {
        is_repo: true,
        branch,
        top_level,
        changes,
        conflict_op,
    }
}

/// Branch + ahead/behind of the remote workspace (see git::git_branch_status).
/// Same read-only git questions over the hardened `ssh_git` runner; a failed
/// call means "unknown" (not a repo, no commit yet, no upstream).
pub fn git_branch_status(root: &str) -> Result<GitBranchStatus, String> {
    validate_remote_path(root)?;
    let abbrev = ssh_git(root, &["rev-parse", "--abbrev-ref", "HEAD"]).ok();
    let detached = abbrev.as_deref().map(str::trim) == Some("HEAD");
    let short_head = if detached {
        ssh_git(root, &["rev-parse", "--short", "HEAD"]).ok()
    } else {
        None
    };
    let counts = if abbrev.is_some() && !detached {
        ssh_git(
            root,
            &["rev-list", "--left-right", "--count", "@{u}...HEAD"],
        )
        .ok()
    } else {
        None
    };
    Ok(branch_status_from(
        abbrev.as_deref(),
        short_head.as_deref(),
        counts.as_deref(),
    ))
}

pub fn git_diff_file(root: &str, path: &str, untracked: bool) -> Result<String, String> {
    validate_remote_path(root)?;
    // `path` is a repository-relative path, so it must NOT be absolute — use
    // the input validator (control chars only) and keep the explicit
    // relative/traversal guard below.
    validate_remote_input(path)?;
    if path.starts_with('/') || path.split('/').any(|part| part == "..") {
        return Err("git path is outside the repository".into());
    }
    if untracked {
        ssh_git(
            root,
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=all",
                "--no-index",
                "--",
                "/dev/null",
                path,
            ],
        )
    } else {
        ssh_git(
            root,
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=all",
                "HEAD",
                "--",
                path,
            ],
        )
    }
}

pub fn watch_stop() {
    watch_stop_flag().store(true, Ordering::SeqCst);
    // Bump the generation so any sleeping poll thread exits on wake even if
    // a new watch_start clears the stop flag before it checks.
    watch_generation().fetch_add(1, Ordering::SeqCst);
}

pub fn watch_start(app: AppHandle, root: &str) -> Result<(), String> {
    let session = current_session().ok_or_else(|| "no remote session".to_string())?;
    validate_remote_path(root)?;
    watch_stop();
    watch_stop_flag().store(false, Ordering::SeqCst);
    // The thread polls only while it owns the current generation; a stale
    // thread (sleeping through the stop-flag flip above) sees the bump and
    // exits instead of double-polling the old root forever.
    let my_generation = watch_generation().load(Ordering::SeqCst);
    let host = session.host;
    let root = root.to_string();
    let label = crate::windows::current_label();
    std::thread::spawn(move || {
        let _scope = crate::windows::enter(&label);
        let mut last = String::new();
        loop {
            if watch_stop_flag().load(Ordering::SeqCst)
                || watch_generation().load(Ordering::SeqCst) != my_generation
            {
                break;
            }
            let script = match ssh::watch_fingerprint_script(&root) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("Failed to build watch script: {}", e);
                    std::thread::sleep(std::time::Duration::from_millis(1500));
                    continue;
                }
            };
            match ssh_run(&host, &script) {
                Ok(fp) => {
                    // Structure-only deltas remount the explorer; content/git
                    // "status ticks" emit modify so the UI flashes / refreshes
                    // Changes without wiping the file tree scroll position.
                    if let Some(kind) = classify_remote_watch_delta(&last, &fp) {
                        crate::file_index::invalidate_for_kinds([kind]);
                        let _ = app.emit_to(
                            label.as_str(),
                            "watcher://changes",
                            vec![crate::watcher::FsChange {
                                path: root.clone(),
                                kind: kind.to_string(),
                                ignored: false,
                            }],
                        );
                    }
                    last = fp;
                }
                Err(_) => {
                    // Unreachable mid-session: emit nothing; next poll retries.
                }
            }
            std::thread::sleep(Duration::from_millis(1500));
        }
    });
    Ok(())
}

/// Map stored key types from known_hosts to SSH algorithm names.
/// OpenSSH 8.8+ does not offer ssh-rsa signatures, so an ssh-rsa entry
/// must map to rsa-sha2-512,rsa-sha2-256,ssh-rsa for compatibility.
pub(crate) fn map_stored_types_to_algorithms(stored: &[String]) -> Vec<String> {
    let mut algorithms = Vec::new();
    for t in stored {
        match t.as_str() {
            "ssh-rsa" => {
                // OpenSSH 8.8+ servers don't offer SHA-1 ssh-rsa signatures.
                // Map to SHA-2 variants first, then ssh-rsa as fallback.
                if !algorithms.contains(&"rsa-sha2-512".to_string()) {
                    algorithms.push("rsa-sha2-512".into());
                }
                if !algorithms.contains(&"rsa-sha2-256".to_string()) {
                    algorithms.push("rsa-sha2-256".into());
                }
                if !algorithms.contains(&"ssh-rsa".to_string()) {
                    algorithms.push("ssh-rsa".into());
                }
            }
            other => {
                if !algorithms.contains(&other.to_string()) {
                    algorithms.push(other.to_string());
                }
            }
        }
    }
    algorithms
}

/// Paths of this window's token files in the per-client remote cache
/// folder. A `None` field means that token is not available (or the files
/// could not be written), and the caller leaves that export out, the same
/// as when there is no token.
struct RemoteTokenPaths {
    /// Window-socket token (`SPARKDOWN_MCP_WINDOW_TOKEN`), one per window.
    window_token: Option<String>,
    /// Folder/routing token (`SPARKDOWN_MCP_TOKEN`), one per window.
    folder_token: Option<String>,
}

/// POSIX sh that checks the cache folders (see [`owned_dirs_prelude`]) and
/// writes the two token lines it reads from stdin to `wpath` and `fpath`
/// as new 0600 files.
fn token_files_script(levels: &[String], wpath: &str, fpath: &str) -> String {
    format!(
        "{prelude}IFS= read -r sd_w; IFS= read -r sd_f\n\
         rm -f -- {wp} {fp}\n\
         (set -C; printf %s \"$sd_w\" > {wp}) && (set -C; printf %s \"$sd_f\" > {fp})",
        prelude = owned_dirs_prelude(levels),
        wp = shell_quote(wpath),
        fp = shell_quote(fpath),
    )
}

/// Write the current window and folder tokens to owner-only files in the
/// per-client remote cache folder and return their paths, so
/// [`terminal_command`] puts only the paths on the ssh and tmux command
/// lines. The tokens travel on stdin; the remote shell reads them back with
/// `$(cat <path>)` when it starts.
fn stage_remote_tokens(session: &RemoteSession) -> Option<RemoteTokenPaths> {
    let label = crate::windows::current_label();
    let wtok = crate::mcp::window_socket_token(&label);
    let ftok = crate::windows::token_for_current_window(None);
    if wtok.is_none() && ftok.is_none() {
        return None;
    }
    let (sd_root, cache) = cache_levels(session);
    // One file pair per window, so windows on the same host keep their own.
    let suffix = if label == crate::windows::DEFAULT_LABEL {
        String::new()
    } else {
        format!("-{}", crate::windows::label_tag(&label))
    };
    let wpath = format!("{cache}/mcp{suffix}.wtok");
    let fpath = format!("{cache}/mcp{suffix}.ftok");
    // Unit tests check the command line without a real host.
    if !cfg!(test) {
        let one_line = |t: &Option<String>| t.as_deref().unwrap_or("").replace(['\n', '\r'], "");
        let stdin = format!("{}\n{}\n", one_line(&wtok), one_line(&ftok));
        let script = token_files_script(&[sd_root, cache], &wpath, &fpath);
        if ssh_run_stdin(&session.host, &script, Some(stdin.as_bytes())).is_err() {
            return None;
        }
    }
    Some(RemoteTokenPaths {
        window_token: wtok.map(|_| wpath),
        folder_token: ftok.map(|_| fpath),
    })
}

/// When a remote session is active, the embedded PTY runs `ssh -tt host`
/// (reattach tmux on the remote if a session name is provided).
pub fn terminal_command(
    cwd: Option<&str>,
    session_name: Option<&str>,
    launch: Option<&str>,
) -> Option<(CommandBuilder, &'static str)> {
    let sess = current_session()?;
    let dir = cwd.filter(|d| !d.is_empty()).unwrap_or(&sess.path);
    let launch = launch.filter(|s| !s.is_empty());
    let mut cmd = CommandBuilder::new("ssh");
    for opt in ssh::hostkey_check_options() {
        cmd.arg(opt);
    }
    // Reuse the session's SSH control (mux) connection so new terminals open
    // in channel-setup time instead of a full SSH handshake.
    for opt in mux_options() {
        cmd.arg(opt);
    }
    cmd.args([
        "-tt",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=8",
        // Keepalive so a dropped link tears the PTY down promptly instead of
        // hanging on a half-open channel.
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=2",
        "-o",
        "PreferredAuthentications=publickey",
        "-o",
        "PubkeyAuthentication=yes",
    ]);
    // When a host has stored keys, pin HostKeyAlgorithms to those stored
    // types to restrict negotiation to pinned algorithms.
    let stored_algos = hostkey::stored_key_types_for(&sess.host);
    if !stored_algos.is_empty() {
        let algorithms = map_stored_types_to_algorithms(&stored_algos);
        cmd.arg("-o");
        cmd.arg(format!("HostKeyAlgorithms={}", algorithms.join(",")));
    }
    for a in ssh::destination_args(&sess.host).ok()? {
        cmd.arg(a);
    }
    // Export the per-workspace env INSIDE the pane's command. A session made
    // on an already-running remote tmux server does NOT inherit the vars
    // exported before `tmux` (only the server's global env +
    // update-environment), so without this a second workspace's terminals
    // would see the first's SPARKDOWN_CONTEXT / miss SPARKDOWN_MCP. Unlike
    // `tmux -e` this works below tmux 3.2. The outer exports still cover the
    // non-tmux fallback shell. `=name` (below) forces exact target matching so
    // set-option can't hit a same-prefixed session.
    // Write the window and folder tokens to owner-only files once, up
    // front. The command lines below carry only the file paths; the remote
    // shell reads each token back with `$(cat <path>)`.
    let staged_tokens = stage_remote_tokens(&sess);
    let pane_env = {
        let mut f = String::new();
        if let Some(ctx) = context_dir_for(dir) {
            f.push_str(&format!("export SPARKDOWN_CONTEXT={}; ", shell_quote(&ctx)));
        }
        if let Some(sock) = remote_mcp_socket() {
            f.push_str(&format!("export SPARKDOWN_MCP={}; ", shell_quote(&sock)));
            // Per-session secret for the window socket's sparkdown_hello.
            // Read from its owner-only file when the shell starts.
            if let Some(ref paths) = staged_tokens {
                if let Some(ref wpath) = paths.window_token {
                    f.push_str(&format!(
                        "export {}=\"$(cat {} 2>/dev/null)\"; ",
                        crate::mcp::WINDOW_TOKEN_ENV,
                        shell_quote(wpath)
                    ));
                }
            }
        }
        if let Some(ref paths) = staged_tokens {
            if let Some(ref tpath) = paths.folder_token {
                f.push_str(&format!(
                    "export {}=\"$(cat {} 2>/dev/null)\"; ",
                    crate::mcp::TOKEN_ENV,
                    shell_quote(tpath)
                ));
            }
        }
        f
    };
    let (remote, mode) = match session_name.filter(|s| !s.is_empty()) {
        Some(name) => {
            let safe: String = name
                .chars()
                .map(|c| {
                    if c.is_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            // Chained after new-session (re-applied on every `-A` reattach),
            // both scoped to this exact session, never `-g`: detach-on-destroy
            // so `exit` closes the tab, and `status off` because the pane
            // header already names the terminal (as in terminal.rs).
            let body = match launch {
                Some(cmd_str) => {
                    // No `tmux -e` (that needs tmux >= 3.2): have tmux run a
                    // POSIX sh that exports the pane env + launch var then
                    // execs the wrapper, so agent-chip persistence works on
                    // older tmux too. The same one-liner is the non-tmux
                    // fallback after `||`.
                    let inner = format!(
                        "{pane_env}export SPARKDOWN_LAUNCH={}; {}",
                        shell_quote(cmd_str),
                        agent_wrap()
                    );
                    format!(
                        "command -v tmux >/dev/null 2>&1 && tmux new-session -A -s {name} -- /bin/sh -c {q} \\; set-option -t ={name}: detach-on-destroy on \\; set-option -t ={name}: status off || ({inner})",
                        name = shell_quote(&safe),
                        q = shell_quote(&inner),
                        inner = inner,
                    )
                }
                None => {
                    let inner = format!("{pane_env}exec ${{SHELL:-/bin/sh}} -l");
                    format!(
                        "command -v tmux >/dev/null 2>&1 && tmux new-session -A -s {name} -- /bin/sh -c {q} \\; set-option -t ={name}: detach-on-destroy on \\; set-option -t ={name}: status off || exec ${{SHELL:-/bin/sh}} -l",
                        name = shell_quote(&safe),
                        q = shell_quote(&inner),
                    )
                }
            };
            (format!("cd {} && ({body})", shell_quote(dir)), "tmux")
        }
        None => {
            let body = match launch {
                Some(cmd_str) => format!(
                    "export SPARKDOWN_LAUNCH={}; {}",
                    shell_quote(cmd_str),
                    agent_wrap()
                ),
                None => "exec ${SHELL:-/bin/sh} -l".to_string(),
            };
            (format!("cd {} && {body}", shell_quote(dir)), "shell")
        }
    };
    // Agent context bridge, same contract as the local PTY (terminal.rs):
    // agents in this shell read $SPARKDOWN_CONTEXT/context.json. Exported
    // before tmux so a new tmux session inherits it.
    let remote = match context_dir_for(dir) {
        Some(ctx) => format!("export SPARKDOWN_CONTEXT={}; {remote}", shell_quote(&ctx)),
        None => remote,
    };
    // MCP gate, same as the local PTY: agents (and the remote shim) reach the
    // app only where this names a live socket — here the reverse-forwarded
    // one. Unset when the forward is down, so they fall back to the bridge.
    let remote = match remote_mcp_socket() {
        Some(sock) => {
            // Also export the per-session window token (used by the shim to
            // send to the forwarded socket) in the non-tmux fallback
            // shell, read from its owner-only file.
            let mut head = format!("export SPARKDOWN_MCP={}; ", shell_quote(&sock));
            if let Some(ref paths) = staged_tokens {
                if let Some(ref wpath) = paths.window_token {
                    head.push_str(&format!(
                        "export {}=\"$(cat {} 2>/dev/null)\"; ",
                        crate::mcp::WINDOW_TOKEN_ENV,
                        shell_quote(wpath)
                    ));
                }
            }
            format!("{head}{remote}")
        }
        None => remote,
    };
    // The login shell may be fish or csh/tcsh: hand it the same fixed
    // base64 command as every other remote call (see
    // `ssh::login_shell_command`), and /bin/sh runs the script. The terminal
    // keeps its TTY: `exec` and `eval` don't touch stdin.
    cmd.arg(ssh::login_shell_command(&remote));
    Some((cmd, mode))
}

// --- Remote MCP (phase 4): the app's socket, reverse-forwarded over SSH ------

/// POSIX shell script installed on the remote as the agents' stdio MCP
/// server; it bridges to the forwarded socket (see the file's header).
pub(crate) const REMOTE_SHIM_SCRIPT: &str = include_str!("mcp_shim.sh");

/// Live reverse-forward socket per window (label → remote socket path).
static REMOTE_MCP: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

/// The current window's slot, behind a guard that reads/writes it like the
/// old single `Option`.
struct RemoteMcpSlot {
    label: String,
    map: std::sync::MutexGuard<'static, HashMap<String, String>>,
}

impl RemoteMcpSlot {
    fn take(&mut self) -> Option<String> {
        self.map.remove(&self.label)
    }
    fn set(&mut self, v: Option<String>) {
        match v {
            Some(v) => {
                self.map.insert(self.label.clone(), v);
            }
            None => {
                self.map.remove(&self.label);
            }
        }
    }
    fn get(&self) -> Option<String> {
        self.map.get(&self.label).cloned()
    }
}

fn remote_mcp_slot() -> RemoteMcpSlot {
    RemoteMcpSlot {
        label: crate::windows::current_label(),
        map: REMOTE_MCP
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    }
}

/// The current window's remote socket path while its reverse forward is
/// live, else None.
pub fn remote_mcp_socket() -> Option<String> {
    remote_mcp_slot().get()
}

fn remote_cache_dir(session: &RemoteSession) -> String {
    client_cache_dir(session)
}

/// Where the forwarded socket lands on the remote (per-user, 0700 dir).
pub fn remote_mcp_socket_path(session: &RemoteSession) -> String {
    // One forward per window (#61): windows on the same host get their own.
    let label = crate::windows::current_label();
    if label == crate::windows::DEFAULT_LABEL {
        format!("{}/mcp.sock", remote_cache_dir(session))
    } else {
        format!(
            "{}/mcp-{}.sock",
            remote_cache_dir(session),
            crate::windows::label_tag(&label)
        )
    }
}

/// The shim script's path on the remote — what agent configs point at.
pub fn remote_mcp_shim_path(session: &RemoteSession) -> String {
    format!("{}/mcp-shim", remote_cache_dir(session))
}

/// `ssh` arguments (after the mux options) that ask the live control (mux)
/// connection to open, or cancel, the reverse Unix-socket forward
/// `remote_sock` → `local_sock`.
pub(crate) fn forward_args(
    host: &str,
    remote_sock: &str,
    local_sock: &str,
    cancel: bool,
) -> Vec<String> {
    let mut v = vec![
        "-O".into(),
        if cancel { "cancel" } else { "forward" }.into(),
        "-R".into(),
        format!("{remote_sock}:{local_sock}"),
    ];
    // An invalid host never gets here (connect validated it); fall back to
    // the raw string only for the unit test's plain alias.
    v.extend(ssh::destination_args(host).unwrap_or_else(|_| vec![host.into()]));
    v
}

/// Install the shim on the remote and reverse-forward the local MCP socket
/// to it over the session's SSH control (mux) connection. Returns the remote
/// socket path.
pub fn mcp_forward_start(session: &RemoteSession, local_sock: &Path) -> Result<String, String> {
    if session.home.is_empty() {
        return Err("remote home directory unknown".into());
    }
    let opts = mux_options();
    if opts.is_empty() {
        return Err("SSH multiplexing is unavailable on this platform".into());
    }
    let sock = remote_mcp_socket_path(session);
    let shim = remote_mcp_shim_path(session);
    // 1. Private dir (checked like the context dirs), fresh shim, and no
    //    stale socket file (sshd refuses to bind over one unless
    //    StreamLocalBindUnlink is set).
    let (sd_root, cache) = cache_levels(session);
    let setup = format!(
        "{prelude}rm -f -- {s} {sh}\n(set -C; cat > {sh}) && chmod 700 -- {sh}",
        prelude = owned_dirs_prelude(&[sd_root, cache]),
        s = shell_quote(&sock),
        sh = shell_quote(&shim),
    );
    ssh_run_stdin(&session.host, &setup, Some(REMOTE_SHIM_SCRIPT.as_bytes()))?;
    // 2. Cancel any forward for this exact spec first. A previous run that
    //    quit without disconnecting can leave the `-R` forward registered on
    //    a still-warm ControlPersist mux; the mux answers a duplicate
    //    `-O forward` with "already forwarded" WITHOUT re-listening on the
    //    (now-deleted) socket, so the remote MCP would be silently offline.
    //    Best effort — "cancel" of a missing forward just errors and is fine.
    let _ = crate::proc::command("ssh")
        .args(&opts)
        .args(forward_args(
            &session.host,
            &sock,
            &local_sock.to_string_lossy(),
            true,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    // 3. Ask the control (mux) connection (kept warm by ControlPersist) to
    //    add the forward.
    let out = crate::proc::command("ssh")
        .args(&opts)
        .args(forward_args(
            &session.host,
            &sock,
            &local_sock.to_string_lossy(),
            false,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run ssh: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ssh -O forward failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    // 4. A success exit from the mux is not proof the remote actually bound
    //    the socket (see the stale-forward case above), so confirm it is a
    //    listening socket before advertising it to agents.
    let listening = ssh_run(
        &session.host,
        &format!("test -S {} && printf ok", shell_quote(&sock)),
    )
    .map(|s| s.trim() == "ok")
    .unwrap_or(false);
    if !listening {
        return Err(
            "reverse MCP forward reported success but no listening socket appeared on the remote"
                .into(),
        );
    }
    remote_mcp_slot().set(Some(sock.clone()));
    Ok(sock)
}

/// Cancel the forward and remove the socket + shim on the remote. Best effort.
pub fn mcp_forward_stop(session: &RemoteSession) {
    let Some(sock) = remote_mcp_slot().take() else {
        return;
    };
    if let Some(local) = crate::mcp::running_socket_path() {
        let _ = crate::proc::command("ssh")
            .args(mux_options())
            .args(forward_args(
                &session.host,
                &sock,
                &local.to_string_lossy(),
                true,
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let shim = remote_mcp_shim_path(session);
    let _ = ssh_run(
        &session.host,
        &format!("rm -f {} {}", shell_quote(&sock), shell_quote(&shim)),
    );
}

/// Run `cmd` in the remote user's interactive login shell (so agent binaries
/// on a profile-only PATH resolve). Used for `mcp add` / `mcp remove`.
/// Marker the remote watchdog prints when it stopped the agent CLI.
const CLI_TIMEOUT_MARK: &str = "__SD_CLI_TIMEOUT__";

/// Run an agent CLI command line on the remote host (#49): not in an
/// interactive shell (that prints job-control noise without a tty), with
/// `bin` resolved on the login, then the interactive, shell's PATH, stdin
/// closed, and a watchdog that stops it after `timeout`. Returns how it
/// ended, with its own stderr and exit code.
pub fn run_agent_cli(
    cmd_line: &str,
    bin: &str,
    timeout: std::time::Duration,
) -> Result<crate::mcp::CliOutcome, String> {
    let session = current_session().ok_or_else(|| "no remote session".to_string())?;
    let (code, stdout, stderr) = ssh_run_status(
        &session.host,
        &remote_agent_cli_script(cmd_line, bin, timeout.as_secs()),
    )?;
    if stderr.contains(CLI_TIMEOUT_MARK) {
        return Ok(crate::mcp::CliOutcome::TimedOut);
    }
    Ok(crate::mcp::CliOutcome::Exited {
        code: Some(code),
        stdout,
        stderr: strip_job_noise(&stderr),
    })
}

/// Drop the shell's own job-termination reports from agent-CLI stderr, so
/// they never reach a user-facing error. When the watchdog subshell is
/// stopped after the CLI exits, macOS `/bin/sh` (bash) may print e.g.
/// `/bin/sh: line 14:  2629 Terminated: 15  ( sleep 20; ... )`; other shells
/// print `Terminated`, `[1]+ Terminated ...` or `zsh: terminated ...`.
/// Only lines whose message (after an optional `<shell>: [line N:]` prefix,
/// job number and pid) starts with `Terminated`/`terminated` are removed.
pub(crate) fn strip_job_noise(stderr: &str) -> String {
    fn is_noise(line: &str) -> bool {
        let mut rest = line.trim();
        // `<shell>: ` and `line N: ` prefixes.
        for _ in 0..2 {
            if let Some((head, tail)) = rest.split_once(": ") {
                let h = head.trim();
                let shellish = !h.is_empty()
                    && !h.contains(char::is_whitespace)
                    && (h.ends_with("sh") || h.contains('/'));
                let lineno = h
                    .strip_prefix("line ")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
                if shellish || lineno {
                    rest = tail.trim_start();
                    continue;
                }
            }
            break;
        }
        // `[1]+ ` job number, then a pid.
        if let Some(r) = rest.strip_prefix('[') {
            if let Some((n, tail)) = r.split_once(']') {
                if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) {
                    rest = tail.trim_start_matches(['+', '-']).trim_start();
                }
            }
        }
        let pid_end = rest.bytes().take_while(u8::is_ascii_digit).count();
        if pid_end > 0 && rest[pid_end..].starts_with(char::is_whitespace) {
            rest = rest[pid_end..].trim_start();
        }
        let Some(after) = rest
            .strip_prefix("Terminated")
            .or_else(|| rest.strip_prefix("terminated"))
        else {
            return false;
        };
        after.is_empty() || after.starts_with(char::is_whitespace) || after.starts_with(": 15")
    }
    let kept: Vec<&str> = stderr.lines().filter(|l| !is_noise(l)).collect();
    let mut out = kept.join("\n");
    if stderr.ends_with('\n') && !out.is_empty() {
        out.push('\n');
    }
    out
}

/// POSIX sh for [`run_agent_cli`]. The PATH probes discard their stderr
/// and take PATH after a marker, so rc output cannot corrupt it. With
/// `setsid` (Linux) the CLI gets its own process group and the watchdog
/// kills the whole group; without it (macOS), the CLI and its children.
/// The signal traps are cleared while the watchdog is forked, so the stop sent
/// when the CLI exits early cannot be swallowed by a handler the watchdog
/// inherited before it finished starting (that left the script waiting out
/// the whole timer and reporting a timeout).
pub(crate) fn remote_agent_cli_script(cmd_line: &str, bin: &str, secs: u64) -> String {
    let bin = shell_quote(bin);
    format!(
        // Private per-run cwd. Agent CLIs scan `cwd` for project config, so
        // a `cd /tmp` on a shared remote lets any other local account on
        // that host place `.mcp.json` etc. for this CLI to load.
        // `mktemp -d` creates a unique mode-0700 directory under TMPDIR
        // (POSIX; present on every remote host we support); the trailing
        // template keeps GNU and BSD mktemp happy. We fall back to the
        // login dir only if the private dir cannot be created at all.
        "sd_cwd=$(mktemp -d \"${{TMPDIR:-/tmp}}/sparkdown-cli-XXXXXXXX\" 2>/dev/null)\n\
         if [ -n \"$sd_cwd\" ]; then cd \"$sd_cwd\" || cd; else cd; fi\n\
         sd_rm_cwd() {{ [ -n \"$sd_cwd\" ] && rm -rf \"$sd_cwd\" 2>/dev/null; }}\n\
         trap sd_rm_cwd EXIT INT TERM HUP\n\
         sd_probe() {{ \"${{SHELL:-/bin/sh}}\" \"$1\" 'printf \"\\n__SD_PATH__%s\\n\" \"$PATH\"' </dev/null 2>/dev/null | sed -n 's/^__SD_PATH__//p' | tail -n 1; }}\n\
         for sd_m in -lc -lic; do\n\
         command -v {bin} >/dev/null 2>&1 && break\n\
         sd_p=$(sd_probe $sd_m); [ -n \"$sd_p\" ] && PATH=$sd_p && export PATH\n\
         done\n\
         sd_d=\"${{TMPDIR:-/tmp}}/.sparkdown-cli-$$.d\"\n\
         sd_n=0\n\
         while ! (umask 077; mkdir -- \"$sd_d\") 2>/dev/null; do\n\
         sd_n=$((sd_n + 1))\n\
         if [ \"$sd_n\" -ge 32 ]; then echo {CLI_TIMEOUT_MARK} >&2; exit 124; fi\n\
         sd_d=\"${{TMPDIR:-/tmp}}/.sparkdown-cli-$$.$sd_n.d\"\n\
         done\n\
         sd_t=\"$sd_d/t\"\n\
         if command -v setsid >/dev/null 2>&1; then sd_g=1; setsid {cmd_line} </dev/null & else sd_g=; {cmd_line} </dev/null & fi\n\
         sd_c=$!\n\
         sd_kill() {{ if [ -n \"$sd_g\" ]; then kill -$1 -$sd_c; else pkill -$1 -P $sd_c; kill -$1 $sd_c; fi; }} 2>/dev/null\n\
         trap - INT TERM HUP\n\
         ( sleep {secs}; (set -C; umask 077; : > \"$sd_t\") 2>/dev/null; sd_kill TERM; sleep 2; sd_kill KILL ) </dev/null >/dev/null 2>&1 &\n\
         sd_w=$!\n\
         trap sd_rm_cwd INT TERM HUP\n\
         wait $sd_c; sd_s=$?\n\
         kill $sd_w 2>/dev/null; wait $sd_w 2>/dev/null\n\
         if [ -e \"$sd_t\" ]; then rm -f -- \"$sd_t\"; rmdir -- \"$sd_d\" 2>/dev/null; echo {CLI_TIMEOUT_MARK} >&2; exit 124; fi\n\
         rmdir -- \"$sd_d\" 2>/dev/null\n\
         exit $sd_s"
    )
}

/// Contents of `<remote home>/<rel>`, or None if absent / unreadable.
pub fn read_home_file(rel: &str) -> Option<String> {
    let session = current_session()?;
    if session.home.is_empty() {
        return None;
    }
    let path = format!("{}/{rel}", session.home.trim_end_matches('/'));
    validate_remote_path(&path).ok()?;
    ssh_run(
        &session.host,
        &format!("cat {} 2>/dev/null", shell_quote(&path)),
    )
    .ok()
}

/// Absolute path of `<remote home>/<rel>`, validated.
fn home_path(session: &RemoteSession, rel: &str) -> Result<String, String> {
    if session.home.is_empty() {
        return Err("the remote home directory is unknown".into());
    }
    let path = format!("{}/{rel}", session.home.trim_end_matches('/'));
    validate_remote_path(&path)?;
    Ok(path)
}

/// POSIX sh: print a status line for `path`, then (only on `__SD_OK__`) its
/// contents. `__SD_NF__` means nothing exists at the path (not even a
/// dangling link); the other states are those of `read_file`.
fn read_for_edit_script(path: &str) -> String {
    format!(
        "if [ ! -e {p} ] && [ ! -L {p} ]; then echo __SD_NF__; \
         elif [ -d {p} ]; then echo __SD_DIR__; \
         elif [ ! -f {p} ]; then echo __SD_BAD__; \
         else s=$(wc -c < {p}); if [ \"$s\" -gt {max} ]; then echo __SD_BIG__ \"$s\"; \
         else echo __SD_OK__; cat -- {p}; fi; fi",
        p = shell_quote(path),
        max = MAX_REMOTE_FILE_BYTES
    )
}

/// `<remote home>/<rel>` for a read-modify-write: `Ok(None)` when the file
/// does not exist, an error when it exists but cannot be read as UTF-8 text
/// (so the caller never mistakes an unreadable file for a missing one and
/// overwrites it).
pub fn read_home_file_for_edit(rel: &str) -> Result<Option<String>, String> {
    let session = current_session().ok_or_else(|| "no remote session".to_string())?;
    let path = home_path(&session, rel)?;
    let raw = ssh_run_bytes(&session.host, &read_for_edit_script(&path), None)?;
    if raw.starts_with(b"__SD_NF__") {
        return Ok(None);
    }
    parse_read_payload(&raw, &path)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// POSIX sh: create the parent dir owner-only if missing, and an empty
/// owner-only file if nothing exists at `path`, so the atomic write that
/// follows (which keeps an existing file's mode) yields 0600. Existing dirs
/// and files keep their permissions.
fn prepare_private_file_script(path: &str, parent: &str) -> String {
    format!(
        "umask 077 && mkdir -p -- {d} && {{ [ -e {p} ] || [ -L {p} ] || : > {p}; }}",
        d = shell_quote(parent),
        p = shell_quote(path)
    )
}

/// Replace `<remote home>/<rel>` with `content` (atomic, size-checked via
/// `write_file`). A missing parent directory / file is created owner-only.
pub fn write_home_file(rel: &str, content: &str) -> Result<(), String> {
    let session = current_session().ok_or_else(|| "no remote session".to_string())?;
    let path = home_path(&session, rel)?;
    let parent = Path::new(&path)
        .parent()
        .and_then(|p| p.to_str())
        .ok_or("the remote path has no parent directory")?
        .to_string();
    ssh_run(&session.host, &prepare_private_file_script(&path, &parent))?;
    write_file(&path, content).map_err(|e| e.to_string())
}

pub fn tmux_sessions(prefix: &str) -> Vec<String> {
    let Some(sess) = current_session() else {
        return vec![];
    };
    let Ok(out) = ssh_run(
        &sess.host,
        "tmux list-sessions -F '#{session_name}' 2>/dev/null",
    ) else {
        return vec![];
    };
    out.lines()
        .filter(|l| l.starts_with(prefix))
        .map(str::to_string)
        .collect()
}

pub fn tmux_send_keys(session: &str, text: &str) -> Result<(), String> {
    let sess = current_session().ok_or_else(|| "no remote session".to_string())?;
    // `=session` forces an exact target match so keys can't land in a
    // same-prefixed session's active pane (e.g. sd-..-1 vs sd-..-10).
    let cmd = format!(
        "tmux send-keys -t ={}: -l -- {}",
        shell_quote(session),
        shell_quote(text)
    );
    ssh_run(&sess.host, &cmd).map(|_| ())
}

/// Run one tmux command (argv after `tmux`) on the remote host.
pub fn tmux_run(argv: &[String]) -> Result<(), String> {
    let sess = current_session().ok_or_else(|| "no remote session".to_string())?;
    let mut cmd = String::from("tmux");
    for a in argv {
        cmd.push(' ');
        cmd.push_str(&shell_quote(a));
    }
    ssh_run(&sess.host, &cmd).map(|_| ())
}

/// Shells (and tmux itself): a pane showing one of these is idle.
const IDLE_PANE_COMMANDS: &[&str] = &[
    "bash", "zsh", "sh", "dash", "fish", "ksh", "mksh", "tcsh", "csh", "nu", "login", "tmux",
];

/// `tmux list-panes -a -F '#{session_name} #{pane_current_command}'` output
/// → the programs running in the panes of `sessions` (idle shells left out).
pub(crate) fn busy_pane_commands(out: &str, sessions: &[String]) -> Vec<String> {
    out.lines()
        .filter_map(|line| {
            let (session, command) = line.split_once(' ')?;
            let command = command.trim().trim_start_matches('-');
            let ours = sessions.iter().any(|s| s == session);
            (ours && !command.is_empty() && !IDLE_PANE_COMMANDS.contains(&command))
                .then(|| command.to_string())
        })
        .collect()
}

/// The programs running in these tmux sessions on the window's host. One
/// tmux call, valid in POSIX shells and fish; no tmux server = nothing.
pub fn tmux_busy_commands(sessions: &[String]) -> Result<Vec<String>, String> {
    let Some(sess) = current_session() else {
        return Ok(vec![]);
    };
    let out = ssh_run(
        &sess.host,
        "tmux list-panes -a -F '#{session_name} #{pane_current_command}' 2>/dev/null; true",
    )?;
    Ok(busy_pane_commands(&out, sessions))
}

pub fn tmux_kill_session(session: &str) -> Result<(), String> {
    let Some(sess) = current_session() else {
        return Ok(());
    };
    // `=session` forces an exact target match so we can't kill a same-prefixed
    // session (e.g. sd-..-1 vs sd-..-10).
    let cmd = format!("tmux kill-session -t ={} 2>/dev/null", shell_quote(session));
    let _ = ssh_run(&sess.host, &cmd);
    Ok(())
}

/// The shell line that makes tmux on the host draw `session` again on every
/// client attached to it.
fn tmux_redraw_command(session: &str) -> String {
    format!(
        "tmux list-clients -t ={} -F '#{{client_name}}' 2>/dev/null | while IFS= read -r c; do tmux refresh-client -t \"$c\" 2>/dev/null; done",
        shell_quote(session)
    )
}

pub fn tmux_redraw_session(session: &str) -> Result<(), String> {
    let Some(sess) = current_session() else {
        return Ok(());
    };
    let _ = ssh_run(&sess.host, &tmux_redraw_command(session));
    Ok(())
}

/// Serializes tests that touch the process-global remote session. Shared
/// with commands.rs tests: a session left set (even briefly) reroutes local
/// read_file/list_directory through the remote transport mid-test.
#[cfg(test)]
pub(crate) static TEST_SESSION_LOCK: SessionLock = SessionLock::new();

/// A lock for tests whose guard still comes out of lock() when an earlier
/// holder panicked. A std Mutex stays marked as poisoned after that, so every
/// later test that called .lock().unwrap() failed on the unwrap too: one failing
/// test showed up as 20 or more, and the first panic was far above the end of
/// the log. lock() keeps the std signature, so callers keep writing
/// .lock().unwrap(), and it never returns an error.
#[cfg(test)]
pub(crate) struct SessionLock(Mutex<()>);

#[cfg(test)]
impl SessionLock {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(()))
    }

    pub(crate) fn lock(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, ()>> {
        Ok(self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[cfg(test)]
mod tests {
    use super::ssh::{
        classify_remote_watch_delta, parse_ssh_config, split_watch_fingerprint, ssh_argv,
    };
    use super::*;

    use super::TEST_SESSION_LOCK as TEST_LOCK;

    #[test]
    fn remote_connect_clears_the_editor_snapshot_before_starting_the_forward() {
        let source = include_str!("mod.rs");
        let start = source.find("pub async fn remote_connect(").unwrap();
        let body = &source[start..];
        let end = body.find("\n}\n").unwrap();
        let body = &body[..end];
        let clear = body.find(concat!("clear_window_", "snapshot(&label)"));
        let forward = body
            .find(concat!("mcp_forward_", "start(&session"))
            .unwrap();
        assert!(clear.is_some_and(|at| at < forward));
    }

    #[test]
    fn a_panic_while_holding_the_session_lock_does_not_fail_later_lockers() {
        let lock = std::sync::Arc::new(SessionLock::new());
        let holder = lock.clone();
        let panicked = std::thread::spawn(move || {
            let _guard = holder.lock().unwrap();
            panic!("a test failed while it held the session lock");
        })
        .join();
        assert!(panicked.is_err());
        assert!(lock.0.is_poisoned(), "the panic marked the inner lock");
        let guard = lock.lock();
        assert!(guard.is_ok(), "a later test still gets the lock");
        drop(guard);
        assert!(
            lock.lock().is_ok(),
            "and gets it again after the first one is released"
        );
    }

    #[test]
    fn the_redraw_line_targets_exactly_one_session_and_each_of_its_clients() {
        let line = tmux_redraw_command("sd-ab12-bash-1");
        assert!(line.starts_with("tmux list-clients -t ="), "{line}");
        assert!(line.contains("sd-ab12-bash-1"), "{line}");
        assert!(line.contains("-F '#{client_name}'"), "{line}");
        assert!(line.contains("refresh-client -t \"$c\""), "{line}");
    }

    #[test]
    fn busy_pane_commands_lists_only_this_windows_running_programs() {
        let out = "sd-aaaa-bash-1 sleep\n\
                   sd-aaaa-bash-2 bash\n\
                   sd-aaaa-bash-3 -fish\n\
                   sd-bbbb-bash-1 vim\n\
                   sd-aaaa-bash-4 grok\n";
        let ours = vec![
            "sd-aaaa-bash-1".to_string(),
            "sd-aaaa-bash-2".to_string(),
            "sd-aaaa-bash-3".to_string(),
            "sd-aaaa-bash-4".to_string(),
        ];
        assert_eq!(busy_pane_commands(out, &ours), vec!["sleep", "grok"]);
        assert!(busy_pane_commands("", &ours).is_empty());
        assert!(busy_pane_commands(out, &[]).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn agent_cli_script_creates_exclusive_temp_directory() {
        use std::os::unix::fs::PermissionsExt;
        // Verify the watchdog marker directory is created with mode 0700 by
        // running the script and polling for the directory to appear.
        let test_tmp = std::env::temp_dir().join(format!("sd-test-{}", std::process::id()));
        std::fs::create_dir_all(&test_tmp).unwrap();
        // Use a script that stays alive briefly so the directory persists.
        let script = remote_agent_cli_script("sleep 0.5", "sleep", 2);
        let script_path = test_tmp.join("agent-cli.sh");
        std::fs::write(&script_path, &script).unwrap();
        // Run in background so we can poll for the directory.
        let mut child = crate::proc::command("sh")
            .arg(&script_path)
            .env("TMPDIR", &test_tmp)
            .spawn()
            .expect("script should start");
        // Poll for the marker directory to appear.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let marker_dir = loop {
            if let Ok(entries) = std::fs::read_dir(&test_tmp) {
                if let Some(dir) = entries.filter_map(|e| e.ok()).map(|e| e.path()).find(|p| {
                    p.file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .starts_with(".sparkdown-cli-")
                }) {
                    break dir;
                }
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("marker dir did not appear within timeout");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let mode = std::fs::metadata(&marker_dir)
            .expect("marker dir should exist")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "marker dir mode should be 0700");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&test_tmp);
    }

    /// The marker write must refuse an existing path instead of truncating
    /// it. A `mkdir` stand-in leaves a link named `t` inside the new
    /// directory; the watchdog fires, and the file the link names must keep
    /// its contents.
    #[cfg(unix)]
    #[test]
    fn agent_cli_marker_write_does_not_follow_an_existing_link() {
        let root = std::env::temp_dir().join(format!("sd-marker-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        let tmpdir = root.join("tmp");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&tmpdir).unwrap();
        let target = root.join("target.txt");
        std::fs::write(&target, "keep me\n").unwrap();
        let wrapper = bin.join("mkdir");
        crate::user_run::write_exec_script(&wrapper, &format!(
                "#!/bin/sh\n/bin/mkdir \"$@\" || exit $?\nfor a; do d=$a; done\nln -s {} \"$d/t\"\n",
                target.display()
            ));
        let script_path = root.join("agent-cli.sh");
        std::fs::write(&script_path, remote_agent_cli_script("sleep 4", "sleep", 1)).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = crate::proc::command("sh")
            .arg(&script_path)
            .env("TMPDIR", &tmpdir)
            .env("PATH", path)
            .output()
            .expect("script runs");
        assert_eq!(out.status.code(), Some(124), "{out:?}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "keep me\n",
            "the file behind the link must not be truncated"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    const SAMPLE: &str = r#"
# comment
Host github.com
  HostName github.com
  User git
  IdentityFile ~/.ssh/id_ed25519

Host *
  ForwardAgent yes
  IdentityFile ~/.ssh/id_ed25519

Host dev box.internal
  HostName 10.0.0.5
  User ubuntu
  IdentityFile ~/.ssh/dev

Host passwordbox
  HostName 10.0.0.9
  PreferredAuthentications password
  PubkeyAuthentication no

Host kbd
  PreferredAuthentications keyboard-interactive,password

Host mixed
  PreferredAuthentications publickey,password
  IdentityFile ~/.ssh/id_ed25519

Host *.example.com
  User deploy
"#;

    #[test]
    fn parse_lists_concrete_hosts_skips_wildcards() {
        let hosts = parse_ssh_config(SAMPLE);
        let aliases: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        assert!(aliases.contains(&"github.com"));
        assert!(aliases.contains(&"dev"));
        assert!(aliases.contains(&"box.internal"));
        assert!(aliases.contains(&"passwordbox"));
        assert!(aliases.contains(&"kbd"));
        assert!(aliases.contains(&"mixed"));
        assert!(!aliases.iter().any(|a| a.contains('*')));
        assert_eq!(
            hosts
                .iter()
                .find(|h| h.alias == "dev")
                .unwrap()
                .user
                .as_deref(),
            Some("ubuntu")
        );
    }

    #[test]
    fn parse_flags_password_only() {
        let hosts = parse_ssh_config(SAMPLE);
        assert!(
            hosts
                .iter()
                .find(|h| h.alias == "passwordbox")
                .unwrap()
                .password_only
        );
        assert!(
            hosts
                .iter()
                .find(|h| h.alias == "kbd")
                .unwrap()
                .password_only
        );
        assert!(
            !hosts
                .iter()
                .find(|h| h.alias == "mixed")
                .unwrap()
                .password_only
        );
        assert!(
            !hosts
                .iter()
                .find(|h| h.alias == "dev")
                .unwrap()
                .password_only
        );
        assert!(
            !hosts
                .iter()
                .find(|h| h.alias == "github.com")
                .unwrap()
                .password_only
        );
    }

    #[test]
    fn parse_equals_and_quotes() {
        let hosts = parse_ssh_config("Host x\n  HostName=\"example.com\"\n  User = me\n");
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].hostname.as_deref(), Some("example.com"));
        assert_eq!(hosts[0].user.as_deref(), Some("me"));
    }

    #[test]
    fn shell_quote_wraps_and_escapes() {
        assert_eq!(shell_quote("abc"), "'abc'");
        // POSIX quoting of a'b uses nested single quotes and a backslash.
        assert_eq!(
            shell_quote("a'b").as_bytes(),
            [39, b'a', 39, b'\\', 39, 39, b'b', 39]
        );
        assert_eq!(shell_quote("/home/u/proj"), "'/home/u/proj'");
    }

    #[test]
    fn detect_agent_probe_exits_zero_when_last_bin_missing() {
        // Regression: the for-loop's exit status is the last `command -v`.
        // Without a trailing `true`, ssh_run treated that as failure and
        // detect_agents reported zero agents even when earlier bins existed.
        let missing = "sparkdown-no-such-agent-bin-xyzzy";
        let script = detect_agent_probe_inner(&["ls", missing]);
        assert!(
            script.trim_end().ends_with("; true"),
            "probe must force exit 0: {script}"
        );
        let out = crate::proc::command("sh")
            .arg("-c")
            .arg(&script)
            .output()
            .expect("sh");
        assert!(
            out.status.success(),
            "probe exit {:?}; stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        let found: Vec<&str> = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(found, vec!["ls"]);
    }

    /// The probe as `/bin/sh` runs it on the host, with `$SHELL` set to
    /// a stand-in that prints the loop it was handed.
    #[cfg(unix)]
    fn probe_with_shell(shell_name: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join(shell_name);
        crate::user_run::write_exec_script(&fake, "#!/bin/sh\nprintf '%s\\n' \"$2\"\n");
        let out = crate::proc::command("sh")
            .arg("-c")
            .arg(detect_agent_probe(&["claude", "grok"]))
            .env("SHELL", &fake)
            .output()
            .expect("sh");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Runs `agent_wrap()` under sh with $SHELL set to a stub login shell that
    /// prints its `-c` body to stderr, then (as `bash`) runs it with sh and
    /// prints LOGIN when asked for a login shell.
    #[cfg(unix)]
    fn launch_with_shell(shell_name: &str, launch: &str) -> (Option<i32>, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join(shell_name);
        crate::user_run::write_exec_script(&fake, "#!/bin/sh\n[ \"$1\" = -l ] && echo LOGIN && exit 0\nprintf 'BODY:%s\\n' \"$2\" >&2\n[ \"${0##*/}\" = fish ] && exit 0\neval \"$2\"\n");
        let out = crate::proc::command("sh")
            .arg("-c")
            .arg(format!(
                "export SPARKDOWN_LAUNCH={}; {}",
                shell_quote(launch),
                agent_wrap()
            ))
            .env("SHELL", &fake)
            .env("HOME", dir.path())
            .output()
            .expect("sh");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn agent_launch_uses_the_login_shell_syntax() {
        let (_, _, body) = launch_with_shell("fish", "echo started");
        assert_eq!(
            body.trim_end(),
            format!("BODY:{}", crate::terminal::AGENT_RUN_FISH)
        );
        let (code, out, body) = launch_with_shell("bash", "echo started");
        assert_eq!(code, Some(0));
        assert_eq!(out, "started\nLOGIN\n");
        assert!(body.contains("eval \"$SPARKDOWN_LAUNCH\""), "{body}");
    }

    #[cfg(unix)]
    #[test]
    fn remote_agent_that_fails_to_start_ends_the_pane() {
        let (code, out, _) = launch_with_shell("bash", "sparkdown-no-such-agent-xyzzy");
        assert_eq!(code, Some(127));
        assert!(!out.contains("LOGIN"), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn agent_probe_uses_the_login_shell_syntax() {
        assert_eq!(
            probe_with_shell("fish"),
            "for b in claude grok; if type -q $b; echo $b; end; end; true"
        );
        assert_eq!(
            probe_with_shell("bash"),
            detect_agent_probe_inner(&["claude", "grok"])
        );
    }

    #[cfg(unix)]
    #[test]
    fn agent_probe_finds_commands_under_sh() {
        let out = crate::proc::command("sh")
            .arg("-c")
            .arg(detect_agent_probe(&[
                "ls",
                "sparkdown-no-such-agent-bin-xyzzy",
            ]))
            .env("SHELL", "/bin/sh")
            .output()
            .expect("sh");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ls");
    }

    #[test]
    fn shell_basename_takes_the_last_part() {
        assert_eq!(shell_basename("/usr/bin/fish").as_deref(), Some("fish"));
        assert_eq!(
            shell_basename("/workspace/sec/bin/fish").as_deref(),
            Some("fish")
        );
        assert_eq!(shell_basename("bash").as_deref(), Some("bash"));
        assert_eq!(shell_basename("/bin/"), None);
        assert_eq!(shell_basename("/bin/a b"), None);
    }

    #[test]
    fn ssh_argv_is_batchmode_publickey() {
        let argv = ssh_argv("dev");
        assert_eq!(argv[0], "ssh");
        assert!(argv.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
        assert!(argv
            .windows(2)
            .any(|w| w == ["-o", "PreferredAuthentications=publickey"]));
        assert_eq!(argv.last().unwrap(), "dev");
    }

    #[test]
    fn ssh_calls_set_fixed_options_on_the_command_line() {
        let _guard = TEST_LOCK.lock().unwrap();
        // Background and agent-tool calls: host-key checking and no forwarding.
        let argv = ssh_argv("dev");
        for opt in [
            "StrictHostKeyChecking=yes",
            "ForwardAgent=no",
            "ForwardX11=no",
        ] {
            assert!(argv.windows(2).any(|w| w == ["-o", opt]), "{opt}");
        }
        let hosts = parse_ssh_config("Host dev\n  IdentityFile ~/.ssh/id\n");
        disconnect_now();
        connect_with(&hosts, "dev", "~/proj", |_h, _c| {
            Ok("/local/home/u/proj\n/local/home/u\n".into())
        })
        .unwrap();
        // The interactive terminal checks host keys like every other call but
        // leaves forwarding to the user's own ssh config.
        let (cmd, _) = terminal_command(Some("/proj"), None, None).unwrap();
        let argv: Vec<String> = cmd
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(argv
            .windows(2)
            .any(|w| w == ["-o", "StrictHostKeyChecking=yes"]));
        assert!(!argv
            .iter()
            .any(|a| a.starts_with("ForwardAgent") || a.starts_with("ForwardX11")));
        assert!(!argv.iter().any(|a| a.starts_with("CheckHostIP")));
        disconnect_now();
    }

    #[test]
    fn watch_and_git_scripts_run_on_remote() {
        let _guard = TEST_LOCK.lock().unwrap();
        let watch = ssh::watch_fingerprint_script("/home/u/proj")
            .expect("watch_fingerprint_script should succeed");
        assert!(watch.contains("core.fsmonitor=false"));
        // -H: follow a symlinked root (e.g. /home/user) or the
        // fingerprint is permanently empty and changes never surface.
        assert!(watch.contains("find -H '/home/u/proj'"));
        // Structure vs content sections + sorted find (stable across readdir).
        assert!(watch.contains("__SD_STRUCT__"));
        assert!(watch.contains("__SD_CONTENT__"));
        assert!(watch.contains("LC_ALL=C sort"));
        // #28: one batched stat per find group, never a process per file
        // (minutes on a home-sized tree, past the SSH timeout).
        assert!(watch.contains("-exec stat -c '%Y %s %n' {} +"), "{watch}");
        assert!(watch.contains("-exec stat -f '%m %z %N' {} +"), "{watch}");
        assert!(!watch.contains("for f do"), "{watch}");
        let argv = ssh_argv("dev");
        assert_eq!(argv[0], "ssh");
        assert!(argv.contains(&"dev".to_string()));
    }

    /// Run the generated fingerprint script under the local `sh` (BSD-ish on
    /// macOS = a real portability check) to prove the POSIX rewrite has no
    /// GNU-only `-printf`/`stat` dependency and still separates structure from
    /// content deltas.
    #[cfg(unix)]
    #[test]
    fn watch_fingerprint_script_runs_under_local_sh() {
        let _guard = TEST_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("sd-watch-fp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let dir = dir.canonicalize().unwrap();
        std::fs::write(dir.join("a.md"), "hello").unwrap();

        let run = || {
            let script = ssh::watch_fingerprint_script(dir.to_str().unwrap())
                .expect("watch_fingerprint_script should succeed");
            let out = crate::proc::command("sh")
                .arg("-c")
                .arg(&script)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        let fp1 = run();
        let (structure, _content) = split_watch_fingerprint(&fp1);
        assert!(
            structure.contains(&format!("f {}/a.md", dir.display())),
            "{structure}"
        );
        assert!(
            structure.contains(&format!("d {}/sub", dir.display())),
            "{structure}"
        );

        // A new file is a structural change (remount the explorer).
        std::fs::write(dir.join("b.md"), "x").unwrap();
        let fp2 = run();
        assert_eq!(classify_remote_watch_delta(&fp1, &fp2), Some("other"));

        // Growing an existing file is a content-only tick.
        std::fs::write(dir.join("b.md"), "xxxxxxxx").unwrap();
        let fp3 = run();
        assert_eq!(classify_remote_watch_delta(&fp2, &fp3), Some("modify"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_watch_delta_ignores_content_only_ticks() {
        let struct_a = "d /home/u/proj\nf /home/u/proj/a.md\n";
        let struct_b = "d /home/u/proj\nf /home/u/proj/a.md\nf /home/u/proj/b.md\n";
        let content_1 = "git1\n1.0 10 /home/u/proj/a.md\n";
        let content_2 = "git2\n2.0 11 /home/u/proj/a.md\n";
        let fp = |s: &str, c: &str| format!("__SD_STRUCT__\n{s}__SD_CONTENT__\n{c}");
        let first = fp(struct_a, content_1);
        let content_tick = fp(struct_a, content_2);
        let structural = fp(struct_b, content_2);

        assert_eq!(split_watch_fingerprint(&first).0, struct_a);
        assert_eq!(classify_remote_watch_delta("", &first), None);
        assert_eq!(classify_remote_watch_delta(&first, &first), None);
        assert_eq!(
            classify_remote_watch_delta(&first, &content_tick),
            Some("modify")
        );
        assert_eq!(
            classify_remote_watch_delta(&content_tick, &structural),
            Some("other")
        );
    }

    #[test]
    fn password_only_fails_without_probe() {
        let _guard = TEST_LOCK.lock().unwrap();
        let hosts = parse_ssh_config(SAMPLE);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let err = connect_with(&hosts, "passwordbox", "/tmp", |_h, _c| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok("/tmp".into())
        })
        .unwrap_err();
        assert!(err.to_ascii_lowercase().contains("password"), "{err}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(current_session().is_none() || current_session().unwrap().host != "passwordbox");
    }

    #[test]
    fn host_key_failures_map_to_codes() {
        use ssh::{ERR_HOSTKEY_CHANGED, ERR_HOSTKEY_UNKNOWN};
        let unknown = map_ssh_failure("me@h:2222", "Host key verification failed.\r\n");
        assert!(unknown.starts_with(ERR_HOSTKEY_UNKNOWN), "{unknown}");
        // OpenSSH's "No <TYPE> host key is known for <host> ... strict
        // checking." maps to [hostkey-unknown] so the user sees the accept
        // dialog on first connect. scan() then checks for existing entries and
        // refuses if another key type is already pinned.
        let strict = map_ssh_failure(
            "h",
            "No ED25519 host key is known for h and you have requested strict checking.\nHost key verification failed.",
        );
        assert!(strict.starts_with(ERR_HOSTKEY_UNKNOWN), "{strict}");
        // An administrator-revoked host key is also a hard stop: never offer
        // to append it.
        let revoked = map_ssh_failure(
            "h",
            "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
             @       WARNING: REVOKED HOST KEY DETECTED!               @\n\
             The ED25519 host key for h is marked as revoked.\n\
             Host key verification failed.",
        );
        assert!(revoked.starts_with(ERR_HOSTKEY_CHANGED), "{revoked}");
        // The real changed-key banner also says "Password authentication is
        // disabled": it must not read as a password error, and must never be
        // the accept-able unknown case.
        let changed_stderr = "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
            @    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
            IT IS POSSIBLE THAT SOMEONE IS DOING SOMETHING NASTY!\n\
            Password authentication is disabled to avoid man-in-the-middle attacks.\n\
            Host key verification failed.";
        let changed = map_ssh_failure("h", changed_stderr);
        assert!(changed.starts_with(ERR_HOSTKEY_CHANGED), "{changed}");
        assert!(changed.contains("man-in-the-middle"));
        // Mapping twice (connect maps the probe's error again) keeps the code.
        assert_eq!(map_ssh_failure("h", &changed), changed);
        assert_eq!(map_ssh_failure("h", &unknown), unknown);
    }

    #[test]
    fn changed_key_hint_names_the_known_hosts_entry_with_port() {
        use ssh::changed_key_entry;
        // #52: off port 22 the entry is "[host]:port", quoted for the shell.
        let banner = "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!\n\
            Offending ED25519 key in /home/u/.ssh/known_hosts:3\n  remove with:\n  \
            ssh-keygen -f \"/home/u/.ssh/known_hosts\" -R \"[127.0.0.1]:2222\"\n\
            Host key verification failed.";
        assert_eq!(
            changed_key_entry("dev", banner, || None),
            "'[127.0.0.1]:2222'"
        );
        // OpenSSH 10's real wording (captured from a local sshd on 2299).
        let real = "Offending ED25519 key in /tmp/kh:1\n  remove with:\n  \
            ssh-keygen -f '/tmp/kh' -R '[127.0.0.1]:2299'\n\
            Host key for [127.0.0.1]:2299 has changed and you have requested strict checking.";
        assert_eq!(
            changed_key_entry("dev", real, || None),
            "'[127.0.0.1]:2299'"
        );
        // Older ssh without the suggestion: the resolved name and port.
        let bare = "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!";
        assert_eq!(
            changed_key_entry("dev", bare, || Some(("10.0.0.5".into(), 2222))),
            "'[10.0.0.5]:2222'"
        );
        assert_eq!(
            changed_key_entry("dev", bare, || Some(("box.lan".into(), 22))),
            "box.lan"
        );
        // ssh -G unavailable: the typed user@host:port.
        assert_eq!(changed_key_entry("me@h:2200", bare, || None), "'[h]:2200'");
        assert_eq!(changed_key_entry("me@h", bare, || None), "h");
        // Port 22 suggestion from ssh: plain host.
        let p22 = "remove with:\n  ssh-keygen -f '/k' -R 'h.example'";
        assert_eq!(changed_key_entry("h", p22, || None), "h.example");
        // The full message carries it.
        let msg = map_ssh_failure("dev", banner);
        assert!(msg.contains("`ssh-keygen -R '[127.0.0.1]:2222'`"), "{msg}");
    }

    #[test]
    fn key_refusal_message_names_the_agent_fix_and_docs() {
        let msg = ssh::needs_agent_message("~/.ssh/id_ed25519");
        assert!(msg.starts_with(ssh::ERR_KEY_NEEDS_AGENT));
        assert!(msg.contains("Your key needs an SSH agent: run ssh-add and relaunch SparkDown"));
        assert!(msg.contains("~/.ssh/id_ed25519"));
        assert!(msg.contains(ssh::AGENT_DOCS_URL));
        // Only the key-refusal message is refined; others pass through.
        let other = "Host 'h' is unreachable.".to_string();
        assert_eq!(ssh::refine_key_refusal("h", other.clone()), other);
    }

    #[test]
    fn identity_files_and_pub_fingerprints_parse() {
        let home = std::path::Path::new("/home/u");
        let files = ssh::identity_files(
            "user u\nidentityfile ~/.ssh/id_rsa\nidentityfile %d/.ssh/id_ed25519\nport 22\n",
            home,
        );
        assert_eq!(
            files,
            vec![
                std::path::PathBuf::from("/home/u/.ssh/id_rsa"),
                std::path::PathBuf::from("/home/u/.ssh/id_ed25519")
            ]
        );
        assert_eq!(
            ssh::pub_fingerprint(
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl me@x"
            )
            .as_deref(),
            Some("SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU")
        );
        assert_eq!(ssh::pub_fingerprint("garbage"), None);
    }

    /// Live first-connect flow against a real sshd (#24). Run with the host
    /// NOT in ~/.ssh/known_hosts (back the file up first):
    /// `SPARKDOWN_SSH_TEST_DEST=me@127.0.0.1:2223 cargo test live_first_connect -- --ignored`
    #[test]
    #[ignore]
    fn live_first_connect_scan_trust_then_changed_key() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dest = std::env::var("SPARKDOWN_SSH_TEST_DEST").expect("SPARKDOWN_SSH_TEST_DEST");
        close_mux(&dest);
        let err = ssh_run(&dest, "true").unwrap_err();
        assert!(err.starts_with(ssh::ERR_HOSTKEY_UNKNOWN), "{err}");
        let scan = hostkey::scan(&dest).unwrap();
        assert!(!scan.keys.is_empty());
        assert!(scan
            .keys
            .iter()
            .all(|k| k.fingerprint.starts_with("SHA256:")));
        hostkey::trust_scan(&scan.scan_id).unwrap();
        // Normal strict checking now passes.
        assert_eq!(ssh_run(&dest, "printf ok").unwrap(), "ok");
        close_mux(&dest);
        // Swap every trusted key for a different one: a changed host key.
        let kh = std::path::PathBuf::from(&scan.known_hosts_file);
        let text = std::fs::read_to_string(&kh).unwrap();
        let fake = std::env::temp_dir().join(format!("sd-fake-{}", std::process::id()));
        let _ = std::fs::remove_file(&fake);
        crate::proc::command("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&fake)
            .status()
            .unwrap();
        let fake_pub = std::fs::read_to_string(fake.with_extension("pub")).unwrap();
        let fake_b64 = fake_pub.split_whitespace().nth(1).unwrap().to_string();
        let swapped: String = text
            .lines()
            .map(|l| {
                let mut p: Vec<&str> = l.split_whitespace().collect();
                if p.len() >= 3 {
                    p[1] = "ssh-ed25519";
                    p[2] = &fake_b64;
                }
                p.join(" ") + "\n"
            })
            .collect();
        std::fs::write(&kh, swapped).unwrap();
        let err = ssh_run(&dest, "true").unwrap_err();
        let _ = std::fs::remove_file(&fake);
        let _ = std::fs::remove_file(fake.with_extension("pub"));
        std::fs::write(&kh, text).unwrap();
        assert!(err.starts_with(ssh::ERR_HOSTKEY_CHANGED), "{err}");
    }

    /// Live (#25): a passphrase-protected key and no agent gives the agent
    /// message. Needs a ~/.ssh/config alias whose IdentityFile is encrypted:
    /// `SPARKDOWN_SSH_TEST_PASS_ALIAS=sdpass cargo test live_key_needs_agent -- --ignored`
    /// (run with SSH_AUTH_SOCK unset).
    #[test]
    #[ignore]
    fn live_key_needs_agent() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let alias = std::env::var("SPARKDOWN_SSH_TEST_PASS_ALIAS").expect("alias");
        let hosts = load_ssh_hosts().unwrap();
        let err = connect_with(&hosts, &alias, "~", ssh_run).unwrap_err();
        let err = ssh::refine_key_refusal(&alias, err);
        assert!(err.starts_with(ssh::ERR_KEY_NEEDS_AGENT), "{err}");
    }

    /// Live (#27): a passphrase-protected key, no agent, and the askpass
    /// helper (the real sparkdown binary) answered programmatically through
    /// the broker. Same alias as above plus the passphrase:
    /// `SPARKDOWN_SSH_TEST_PASS_ALIAS=sdpass SPARKDOWN_SSH_TEST_PASSPHRASE=... \
    ///  env -u SSH_AUTH_SOCK cargo test live_askpass -- --ignored`
    /// (build the binary first: `cargo build`).
    #[test]
    #[ignore]
    fn live_askpass_unlocks_passphrase_key_without_agent() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            std::env::var_os("SSH_AUTH_SOCK").is_none(),
            "run with SSH_AUTH_SOCK unset"
        );
        let alias = std::env::var("SPARKDOWN_SSH_TEST_PASS_ALIAS").expect("alias");
        let pass = std::env::var("SPARKDOWN_SSH_TEST_PASSPHRASE").expect("passphrase");
        // target/debug/deps/<test> -> target/debug/sparkdown
        let exe = std::env::current_exe().unwrap();
        let helper = exe
            .parent()
            .and_then(|d| d.parent())
            .unwrap()
            .join(if cfg!(windows) {
                "sparkdown.exe"
            } else {
                "sparkdown"
            });
        assert!(
            helper.exists(),
            "build the binary first: {}",
            helper.display()
        );
        let hosts = load_ssh_hosts().unwrap();
        close_mux(&alias); // a leftover master would skip authentication

        // Wrong passphrase first: refused, and the message says so (not the
        // agent hint, not a password prompt).
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = asked.clone();
        let provider: crate::askpass::Provider =
            std::sync::Arc::new(move |key: &str, _retry: bool| {
                seen.lock().unwrap().push(key.to_string());
                Some(zeroize::Zeroizing::new("wrong".to_string()))
            });
        let broker = crate::askpass::Broker::start(provider, helper.clone()).unwrap();
        crate::askpass::set_current(Some(broker.clone()));
        let err = connect_with(&hosts, &alias, "~", ssh_run).unwrap_err();
        let msg = passphrase_outcome_message(&alias, err, broker.take_outcome(), || None, Vec::new);
        assert!(msg.contains("passphrase was wrong"), "{msg}");
        assert!(!asked.lock().unwrap().is_empty());
        assert!(asked.lock().unwrap().iter().all(|k| !k.is_empty()));
        crate::askpass::set_current(None);

        // Right passphrase: connected over publickey, asked once.
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = asked.clone();
        let provider: crate::askpass::Provider =
            std::sync::Arc::new(move |key: &str, _retry: bool| {
                seen.lock().unwrap().push(key.to_string());
                Some(zeroize::Zeroizing::new(pass.clone()))
            });
        let broker = crate::askpass::Broker::start(provider, helper).unwrap();
        crate::askpass::set_current(Some(broker));
        let session = connect_with(&hosts, &alias, "~", ssh_run);
        let n = asked.lock().unwrap().len();
        disconnect_now();
        let session = session.expect("connect with askpass");
        assert!(!session.path.is_empty());
        assert_eq!(n, 1, "asked once per connect");
        assert!(
            crate::askpass::current().is_none(),
            "disconnect drops the broker"
        );
    }

    #[test]
    fn passphrase_outcome_messages() {
        use crate::askpass::Outcome;
        let refused = "Host 'h' requires a password or rejected the SSH key. x".to_string();
        let ready = Outcome {
            ready: true,
            ..Outcome::default()
        };
        let locked = || Some("~/.ssh/id_ed25519".to_string());
        let keys = || {
            vec![
                "~/.ssh/id_ed25519".to_string(),
                "1 key in ssh-agent".to_string(),
            ]
        };
        let m = passphrase_outcome_message(
            "h",
            refused.clone(),
            Outcome {
                cancelled: true,
                ..ready.clone()
            },
            locked,
            keys,
        );
        assert!(m.contains("no passphrase was entered"), "{m}");
        let m = passphrase_outcome_message(
            "h",
            refused.clone(),
            Outcome {
                answered: true,
                ..ready.clone()
            },
            locked,
            keys,
        );
        assert!(m.contains("passphrase was wrong"), "{m}");
        // #50: askpass was up and never asked: the server rejected the key
        // outright (a locked key is NOT an agent problem then).
        let m = passphrase_outcome_message("h", refused.clone(), ready.clone(), locked, keys);
        assert!(!m.contains("SSH agent"), "{m}");
        assert!(m.contains("the server rejected your SSH key"), "{m}");
        assert!(
            m.contains("tried: ~/.ssh/id_ed25519, 1 key in ssh-agent"),
            "{m}"
        );
        // Askpass could not run: a locked key without an agent → agent hint.
        let m = passphrase_outcome_message("h", refused.clone(), Outcome::default(), locked, keys);
        assert!(m.starts_with(ssh::ERR_KEY_NEEDS_AGENT), "{m}");
        // Askpass refused the request: same hint.
        let m = passphrase_outcome_message(
            "h",
            refused.clone(),
            Outcome {
                refused: true,
                ..ready.clone()
            },
            locked,
            keys,
        );
        assert!(m.starts_with(ssh::ERR_KEY_NEEDS_AGENT), "{m}");
        // No askpass and no locked key: the server rejected the key.
        let m = passphrase_outcome_message("h", refused.clone(), Outcome::default(), || None, keys);
        assert!(m.contains("the server rejected your SSH key"), "{m}");
        // Nothing to offer.
        let m = passphrase_outcome_message("h", refused.clone(), ready.clone(), || None, Vec::new);
        assert!(m.contains("no key was found"), "{m}");
        // A passphrase prompt for a key outside the host's key files: name
        // the key and point to the terminal.
        let m = passphrase_outcome_message(
            "h",
            refused,
            Outcome {
                refused: true,
                refused_key: Some("/home/u/.ssh/other_key".into()),
                ..ready.clone()
            },
            locked,
            keys,
        );
        assert!(m.contains("/home/u/.ssh/other_key"), "{m}");
        assert!(m.contains("Run the command in the terminal"), "{m}");
        assert!(m.contains("'h'"), "{m}");
        // Other failures pass through untouched, without probing.
        let m = passphrase_outcome_message(
            "h",
            "Could not reach 'h'".into(),
            ready,
            || panic!("no probe"),
            || panic!("no probe"),
        );
        assert_eq!(m, "Could not reach 'h'");
    }

    #[test]
    fn typed_host_not_in_config_connects_through_ssh() {
        // #22: a host typed in the dialog (not in ~/.ssh/config) goes to ssh,
        // which applies the user's normal config, keys and agent.
        let _guard = TEST_LOCK.lock().unwrap();
        let seen = std::sync::Mutex::new(Vec::new());
        let s = connect_with(&[], "me@127.0.0.1:2222", "/", |h, _| {
            seen.lock().unwrap().push(h.to_string());
            Ok("/\n/home/me\n".into())
        })
        .unwrap();
        assert_eq!(s.host, "me@127.0.0.1:2222");
        assert_eq!(seen.lock().unwrap()[0], "me@127.0.0.1:2222");
        // Don't leave a global session behind: other modules' tests (review)
        // would route their calls over ssh to it.
        disconnect_now();
        let err = connect_with(&[], "-oProxyCommand=x", "/", |_, _| Ok("/".into())).unwrap_err();
        assert!(err.contains("Invalid SSH host"), "{err}");
    }

    /// Live check (#28): a save over ssh must move the watch fingerprint
    /// (so the UI refreshes Changes) and show up in remote git status.
    /// `SPARKDOWN_SSH_TEST_DEST=me@127.0.0.1:2223 SPARKDOWN_SSH_TEST_REPO=/abs/repo
    /// cargo test live_remote_save -- --ignored`; the repo needs a committed `a.md`.
    #[test]
    #[ignore]
    fn live_remote_save_shows_in_changes() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dest = std::env::var("SPARKDOWN_SSH_TEST_DEST").expect("SPARKDOWN_SSH_TEST_DEST");
        let repo = std::env::var("SPARKDOWN_SSH_TEST_REPO").expect("SPARKDOWN_SSH_TEST_REPO");
        let s = connect_with(&[], &dest, &repo, ssh_run).unwrap();
        let script = ssh::watch_fingerprint_script(&s.path)
            .expect("watch_fingerprint_script should succeed");
        let before = ssh_run(&dest, &script).unwrap();
        let status0 = git_status(&s.path).unwrap();
        assert!(status0.is_repo, "not a repo");
        let file = format!("{}/a.md", s.path);
        write_file(&file, "edited over ssh\n").unwrap();
        let after = ssh_run(&dest, &script).unwrap();
        let kind = classify_remote_watch_delta(&before, &after);
        let status1 = git_status(&s.path).unwrap();
        disconnect_now();
        assert_eq!(kind, Some("modify"));
        assert!(
            status1.changes.iter().any(|c| c.path.ends_with("a.md")),
            "changes: {:?}",
            status1.changes.iter().map(|c| &c.path).collect::<Vec<_>>()
        );
    }

    /// Live check against a real sshd (#22), e.g.
    /// `SPARKDOWN_SSH_TEST_DEST=me@127.0.0.1:2223 cargo test live_typed_host -- --ignored`.
    /// Needs a key the server accepts and the host in known_hosts.
    #[test]
    #[ignore]
    fn live_typed_host_round_trip() {
        let dest = std::env::var("SPARKDOWN_SSH_TEST_DEST").expect("SPARKDOWN_SSH_TEST_DEST");
        let out = ssh_run(&dest, "printf typed-host-ok").unwrap();
        assert_eq!(out.trim(), "typed-host-ok");
        close_mux(&dest);
    }

    #[test]
    fn destinations_parse_strictly() {
        use super::ssh::{destination_args, parse_destination};
        let ok = |s: &str| destination_args(s).unwrap();
        assert_eq!(ok("myhost"), ["myhost"]);
        assert_eq!(ok("dev_box.lan"), ["dev_box.lan"]);
        assert_eq!(ok("localhost"), ["localhost"]);
        assert_eq!(ok("me@host-1.example"), ["me@host-1.example"]);
        assert_eq!(ok("me@127.0.0.1:2222"), ["-p", "2222", "me@127.0.0.1"]);
        assert_eq!(ok("host:22"), ["-p", "22", "host"]);
        assert_eq!(ok("me@[::1]:2200"), ["-p", "2200", "me@::1"]);
        assert_eq!(ok("[fe80::1]"), ["fe80::1"]);
        let d = parse_destination("a.b@c:65535").unwrap();
        assert_eq!(
            (d.user.as_deref(), d.host.as_str(), d.port),
            (Some("a.b"), "c", Some(65535))
        );
        for bad in [
            "",
            "-G",
            "-oProxyCommand=sh",
            "me@-oProxyCommand=x",
            "-p22 host",
            "host -p 22",
            " host",
            "host ",
            "ho st",
            "host\t",
            "host\n",
            "host;id",
            "host|id",
            "host&",
            "$(id)",
            "`id`",
            "host$HOME",
            "me@host'",
            "me@host\"",
            "a@b@c",
            "@host",
            "me@",
            "host:",
            "host:0",
            "host:65536",
            "host:-1",
            "host:+22",
            "host:22:33",
            "host:abc",
            "[::1",
            "::1",
            "[host]",
            "[::1]x",
            "me@[::1]:",
            "ho[st",
            ".hidden",
            "me@-host",
            "-me@host",
            "host/path",
            "host,x",
            "host*",
            "host?",
            "host=1",
            "~host",
            "x\u{0}y",
        ] {
            assert!(parse_destination(bad).is_err(), "should reject {bad:?}");
        }
        assert!(parse_destination(&"a".repeat(256)).is_err());
    }

    #[test]
    fn unreachable_maps_clear_error() {
        let _guard = TEST_LOCK.lock().unwrap();
        let hosts = parse_ssh_config("Host box\n  IdentityFile ~/.ssh/id_ed25519\n");
        let err = connect_with(&hosts, "box", "/tmp", |_h, _c| {
            Err("ssh: connect to host 10.255.255.1 port 22: Connection timed out".into())
        })
        .unwrap_err();
        assert!(err.contains("unreachable"), "{err}");
        assert!(err.contains("box"), "{err}");
    }

    #[test]
    fn permission_denied_maps_to_password_error() {
        let msg = map_ssh_failure("dev", "Permission denied (publickey,password).");
        assert!(msg.to_ascii_lowercase().contains("password"), "{msg}");
        assert!(!msg.to_ascii_lowercase().contains("unreachable"));
    }

    #[test]
    fn one_workspace_at_a_time() {
        let _guard = TEST_LOCK.lock().unwrap();
        let hosts =
            parse_ssh_config("Host a\n  IdentityFile ~/.ssh/a\nHost b\n  IdentityFile ~/.ssh/b\n");
        disconnect_now();
        let s1 = connect_with(&hosts, "a", "/one", |_, _| Ok("/one\n".into())).unwrap();
        assert_eq!(s1.host, "a");
        let s2 = connect_with(&hosts, "b", "/two", |_, _| Ok("/two\n".into())).unwrap();
        assert_eq!(s2.host, "b");
        assert_eq!(s2.path, "/two");
        let cur = current_session().unwrap();
        assert_eq!(cur, s2);
        assert_ne!(cur.host, "a");
        disconnect_now();
        assert!(current_session().is_none());
    }

    #[test]
    fn map_ssh_failure_connection_refused() {
        let msg = map_ssh_failure(
            "dev",
            "ssh: connect to host 1.2.3.4 port 22: Connection refused",
        );
        assert!(msg.contains("unreachable"), "{msg}");
    }

    #[test]
    fn marked_output_survives_login_banners() {
        // A .bashrc banner (e.g. a corporate session wrapper) prints to stdout
        // before the payload; extraction must drop it and keep the payload exact.
        let wrapped = ssh::wrap_marked("cat -- '/proj/a.md'");
        assert!(wrapped.contains("cat -- '/proj/a.md'"));
        let with_banner =
            b"***session forwarding enabled***\n__SPARKDOWN_OUT_BEGIN__\nline1\nline2\n\n__SPARKDOWN_OUT_END__\n";
        assert_eq!(ssh::extract_marked(with_banner).unwrap(), b"line1\nline2\n");
        // Payload without a trailing newline stays byte-exact.
        let no_trailing = b"__SPARKDOWN_OUT_BEGIN__\nabc\n__SPARKDOWN_OUT_END__\n";
        assert_eq!(ssh::extract_marked(no_trailing).unwrap(), b"abc");
        // No markers (connection failed before the shell ran) → None.
        assert!(ssh::extract_marked(b"Permission denied").is_none());
    }

    #[test]
    fn marked_output_keeps_invalid_utf8_and_marker_like_payload_bytes() {
        // Latin-1 bytes (0xE9, 0xFF) are not UTF-8: they must pass through
        // unchanged, never as U+FFFD.
        let mut raw = b"banner \xff\n__SPARKDOWN_OUT_BEGIN__\n".to_vec();
        let payload: &[u8] =
            b"caf\xe9 \xff\n__SPARKDOWN_OUT_BEGIN__\nfake\n__SPARKDOWN_OUT_END__\ntail";
        raw.extend_from_slice(payload);
        raw.extend_from_slice(b"\n__SPARKDOWN_OUT_END__\n");
        // First BEGIN, last END: the marker-like lines stay in the payload.
        assert_eq!(ssh::extract_marked(&raw).unwrap(), payload);
        // Only a BEGIN marker (shell died mid-output) → None.
        assert!(ssh::extract_marked(b"__SPARKDOWN_OUT_BEGIN__\nabc").is_none());
    }

    #[test]
    fn read_payload_rejects_invalid_utf8_like_local_read() {
        let err = parse_read_payload(b"__SD_OK__\ncaf\xe9\n", "/p").unwrap_err();
        match err {
            AppError::Io(e) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidData),
            other => panic!("expected InvalidData, got {other:?}"),
        }
        // Same error kind as the local fs::read_to_string path.
        let local = std::env::temp_dir().join(format!("sd-bad-utf8-{}", std::process::id()));
        std::fs::write(&local, b"caf\xe9\n").unwrap();
        let local_err = std::fs::read_to_string(&local).unwrap_err();
        let _ = std::fs::remove_file(&local);
        assert_eq!(local_err.kind(), std::io::ErrorKind::InvalidData);
        // Valid multibyte UTF-8 is fine.
        assert_eq!(
            parse_read_payload("__SD_OK__\ncafé\n".as_bytes(), "/p").unwrap(),
            "café\n"
        );
    }

    /// #49: the remote agent-CLI script, run by a local /bin/sh with a
    /// fake agent: success, failure (own stderr + code, no noise), and a
    /// hang stopped by the watchdog.
    #[cfg(unix)]
    #[test]
    fn remote_agent_cli_script_runs_times_out_and_reports() {
        let dir = std::env::temp_dir().join(format!("sd-remote-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let agent = dir.join("fakeagent");
        // The script forks its watchdog right after starting the agent and
        // stops it when the agent exits. A watchdog stopped before it has
        // finished starting can miss that signal and run out its whole timer,
        // which the script then reports as a timeout. Under CPU load an agent
        // that exits instantly makes that likely; real agents run far longer.
        // So `ok` and `fail` first wait until this run's watchdog (a sibling
        // process of the agent that already has a running `sleep`) is up.
        crate::user_run::write_exec_script(&agent, "#!/bin/sh\n\
             wait_watchdog() { n=0; while [ $n -lt 100 ]; do\n\
             for c in $(pgrep -P $PPID); do [ \"$c\" = \"$$\" ] && continue; pgrep -x -P \"$c\" sleep >/dev/null 2>&1 && return; done\n\
             sleep 0.1; n=$((n + 1)); done; }\n\
             case \"$1\" in ok) wait_watchdog; echo added;; fail) wait_watchdog; echo 'Error: bad config' >&2; exit 3;; hang) sleep 60;; esac\n");
        let run = |arg: &str, secs: u64| {
            let script = remote_agent_cli_script(&format!("fakeagent {arg}"), "fakeagent", secs);
            let out = crate::proc::command("/bin/sh")
                .args(["-c", &script])
                .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
                .env("SHELL", "/bin/sh")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };
        let (code, out, _) = run("ok", 20);
        assert_eq!(code, Some(0));
        assert_eq!(out.trim(), "added");
        let (code, _, err) = run("fail", 20);
        assert_eq!(code, Some(3));
        // macOS /bin/sh may report the stopped watchdog ("Terminated: 15");
        // run_agent_cli strips that, so compare what the user would see.
        assert_eq!(strip_job_noise(&err).trim(), "Error: bad config");
        let t0 = std::time::Instant::now();
        let (_, _, err) = run("hang", 1);
        assert!(err.contains(CLI_TIMEOUT_MARK), "{err}");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            t0.elapsed()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_job_noise_drops_only_shell_termination_reports() {
        let mac = "Error: bad config\n/bin/sh: line 14:  2629 Terminated: 15          ( sleep 20; : > \"$sd_t\"; sd_kill TERM; sleep 2; sd_kill KILL ) < /dev/null > /dev/null 2>&1\n";
        assert_eq!(strip_job_noise(mac), "Error: bad config\n");
        for noise in [
            "Terminated",
            "Terminated: 15",
            "sh: line 3: 99 Terminated              sleep 5",
            "bash: line 1: 1234 Terminated: 15 ( sleep 1 )",
            "[1]+  Terminated              ( sleep 20 )",
            "zsh: terminated  sleep 20",
            "/usr/bin/bash: 77 Terminated sleep 3",
        ] {
            assert_eq!(strip_job_noise(noise), "", "{noise:?}");
        }
        // Real agent errors that merely mention the word stay.
        for keep in [
            "Error: bad config",
            "Error: server terminated unexpectedly",
            "TerminatedSessions: 2",
            "warning: process Terminated by user",
            "error: Terminated: 15 servers",
        ] {
            assert_eq!(strip_job_noise(keep), keep, "{keep:?}");
        }
        assert_eq!(strip_job_noise("a\nTerminated: 15\nb"), "a\nb");
        assert_eq!(strip_job_noise(""), "");
    }

    #[test]
    fn remote_write_script_is_atomic_and_posix() {
        let s = remote_write_script("/home/u/it's.md", "/home/u", 1234);
        assert!(s.starts_with("(\n") && s.ends_with("\n)"), "{s}");
        assert!(s.contains("f='/home/u/it'\\''s.md'\n"), "{s}");
        assert!(s.contains("N=1234\n"), "{s}");
        // #47: a directory target fails before anything is staged.
        assert!(
            s.contains(
                "if [ -d \"$f\" ]; then echo \"sparkdown: $f is a directory\" >&2; exit 1; fi"
            ),
            "{s}"
        );
        assert!(s.contains("mkdir -p -- '/home/u' || exit 1"), "{s}");
        // The in-directory temp has a fresh random id in its name for each
        // save, is created exclusively (set -C) with owner-only mode, and
        // nothing already at that name is removed first.
        assert!(s.contains(".sparkdown-tmp-"), "{s}");
        assert!(!s.contains(".sparkdown-tmp-$$"), "{s}");
        assert!(
            s.contains("(set -C; umask 077; : > \"$t\") 2>/dev/null && sd_ok \"$t\""),
            "{s}"
        );
        // Before any later open, `$t` must be a regular, non-symlink file
        // owned by this user.
        assert!(
            s.contains("sd_ok() { [ -f \"$1\" ] && [ ! -L \"$1\" ] && [ -O \"$1\" ]; }"),
            "{s}"
        );
        // For an existing file, `cp -p` into the already-created temp
        // duplicates mode bits (POSIX, no GNU-only `stat`/`--reference`).
        assert!(s.contains("cp -p -- \"$f\" \"$t\""), "{s}");
        // The temp must still be a regular file at each later open/rename.
        assert!(
            s.contains("cat > \"$t\" && sd_full \"$t\" && sd_ok \"$t\" && mv -f -- \"$t\" \"$f\""),
            "{s}"
        );
        // The size check sits between the receive and the rename.
        assert!(
            s.contains("sd_sz() { wc -c < \"$1\" | tr -d ' \\t'; }"),
            "{s}"
        );
        assert!(s.contains("[ \"$(sd_sz \"$1\")\" -eq \"$N\" ]"), "{s}");
        assert!(s.contains("rm -f -- \"$t\"; exit 1"), "{s}");
        // Fallback: staged + checked before the in-place copy; never a bare
        // `cat > "$f"` straight from stdin.
        assert!(s.contains("${TMPDIR:-/tmp}/.sparkdown-save-"), "{s}");
        assert!(s.contains("cat > \"$s\" && sd_full \"$s\"; }"), "{s}");
        assert!(!s.contains("cat > \"$f\""), "{s}");
        // The original is backed up (private, no-clobber) before the
        // in-place copy, and the copy is size-checked; on failure it is
        // restored from the backup.
        assert!(s.contains(r#"b="$d/.sparkdown-backup-file""#), "{s}");
        assert!(s.contains("(set -C; umask 077; : > \"$b\")"), "{s}");
        assert!(s.contains("cat -- \"$f\" > \"$b\""), "{s}");
        assert!(
            s.contains("cat -- \"$s\" > \"$f\" && sd_full \"$f\"; then sd_clean; exit 0"),
            "{s}"
        );
        assert!(s.contains("cat -- \"$b\" > \"$f\""), "{s}");
        let backup_at = s.find("cat -- \"$f\" > \"$b\"").unwrap();
        let copy_at = s.find("cat -- \"$s\" > \"$f\"").unwrap();
        assert!(backup_at < copy_at, "{s}");
        // No GNU-only tools.
        for gnu in ["stat ", "--reference", "realpath", "mktemp", "head -c"] {
            assert!(!s.contains(gnu), "{gnu} in {s}");
        }
    }

    /// Run the remote write script with the local `sh`: the script is told
    /// `declared` bytes are coming, but only `content` is sent before stdin
    /// closes (a short send = an SSH channel that closed early).
    #[cfg(unix)]
    fn run_write_script(
        path: &Path,
        declared: usize,
        content: &[u8],
        tmpdir: Option<&Path>,
    ) -> std::process::Output {
        run_write_script_with(path, declared, content, tmpdir, "")
    }

    /// Same as `run_write_script`, with shell code (`prelude`) run before
    /// the script: a test hook to simulate local failures (the production
    /// script has no hook).
    #[cfg(unix)]
    fn run_write_script_with(
        path: &Path,
        declared: usize,
        content: &[u8],
        tmpdir: Option<&Path>,
        prelude: &str,
    ) -> std::process::Output {
        use std::io::Write;
        let parent = path.parent().unwrap().to_str().unwrap();
        let script = remote_write_script(path.to_str().unwrap(), parent, declared);
        let mut cmd = crate::proc::command("sh");
        cmd.arg("-c")
            .arg(format!("{prelude}\n{script}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(t) = tmpdir {
            cmd.env("TMPDIR", t);
        }
        let mut child = cmd.spawn().unwrap();
        // EPIPE is fine: a failing script may exit before it reads stdin.
        let _ = child.stdin.take().unwrap().write_all(content);
        child.wait_with_output().unwrap()
    }

    #[cfg(unix)]
    fn write_leftovers(d: &Path) -> usize {
        std::fs::read_dir(d)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.contains("sparkdown-tmp")
                    || n.contains("sparkdown-stage")
                    || n.contains("sparkdown-save-")
            })
            .count()
    }

    #[cfg(unix)]
    fn fresh_test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    /// The in-folder temp file gets a fresh name for each save, is created
    /// owner-only, and a file already sitting at the earlier process-id name
    /// is left as it was.
    #[cfg(unix)]
    #[test]
    fn remote_write_primary_temp_uses_a_fresh_owner_only_name() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_test_dir("remote-write-primary-temp");
        let target = dir.join("doc.md");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();

        // Each save names a different temp file.
        let first = remote_write_script(target.to_str().unwrap(), dir.to_str().unwrap(), 1);
        let second = remote_write_script(target.to_str().unwrap(), dir.to_str().unwrap(), 1);
        let temp_name = |s: &str| {
            let start = s.find(".sparkdown-tmp-").unwrap();
            let rest = &s[start..];
            rest[..rest.find('"').unwrap()].to_string()
        };
        assert_ne!(temp_name(&first), temp_name(&second));
        assert!(!first.contains(".sparkdown-tmp-$$"), "{first}");

        // A file at the earlier process-id name stays as it was.
        let prelude = format!(
            "printf 'keep' > '{}/.doc.md.sparkdown-tmp-'$$",
            dir.display()
        );
        let out = run_write_script_with(&target, 12, b"new contents", None, &prelude);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"new contents");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o640);
        let kept: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".doc.md.sparkdown-tmp-")
            })
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(std::fs::read(&kept[0]).unwrap(), b"keep");

        // A new file gets the temp file's owner-only mode.
        let fresh = dir.join("fresh.md");
        let out = run_write_script(&fresh, 5, b"hello", None);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(std::fs::read(&fresh).unwrap(), b"hello");
        let mode = std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(write_leftovers(&dir), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A link already sitting at the in-folder temp name is never written
    /// through or renamed onto the file: the save goes through the staged
    /// copy instead, and the link's target is left as it was.
    #[cfg(unix)]
    #[test]
    fn write_script_does_not_use_a_link_at_the_temp_name() {
        let dir = fresh_test_dir("remote-write-templink");
        let stage = dir.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let target = dir.join("doc.md");
        std::fs::write(&target, "old").unwrap();
        let other = dir.join("other.txt");
        std::fs::write(&other, "keep").unwrap();
        // `rm` is a no-op here so the link survives the script's own cleanup.
        let prelude = format!(
            "rm() {{ :; }}; ln -s '{}' '{}/.doc.md.sparkdown-tmp-'$$",
            other.display(),
            dir.display()
        );
        let out = run_write_script_with(&target, 12, b"new contents", Some(&stage), &prelude);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!std::fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new contents");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The token script writes each stdin line to its own owner-only file,
    /// and writes nothing when the cache folder is a link.
    #[cfg(unix)]
    #[test]
    fn token_files_script_writes_owner_only_files_in_checked_folders() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_test_dir("remote-tokens");
        let root = dir.join("sparkdown");
        let cache = root.join("client");
        let levels = [root.display().to_string(), cache.display().to_string()];
        let w = cache.join("mcp.wtok");
        let f = cache.join("mcp.ftok");
        let run = |levels: &[String]| {
            let last = Path::new(levels.last().unwrap());
            let (w, f) = (last.join("mcp.wtok"), last.join("mcp.ftok"));
            let mut child = crate::proc::command("/bin/sh")
                .arg("-c")
                .arg(token_files_script(
                    levels,
                    w.to_str().unwrap(),
                    f.to_str().unwrap(),
                ))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let _ = child.stdin.take().unwrap().write_all(b"wtok-1\nftok-1\n");
            child.wait_with_output().unwrap()
        };
        assert!(run(&levels).status.success());
        assert_eq!(std::fs::read_to_string(&w).unwrap(), "wtok-1");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "ftok-1");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&w), 0o600);
        assert_eq!(mode(&f), 0o600);
        // A second run replaces the files.
        assert!(run(&levels).status.success());
        assert_eq!(std::fs::read_to_string(&w).unwrap(), "wtok-1");

        // A link in place of the client folder: refused, nothing written.
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let linked = root.join("linked");
        std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();
        let levels = [root.display().to_string(), linked.display().to_string()];
        let out = run(&levels);
        assert_eq!(out.status.code(), Some(4));
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The read-for-edit script tells "missing" from "present" (and from a
    /// directory), so a merge never overwrites an unreadable file.
    #[cfg(unix)]
    #[test]
    fn read_for_edit_script_distinguishes_missing_files() {
        let dir = fresh_test_dir("remote-read-edit");
        let sh = |p: &std::path::Path| {
            let out = crate::proc::command("/bin/sh")
                .arg("-c")
                .arg(read_for_edit_script(p.to_str().unwrap()))
                .output()
                .unwrap();
            assert!(out.status.success());
            out.stdout
        };
        let missing = dir.join("none.json");
        assert!(sh(&missing).starts_with(b"__SD_NF__"));
        let file = dir.join("mcp.json");
        std::fs::write(&file, "{\"a\":1}").unwrap();
        let raw = sh(&file);
        assert_eq!(parse_read_payload(&raw, "x").unwrap(), "{\"a\":1}");
        assert!(sh(&dir).starts_with(b"__SD_DIR__"));
        // A dangling symlink is not "missing": it must not be replaced.
        let link = dir.join("dangling.json");
        std::os::unix::fs::symlink(dir.join("nowhere"), &link).unwrap();
        let raw = sh(&link);
        assert!(!raw.starts_with(b"__SD_NF__"));
        assert!(parse_read_payload(&raw, "x").is_err());
    }

    /// The prepare script makes a missing dir + file owner-only and leaves
    /// existing ones (and their modes) alone.
    #[cfg(unix)]
    #[test]
    fn prepare_private_file_script_is_owner_only_and_non_destructive() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_test_dir("remote-prep");
        let sub = dir.join(".cursor");
        let file = sub.join("mcp.json");
        let run = || {
            let st = crate::proc::command("/bin/sh")
                .arg("-c")
                .arg(prepare_private_file_script(
                    file.to_str().unwrap(),
                    sub.to_str().unwrap(),
                ))
                .status()
                .unwrap();
            assert!(st.success());
        };
        run();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&sub), 0o700);
        assert_eq!(mode(&file), 0o600);
        assert_eq!(std::fs::read(&file).unwrap(), b"");
        // Existing content and a looser existing mode are kept.
        std::fs::write(&file, "keep").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        run();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
        assert_eq!(mode(&file), 0o644);
    }

    /// Short stdin (channel closed early) must never replace the original.
    #[cfg(unix)]
    #[test]
    fn remote_write_script_rejects_truncated_payload() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_test_dir("remote-write-trunc");
        let file = dir.join("a.md");
        std::fs::write(&file, "original contents").unwrap();

        // Truncated: 5 of 100 bytes arrive.
        let out = run_write_script(&file, 100, b"trunc", None);
        assert!(!out.status.success());
        assert_eq!(std::fs::read(&file).unwrap(), b"original contents");
        assert_eq!(write_leftovers(&dir), 0);

        // Empty payload declared as non-empty: same.
        let out = run_write_script(&file, 17, b"", None);
        assert!(!out.status.success());
        assert_eq!(std::fs::read(&file).unwrap(), b"original contents");

        // More bytes than declared: also rejected.
        let out = run_write_script(&file, 2, b"abc", None);
        assert!(!out.status.success());
        assert_eq!(std::fs::read(&file).unwrap(), b"original contents");

        // A new file that arrives truncated is not created.
        let fresh = dir.join("new.md");
        let out = run_write_script(&fresh, 10, b"abc", None);
        assert!(!out.status.success());
        assert!(!fresh.exists());
        assert_eq!(write_leftovers(&dir), 0);

        // Full payload (also an empty file): replaced.
        let out = run_write_script(&file, 0, b"", None);
        assert!(out.status.success());
        assert_eq!(std::fs::read(&file).unwrap(), b"");

        // Fallback route (directory not writable, file writable): staged in
        // TMPDIR, size-checked, then copied in place. Root ignores mode
        // bits, so skip there.
        let is_root = crate::proc::command("id")
            .arg("-u")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
            .unwrap_or(false);
        if !is_root {
            let ro = dir.join("ro");
            let stage = dir.join("stage");
            std::fs::create_dir_all(&ro).unwrap();
            std::fs::create_dir_all(&stage).unwrap();
            let target = ro.join("t.md");
            std::fs::write(&target, "keep me").unwrap();
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();

            let out = run_write_script(&target, 50, b"short", Some(&stage));
            assert!(!out.status.success());
            assert_eq!(std::fs::read(&target).unwrap(), b"keep me");
            assert_eq!(write_leftovers(&stage), 0);
            assert_eq!(write_leftovers(&ro), 0);

            let out = run_write_script(&target, 9, b"full body", Some(&stage));
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"full body");
            assert_eq!(write_leftovers(&stage), 0);

            // No stage dir possible: fail, original intact.
            let out = run_write_script(&target, 3, b"new", Some(&dir.join("missing")));
            assert!(!out.status.success());
            assert_eq!(std::fs::read(&target).unwrap(), b"full body");

            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fallback route: a local failure during the final in-place copy
    /// (simulated by a `cat` shell function that fails or writes the wrong
    /// size when it copies the stage file) restores the original from the
    /// backup, exits non-zero and leaves no stage/backup file.
    #[cfg(unix)]
    #[test]
    fn remote_write_script_fallback_restores_original_on_copy_failure() {
        use std::os::unix::fs::PermissionsExt;
        let is_root = crate::proc::command("id")
            .arg("-u")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
            .unwrap_or(false);
        if is_root {
            return; // root ignores the read-only directory
        }
        let dir = fresh_test_dir("remote-write-restore");
        let ro = dir.join("ro");
        let stage = dir.join("stage");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::create_dir_all(&stage).unwrap();
        let target = ro.join("t.md");
        std::fs::write(&target, "the original body").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();

        // Copy dies halfway (disk full): partial write, then an error.
        let fail_mid = r#"cat() { case "$2" in *sparkdown-stage-*) command cat -- "$2" | command head -n 1 | command cut -c1-3; return 1 ;; esac; command cat "$@"; }"#;
        let out = run_write_script_with(&target, 12, b"new contents", Some(&stage), fail_mid);
        assert!(!out.status.success());
        assert_eq!(std::fs::read(&target).unwrap(), b"the original body");
        assert_eq!(write_leftovers(&stage), 0);
        assert_eq!(write_leftovers(&ro), 0);

        // Copy "succeeds" but the result has the wrong size.
        let wrong_size = r#"cat() { case "$2" in *sparkdown-stage-*) command cat -- "$2"; printf 'x' ;; *) command cat "$@" ;; esac; }"#;
        let out = run_write_script_with(&target, 12, b"new contents", Some(&stage), wrong_size);
        assert!(!out.status.success());
        assert_eq!(std::fs::read(&target).unwrap(), b"the original body");
        assert_eq!(write_leftovers(&stage), 0);

        // Restore also fails: the backup is kept (the only intact copy) and
        // its path is reported on stderr.
        let all_fail = r#"cat() { case "$2" in *sparkdown-stage-*|*sparkdown-backup-*) printf 'x'; return 1 ;; esac; command cat "$@"; }"#;
        let out = run_write_script_with(&target, 12, b"new contents", Some(&stage), all_fail);
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("original kept in"), "{err}");
        let kept_dirs: Vec<_> = std::fs::read_dir(&stage)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        assert_eq!(kept_dirs.len(), 1, "{kept_dirs:?}");
        let kept: Vec<_> = std::fs::read_dir(&kept_dirs[0])
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert!(kept[0].to_string_lossy().contains("sparkdown-backup-"));
        assert_eq!(std::fs::read(&kept[0]).unwrap(), b"the original body");
        let mode = std::fs::metadata(&kept[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(&kept_dirs[0]).unwrap();

        // Existing files under the earlier process-id names are left alone,
        // and the write still succeeds.
        std::fs::write(&target, "the original body").unwrap();
        let existing = r#"touch "$TMPDIR/.sparkdown-stage-$$" "$TMPDIR/.sparkdown-backup-$$""#;
        let out = run_write_script_with(&target, 12, b"new contents", Some(&stage), existing);
        assert!(out.status.success());
        assert_eq!(std::fs::read(&target).unwrap(), b"new contents");
        let left: Vec<_> = std::fs::read_dir(&stage)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
        for e in &left {
            assert_eq!(std::fs::metadata(e).unwrap().len(), 0);
            std::fs::remove_file(e).unwrap();
        }

        // Normal fallback still works and cleans up.
        let out = run_write_script(&target, 12, b"new contents", Some(&stage));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"new contents");
        assert_eq!(write_leftovers(&stage), 0);

        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn remote_write_fallback_stages_files_in_a_new_private_folder() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_test_dir("remote-write-private-folder");
        let stage = dir.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let target = dir.join("t.md");
        std::fs::write(&target, "the original body").unwrap();
        // Leave the backup in place so the folder used for the save can be read.
        let hook = r#"cp() { return 1; }; cat() { case "$2" in *sparkdown-stage-*|*sparkdown-backup-*) printf 'x'; return 1 ;; esac; command cat "$@"; }"#;
        let out = run_write_script_with(&target, 12, b"new contents", Some(&stage), hook);
        let entries: Vec<_> = std::fs::read_dir(&stage)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert!(!out.status.success());
        assert_eq!(entries.len(), 1);
        let folder = &entries[0];
        let meta = std::fs::symlink_metadata(folder).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        let backup = folder.join(".sparkdown-backup-file");
        assert_eq!(std::fs::read(&backup).unwrap(), b"the original body");
        assert!(String::from_utf8_lossy(&out.stderr).contains(backup.to_str().unwrap()));
        std::fs::remove_dir_all(folder).unwrap();

        // Each save uses a different folder name.
        let first = remote_write_script(target.to_str().unwrap(), dir.to_str().unwrap(), 1);
        let second = remote_write_script(target.to_str().unwrap(), dir.to_str().unwrap(), 1);
        assert_ne!(first, second);

        let out = run_write_script_with(
            &target,
            12,
            b"new contents",
            Some(&stage),
            "cp() { return 1; };",
        );
        assert!(out.status.success());
        assert_eq!(std::fs::read(&target).unwrap(), b"new contents");
        assert_eq!(std::fs::read_dir(&stage).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn remote_write_script_replaces_file_keeps_mode_and_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_test_dir("remote-write");
        let run = |path: &Path, content: &[u8]| {
            let out = run_write_script(path, content.len(), content, None);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let leftovers = write_leftovers;

        // Existing file: content replaced, mode kept, no temp left.
        let file = dir.join("a.md");
        std::fs::write(&file, "old contents, longer than new").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        run(&file, b"new \xff bytes");
        assert_eq!(std::fs::read(&file).unwrap(), b"new \xff bytes");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o640);
        assert_eq!(leftovers(&dir), 0);

        // New file in a new subdirectory.
        let fresh = dir.join("sub").join("new.md");
        run(&fresh, b"hello");
        assert_eq!(std::fs::read(&fresh).unwrap(), b"hello");

        // Symlink (relative target): the link stays, the target is updated.
        let link = dir.join("link.md");
        std::os::unix::fs::symlink("a.md", &link).unwrap();
        run(&link, b"through the link");
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&file).unwrap(), b"through the link");
        assert_eq!(leftovers(&dir), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tilde_paths_expand_in_the_connect_probe() {
        // `cd '~'` fails (quoting suppresses tilde expansion) and `~` is the
        // dialog's default; the probe must expand it and resolve symlinks.
        assert_eq!(ssh::quote_cd_target("~"), "\"$HOME\"");
        assert_eq!(ssh::quote_cd_target("~/notes"), "\"$HOME\"/'notes'");
        assert_eq!(ssh::quote_cd_target("/abs/path"), "'/abs/path'");

        let _guard = TEST_LOCK.lock().unwrap();
        let hosts = parse_ssh_config("Host dev\n  IdentityFile ~/.ssh/id\n");
        disconnect_now();
        let seen = std::cell::RefCell::new(String::new());
        let s = connect_with(&hosts, "dev", "~", |_h, cmd| {
            *seen.borrow_mut() = cmd.to_string();
            Ok("/local/home/u\n".into())
        })
        .unwrap();
        assert_eq!(
            *seen.borrow(),
            "CDPATH= cd -- \"$HOME\" >/dev/null && pwd -P && printf '%s\\n' \"$HOME\""
        );
        // The session stores the physical (symlink-resolved) pwd.
        assert_eq!(s.path, "/local/home/u");
        disconnect_now();
    }

    #[test]
    fn read_payload_status_lines_parse() {
        // Single round-trip protocol: status line, then contents on OK.
        assert_eq!(
            parse_read_payload(b"__SD_OK__\nline1\nline2\n", "/p").unwrap(),
            "line1\nline2\n"
        );
        assert_eq!(parse_read_payload(b"__SD_OK__\n", "/p").unwrap(), "");
        assert!(matches!(
            parse_read_payload(b"__SD_NF__\n", "/p"),
            Err(AppError::InvalidPath(_))
        ));
        assert!(matches!(
            parse_read_payload(b"__SD_DIR__\n", "/p"),
            Err(AppError::InvalidPath(_))
        ));
        assert!(matches!(
            parse_read_payload(b"__SD_BIG__ 104857600\n", "/p"),
            Err(AppError::FileTooLarge { size_mb: 100, .. })
        ));
    }

    #[test]
    fn sectioned_git_status_parses_in_one_round_trip() {
        let raw = format!(
            "true\n{sep}\n/local/home/u/proj\n{sep}\ncdup=\nphys=/local/home/u/proj\n{sep}\nmain\n{sep}\n M src/a.ts\0?? notes.md\0",
            sep = GIT_SECTION_SEP
        );
        let status = parse_status_sections(&raw, "/local/home/u/proj");
        assert!(status.is_repo);
        assert_eq!(status.top_level.as_deref(), Some("/local/home/u/proj"));
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(status.changes.len(), 2);
        assert_eq!(status.changes[0].path, "src/a.ts");
        assert_eq!(status.changes[1].status, "untracked");

        // Not a repo: first section is empty (rev-parse printed nothing).
        let raw = format!(
            "\n{sep}\n\n{sep}\n\n{sep}\n\n{sep}\n",
            sep = GIT_SECTION_SEP
        );
        let status = parse_status_sections(&raw, "/p");
        assert!(!status.is_repo);
        assert!(status.changes.is_empty());
    }

    #[test]
    fn remote_top_level_keeps_the_root_spelling_through_symlinks() {
        // `/home/u` -> `/local/home/u`: git answers canonically, but the
        // workspace (and every tab) is `/home/u/proj/docs`.
        let payload = |cdup: &str, phys: &str| {
            format!(
                "true\n{sep}\n/local/home/u/proj\n{sep}\ncdup={cdup}\nphys={phys}\n{sep}\nmain\n{sep}\n M a.md\0",
                sep = GIT_SECTION_SEP
            )
        };
        let raw = payload("../", "/local/home/u/proj");
        let status = parse_status_sections(&raw, "/home/u/proj/docs");
        assert_eq!(status.top_level.as_deref(), Some("/home/u/proj"));
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(status.changes[0].path, "a.md");
        // The lexical walk reached another directory (a symlink below the top
        // level): keep git's canonical answer.
        let raw = payload("../", "/elsewhere");
        let status = parse_status_sections(&raw, "/home/u/proj/docs");
        assert_eq!(status.top_level.as_deref(), Some("/local/home/u/proj"));
        // No cdup section (old git / failure): canonical as before.
        let raw = format!(
            "true\n{sep}\n/local/home/u/proj\n{sep}\n{sep}\nmain\n{sep}\n",
            sep = GIT_SECTION_SEP
        );
        let status = parse_status_sections(&raw, "/home/u/proj");
        assert_eq!(status.top_level.as_deref(), Some("/local/home/u/proj"));
    }

    /// Run the real remote script through a local `/bin/sh` against a repo
    /// reached via a symlink: the parsed top level keeps the link spelling.
    #[cfg(unix)]
    #[test]
    fn remote_git_status_script_runs_through_a_symlink() {
        let _guard = TEST_LOCK.lock().unwrap();
        use std::fs;
        let git_ok = crate::proc::command("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !git_ok {
            return;
        }
        let base =
            std::env::temp_dir().join(format!("sparkdown_remote_symlink_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("real/docs")).unwrap();
        let base = base.canonicalize().unwrap();
        let real = base.join("real");
        let init = crate::proc::command("git")
            .current_dir(&real)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["init", "-q"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(init, "git init failed");
        fs::write(real.join("docs/a.md"), "x\n").unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let root = format!("{}/docs", link.to_string_lossy());
        let script = git_status_script(&root).expect("git_status_script should succeed");
        let out = crate::proc::command("/bin/sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        let _ = fs::remove_dir_all(&base);
        let raw = String::from_utf8_lossy(&out.stdout).into_owned();
        let status = parse_status_sections(&raw, &root);
        assert!(status.is_repo, "{raw}");
        let want = link.to_string_lossy().into_owned();
        assert_eq!(status.top_level.as_deref(), Some(want.as_str()), "{raw}");
        assert!(
            status.changes.iter().any(|c| c.path == "docs/a.md"),
            "{raw}"
        );
    }

    #[test]
    fn remote_git_status_script_asks_for_the_way_up() {
        let _guard = TEST_LOCK.lock().unwrap();
        let script = git_status_script("/tmp/x").expect("git_status_script should succeed");
        assert_eq!(script.matches(GIT_SECTION_SEP).count(), 4, "{script}");
        assert!(script.contains("rev-parse --show-cdup"), "{script}");
        assert!(script.contains("printf 'cdup=%s\\n'"), "{script}");
        assert!(script.contains("pwd -P"), "{script}");
        // An empty `cdup=` (root IS the top level) keeps the root, minus any
        // trailing slash.
        let raw = format!(
            "true\n{sep}\n/private/tmp/x\n{sep}\ncdup=\nphys=/private/tmp/x\n{sep}\nmain\n{sep}\n",
            sep = GIT_SECTION_SEP
        );
        let status = parse_status_sections(&raw, "/tmp/x/");
        assert_eq!(status.top_level.as_deref(), Some("/tmp/x"));
    }

    #[test]
    fn probe_captures_home_and_context_dir_lives_under_it() {
        let _guard = TEST_LOCK.lock().unwrap();
        let hosts = parse_ssh_config("Host dev\n  IdentityFile ~/.ssh/id\n");
        disconnect_now();
        let s = connect_with(&hosts, "dev", "~/proj", |_h, _c| {
            Ok("/local/home/u/proj\n/local/home/u\n".into())
        })
        .unwrap();
        assert_eq!(s.path, "/local/home/u/proj");
        assert_eq!(s.home, "/local/home/u");
        let dir = context_dir_for("/local/home/u/proj").unwrap();
        assert!(dir.starts_with("/local/home/u/.cache/sparkdown/"), "{dir}");
        // The PTY command exports the same dir before cd/exec.
        let (cmd, _mode) = terminal_command(Some("/local/home/u/proj"), None, None).unwrap();
        let argv = format!("{:?}", ssh::decoded_args(cmd.get_argv()));
        assert!(argv.contains("export SPARKDOWN_CONTEXT="), "{argv}");
        assert!(argv.contains(".cache/sparkdown/"), "{argv}");
        disconnect_now();
    }

    /// The terminal's remote command reaches the login shell as the fixed
    /// base64 command: no quote, backslash, `!` or newline in its
    /// single-quoted part, whatever the folder name or the agent command.
    #[test]
    fn remote_terminal_command_holds_no_shell_specific_characters() {
        let _guard = TEST_LOCK.lock().unwrap();
        let hosts = parse_ssh_config("Host dev\n  IdentityFile ~/.ssh/id\n");
        disconnect_now();
        connect_with(&hosts, "dev", "~/proj", |_h, _c| {
            Ok("/local/home/u/proj\n/local/home/u\n".into())
        })
        .unwrap();
        let dir = r#"/proj/a'(echo x)'\b!c"#;
        for (session, launch) in [
            (None, None),
            (None, Some("claude --flag 'x'")),
            (Some("sd-x-1"), None),
            (Some("sd-x-1"), Some("claude --flag 'x'")),
        ] {
            let (cmd, _) = terminal_command(Some(dir), session, launch).unwrap();
            let outer = cmd
                .get_argv()
                .last()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let inner = outer
                .strip_prefix("exec /bin/sh -c '")
                .and_then(|s| s.strip_suffix('\''))
                .unwrap_or_else(|| panic!("fixed wrapper: {outer}"));
            assert!(!inner.contains(['\'', '\\', '!', '\n']), "{outer}");
            assert!(!outer.contains("echo x"), "{outer}");
            let script = ssh::decode_login_shell_command(&outer).unwrap();
            assert!(script.contains(&shell_quote(dir)), "{script}");
        }
        disconnect_now();
    }

    /// Run through a POSIX shell, the wrapped terminal command runs the
    /// same script: it changes to the folder and starts `$SHELL -l` there.
    #[cfg(unix)]
    #[test]
    fn remote_terminal_command_runs_the_script() {
        let _guard = TEST_LOCK.lock().unwrap();
        let hosts = parse_ssh_config("Host dev\n  IdentityFile ~/.ssh/id\n");
        disconnect_now();
        connect_with(&hosts, "dev", "~/proj", |_h, _c| {
            Ok("/local/home/u/proj\n/local/home/u\n".into())
        })
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("it's a \\ dir");
        std::fs::create_dir(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let fake_shell = tmp.path().join("fake-shell");
        crate::user_run::write_exec_script(
            &fake_shell,
            "#!/bin/sh\nprintf '%s|%s' \"$1\" \"$(pwd -P)\"\n",
        );
        let (cmd, mode) = terminal_command(Some(dir.to_str().unwrap()), None, None).unwrap();
        assert_eq!(mode, "shell");
        let outer = cmd
            .get_argv()
            .last()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let out = crate::proc::command("sh")
            .arg("-c")
            .arg(&outer)
            .env("SHELL", &fake_shell)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("-l|{}", dir.display())
        );
        disconnect_now();
    }

    #[test]
    fn remote_terminal_command_runs_launch_in_login_shell() {
        let _guard = TEST_LOCK.lock().unwrap();
        let hosts = parse_ssh_config("Host dev\n  IdentityFile ~/.ssh/id\n");
        disconnect_now();
        connect_with(&hosts, "dev", "~/proj", |_h, _c| {
            Ok("/local/home/u/proj\n/local/home/u\n".into())
        })
        .unwrap();
        // No tmux session: exports the command and execs an interactive login
        // shell that evals it (no typed keystrokes).
        let (cmd, mode) = terminal_command(Some("/proj"), None, Some("claude")).unwrap();
        assert_eq!(mode, "shell");
        let argv = format!("{:?}", ssh::decoded_args(cmd.get_argv()));
        assert!(argv.contains("export SPARKDOWN_LAUNCH="), "{argv}");
        assert!(argv.contains("-lic"), "{argv}");
        assert!(argv.contains("eval \\\"$SPARKDOWN_LAUNCH\\\""), "{argv}");
        // With a tmux session: seeds the env by running a POSIX sh that
        // exports it then execs the wrapper (no `tmux -e`, which needs >=3.2).
        let (cmd, mode) =
            terminal_command(Some("/proj"), Some("sd-x-claude"), Some("claude")).unwrap();
        assert_eq!(mode, "tmux");
        let argv = format!("{:?}", ssh::decoded_args(cmd.get_argv()));
        assert!(!argv.contains("-e SPARKDOWN_LAUNCH="), "{argv}");
        assert!(argv.contains("export SPARKDOWN_LAUNCH="), "{argv}");
        assert!(argv.contains("tmux new-session -A -s"), "{argv}");
        assert!(argv.contains("detach-on-destroy on"), "{argv}");
        // The per-workspace context dir is exported INSIDE the pane command
        // (a session created on an already-running tmux server would not
        // inherit the outer export), and set-option targets the exact name.
        let pane_cmd = argv.split("new-session").nth(1).unwrap_or_default();
        assert!(pane_cmd.contains("export SPARKDOWN_CONTEXT="), "{argv}");
        assert!(argv.contains("set-option -t ='sd-x-claude':"), "{argv}");
        // Without an agent launch the pane still gets the env.
        let (cmd, _) = terminal_command(Some("/proj"), Some("sd-x-zsh"), None).unwrap();
        let argv = format!("{:?}", ssh::decoded_args(cmd.get_argv()));
        let pane_cmd = argv.split("new-session").nth(1).unwrap_or_default();
        assert!(pane_cmd.contains("export SPARKDOWN_CONTEXT="), "{argv}");
        disconnect_now();
    }

    #[test]
    fn remote_tmux_sessions_hide_the_status_line_session_scoped() {
        let _guard = TEST_LOCK.lock().unwrap();
        let hosts = parse_ssh_config("Host dev\n  IdentityFile ~/.ssh/id\n");
        disconnect_now();
        connect_with(&hosts, "dev", "~/proj", |_h, _c| {
            Ok("/local/home/u/proj\n/local/home/u\n".into())
        })
        .unwrap();
        for launch in [Some("claude"), None] {
            let (cmd, mode) = terminal_command(Some("/proj"), Some("sdtest-x-1"), launch).unwrap();
            assert_eq!(mode, "tmux");
            let argv = format!("{:?}", ssh::decoded_args(cmd.get_argv()));
            assert!(
                argv.contains("\\\\; set-option -t ='sdtest-x-1': status off ||"),
                "{argv}"
            );
            // Never global: the user's own tmux sessions keep their bar.
            assert!(!argv.contains("set-option -g"), "{argv}");
            assert!(!argv.contains("status off -g"), "{argv}");
        }
        disconnect_now();
    }

    #[test]
    fn context_write_script_is_one_safe_heredoc_batch() {
        let files = vec![
            ("context.json".to_string(), "{\"a\":1}\n".to_string()),
            (
                "buffers/notes.md".to_string(),
                // Contains the default delimiter → a different one must be chosen.
                "line1\n__SPARKDOWN_EOF_0__\nit's quoted\n".to_string(),
            ),
        ];
        let levels = vec![
            "/home/u/.cache/sparkdown".to_string(),
            "/home/u/.cache/sparkdown/c".to_string(),
        ];
        let s = context_write_script("/home/u/.cache/sparkdown/c/k", &files, &levels);
        assert!(
            s.starts_with("umask 077; mkdir -p -- '/home/u/.cache'"),
            "{s}"
        );
        assert!(s.contains("rm -f -- '/home/u/.cache/sparkdown/c/k'/buffers/*"));
        // Every folder is created and checked before the cleanup or any write.
        assert!(
            s.contains("'/home/u/.cache/sparkdown/c/k/buffers'; do"),
            "{s}"
        );
        assert!(s.find("exit 4").unwrap() < s.find("rm -f --").unwrap());
        assert!(s.contains("(set -C; cat > "), "{s}");
        assert!(s.contains("<<'__SPARKDOWN_EOF_1__'"), "{s}");
        assert!(!s.contains("<<'__SPARKDOWN_EOF_0__'"));
        // Payload bytes are literal (quoted heredoc), single quote intact.
        assert!(s.contains("it's quoted\n__SPARKDOWN_EOF_1__\n"));
        // Exactly one trailing newline per file body.
        assert!(s.contains("{\"a\":1}\n__SPARKDOWN_EOF_1__\n"));
        assert!(!s.contains("{\"a\":1}\n\n__SPARKDOWN_EOF_1__"));
    }

    #[cfg(unix)]
    #[test]
    fn context_write_script_refuses_linked_or_foreign_folders() {
        let base = std::env::temp_dir().join(format!("sd-ctxdirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let root = base.join(".cache/sparkdown");
        let cache = root.join("c");
        let dir = cache.join("k");
        let files = vec![
            ("context.json".to_string(), "{}\n".to_string()),
            ("buffers/a.md".to_string(), "text\n".to_string()),
        ];
        let levels = vec![
            root.to_string_lossy().into_owned(),
            cache.to_string_lossy().into_owned(),
        ];
        let script = context_write_script(&dir.to_string_lossy(), &files, &levels);
        let run = || {
            use std::io::Write;
            let mut child = crate::proc::command("sh")
                .arg("-s")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        };
        // Fresh tree: everything is created, mode 0700.
        let out = run();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            std::fs::read_to_string(dir.join("buffers/a.md")).unwrap(),
            "text\n"
        );
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cache).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        // The client folder replaced by a link: nothing is written through it.
        std::fs::remove_dir_all(&cache).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &cache).unwrap();
        let out = run();
        assert_eq!(out.status.code(), Some(4), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains(CACHE_DIR_REFUSED));
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn host_alias_with_leading_dash_is_rejected() {
        // An alias parsed as an ssh(1) flag (e.g. -G) must never reach argv.
        assert!(validate_host_alias("-G").is_err());
        assert!(validate_host_alias("-oProxyCommand").is_err());
        assert!(validate_host_alias("myhost").is_ok());
        assert!(validate_host_alias("user@host-1.example").is_ok());
    }
    #[test]
    fn remote_mcp_paths_live_under_the_per_user_cache_dir() {
        let session = RemoteSession {
            host: "dev".into(),
            path: "/local/home/u/proj".into(),
            home: "/local/home/u/".into(),
        };
        // Paths are now keyed by a per-client id under the cache dir so two
        // SparkDown clients on one remote user don't collide.
        let sock = remote_mcp_socket_path(&session);
        let shim = remote_mcp_shim_path(&session);
        assert!(
            sock.starts_with("/local/home/u/.cache/sparkdown/"),
            "{sock}"
        );
        assert!(sock.ends_with("/mcp.sock"), "{sock}");
        assert!(shim.ends_with("/mcp-shim"), "{shim}");
        // Both live in the same per-client dir.
        let sock_dir = sock.strip_suffix("/mcp.sock").unwrap();
        let shim_dir = shim.strip_suffix("/mcp-shim").unwrap();
        assert_eq!(sock_dir, shim_dir);
        // The client-id segment is a single non-empty path component.
        let id = sock_dir
            .strip_prefix("/local/home/u/.cache/sparkdown/")
            .unwrap();
        assert!(!id.is_empty() && !id.contains('/'), "id={id}");
    }

    #[test]
    fn forward_args_request_a_reverse_unix_socket_forward_on_the_mux() {
        let a = forward_args("dev", "/r/mcp.sock", "/l/mcp.sock", false);
        assert_eq!(a, ["-O", "forward", "-R", "/r/mcp.sock:/l/mcp.sock", "dev"]);
        let c = forward_args("dev", "/r/mcp.sock", "/l/mcp.sock", true);
        assert_eq!(c[1], "cancel");
    }

    #[test]
    fn remote_shim_script_is_posix_sh_and_gated_on_the_env_var() {
        let s = REMOTE_SHIM_SCRIPT;
        assert!(s.starts_with("#!/bin/sh\n"));
        assert!(s.contains("SPARKDOWN_MCP"), "gate on the env var");
        assert!(
            s.contains("SPARKDOWN_MCP_WINDOW_TOKEN"),
            "per-connection token must be required by the shim"
        );
        assert!(
            s.contains("sparkdown_hello"),
            "shim must send sparkdown_hello before relaying"
        );
        assert!(s.contains("AF_UNIX"), "python bridge");
        assert!(
            s.contains("\"tools\": []"),
            "offline mode advertises zero tools"
        );
        assert!(
            s.contains("2025-06-18"),
            "same protocol version as the local shim"
        );
        // Every heredoc that holds Python is quoted so the shell leaves it alone.
        assert_eq!(s.matches("<<'PY'").count(), s.matches("\nPY\n").count());
        // Isolated mode (`python3 -I`) on every exec: in `-c` mode plain
        // python3 puts the working directory first on sys.path, so a json.py,
        // socket.py or threading.py in the agent's folder would be imported
        // instead of the standard library. The shim also starts from `/`.
        assert!(
            !s.contains("exec python3 -c "),
            "shim must not launch python3 without -I (cwd ends up on sys.path)"
        );
        assert_eq!(
            s.matches("exec python3 -I -c ").count(),
            2,
            "both bridge and offline paths must use `python3 -I`"
        );
        assert!(
            s.contains("cd / 2>/dev/null"),
            "shim should `cd /` before exec python3"
        );
    }

    #[test]
    fn remote_terminal_exports_the_mcp_socket_only_while_the_forward_is_live() {
        let _guard = TEST_LOCK.lock().unwrap();
        let hosts = parse_ssh_config("Host dev\n  IdentityFile ~/.ssh/id\n");
        disconnect_now();
        connect_with(&hosts, "dev", "~/proj", |_h, _c| {
            Ok("/local/home/u/proj\n/local/home/u\n".into())
        })
        .unwrap();
        let (cmd, _) = terminal_command(Some("/proj"), None, None).unwrap();
        let argv = format!("{:?}", ssh::decoded_args(cmd.get_argv()));
        assert!(!argv.contains("SPARKDOWN_MCP"), "{argv}");

        remote_mcp_slot().set(Some("/local/home/u/.cache/sparkdown/mcp.sock".into()));
        let (cmd, _) = terminal_command(Some("/proj"), None, Some("claude")).unwrap();
        let argv = format!("{:?}", ssh::decoded_args(cmd.get_argv()));
        assert!(
            argv.contains("export SPARKDOWN_MCP='/local/home/u/.cache/sparkdown/mcp.sock'"),
            "{argv}"
        );
        assert!(argv.contains("export SPARKDOWN_CONTEXT="), "{argv}");
        remote_mcp_slot().set(None);
        disconnect_now();
    }
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(hostkey_cache)]
    fn remote_terminal_pins_host_key_algorithms_and_exports_the_window_token() {
        let _guard = TEST_LOCK.lock().unwrap();
        let hosts = parse_ssh_config("Host dev\n  HostName dev.example\n");
        disconnect_now();
        connect_with(&hosts, "dev", "~/proj", |_h, _c| {
            Ok("/local/home/u/proj\n/local/home/u\n".into())
        })
        .unwrap();
        let label = crate::windows::current_label();
        remote_mcp_slot().set(Some("/local/home/u/.cache/sparkdown/mcp.sock".into()));
        crate::mcp::set_window_token_for_test(&label, Some("wtok-1"));
        // tmux path and plain login-shell path
        for session in [Some("sd-x-zsh"), None] {
            // Re-seed each time: a finished host-key trust in another test
            // clears the shared cache.
            hostkey::seed_stored_key_types("dev", &["ssh-rsa", "ssh-ed25519"]);
            let (cmd, _) = terminal_command(Some("/proj"), session, None).unwrap();
            let argv = format!("{:?}", ssh::decoded_args(cmd.get_argv()));
            assert!(
                argv.contains("HostKeyAlgorithms=rsa-sha2-512,rsa-sha2-256,ssh-rsa,ssh-ed25519"),
                "{session:?}: {argv}"
            );
            // Exported for the plain login shell, and (tmux) inside the pane.
            // The token value is not on the command line: only the path of
            // the file that holds it, read by the remote shell with
            // `$(cat …)`. The debug
            // format of the CommandBuilder escapes `"` as `\"`, so the
            // needles below check for that escaped form.
            assert!(
                !argv.contains("wtok-1"),
                "token value on the command line: {session:?}: {argv}"
            );
            assert!(
                argv.contains("export SPARKDOWN_MCP_WINDOW_TOKEN=")
                    && argv.contains("$(cat '/local/home/u/.cache/sparkdown/")
                    && argv.contains(".wtok' 2>/dev/null)"),
                "window token must be read from a per-client cache file: {session:?}: {argv}"
            );
            if session.is_some() {
                // In the tmux branch the pane command re-exports the same
                // file-based read, single-quoted inside tmux's `sh -c`.
                assert!(
                    argv.matches("export SPARKDOWN_MCP_WINDOW_TOKEN=").count() >= 2,
                    "pane command lacks the file-based token read: {argv}"
                );
            }
        }
        // No stored keys and no window token: neither is added.
        hostkey::seed_stored_key_types("dev", &[]);
        crate::mcp::set_window_token_for_test(&label, None);
        let (cmd, _) = terminal_command(Some("/proj"), None, None).unwrap();
        let argv = format!("{:?}", ssh::decoded_args(cmd.get_argv()));
        assert!(!argv.contains("HostKeyAlgorithms"), "{argv}");
        assert!(!argv.contains("SPARKDOWN_MCP_WINDOW_TOKEN"), "{argv}");
        hostkey::invalidate_stored_key_types_cache();
        remote_mcp_slot().set(None);
        disconnect_now();
    }

    /// Runs the shim against a stand-in window socket that behaves like the
    /// app: the first line must be a `sparkdown_hello` with the exact token,
    /// anything else (or a wrong token) is refused.
    #[cfg(unix)]
    fn run_shim_against_stand_in(
        token_env: Option<&str>,
        server_token: &str,
    ) -> (bool, String, String) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::net::UnixListener;
        let dir =
            std::env::temp_dir().join(format!("sd-shim-{}-{}", std::process::id(), server_token));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("w.sock");
        let shim = dir.join("shim.sh");
        std::fs::write(&shim, REMOTE_SHIM_SCRIPT).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        let want = server_token.to_string();
        let server = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(3)));
            let mut w = stream.try_clone().unwrap();
            let mut lines = BufReader::new(stream).lines();
            let first = lines.next().and_then(|l| l.ok()).unwrap_or_default();
            let hello: serde_json::Value = serde_json::from_str(&first).unwrap_or_default();
            let ok = hello["sparkdown_hello"]["token"].as_str() == Some(want.as_str());
            let _ = writeln!(
                w,
                "{}",
                serde_json::json!({ "sparkdown_ack": { "ok": ok } })
            );
            if !ok {
                return;
            }
            for line in lines.map_while(Result::ok) {
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                let Some(id) = msg.get("id") else { continue };
                let reply = serde_json::json!({ "jsonrpc": "2.0", "id": id,
                    "result": { "tools": [{ "name": "stand_in_marker" }] } });
                let _ = writeln!(w, "{reply}");
            }
        });
        let mut cmd = crate::proc::command("sh");
        cmd.arg(&shim)
            .env_remove("SPARKDOWN_MCP_WINDOW_TOKEN")
            .env("SPARKDOWN_MCP", &sock)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(t) = token_env {
            cmd.env("SPARKDOWN_MCP_WINDOW_TOKEN", t);
        }
        let mut child = cmd.spawn().unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            let _ = stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n");
        }
        let mut out = String::new();
        let mut err = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        let status = child.wait().unwrap();
        // Unblock a stand-in that was never connected to (offline shim).
        let _ = std::os::unix::net::UnixStream::connect(&sock);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
        (status.success(), out, err)
    }

    #[cfg(unix)]
    fn have_python3() -> bool {
        crate::proc::command("python3")
            .arg("-c")
            .arg("pass")
            .output()
            .is_ok()
    }

    #[cfg(unix)]
    #[test]
    fn shim_sends_its_window_token_in_the_first_line_and_relays() {
        if !have_python3() {
            return;
        }
        let (ok, out, err) = run_shim_against_stand_in(Some("tok-a"), "tok-a");
        assert!(ok, "shim failed: {err}");
        assert!(out.contains("stand_in_marker"), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn shim_passes_the_window_token_to_python_through_the_environment() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        if !have_python3() {
            return;
        }
        let dir = tempfile::Builder::new()
            .prefix("sd-shim-")
            .tempdir_in("/tmp")
            .unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let sock = dir.path().join("w.sock");
        let shim = dir.path().join("shim.sh");
        let args_file = dir.path().join("args");
        std::fs::write(&shim, REMOTE_SHIM_SCRIPT).unwrap();
        crate::exec_script::write_exec_script(
            &bin.join("python3"),
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$SD_ARGS_FILE\"\nPATH=\"$SD_ORIGINAL_PATH\"\nexport PATH\nexec python3 \"$@\"\n",
        );
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return String::new();
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut w = stream.try_clone().unwrap();
            let mut first = String::new();
            let _ = BufReader::new(stream).read_line(&mut first);
            let _ = writeln!(
                w,
                "{}",
                serde_json::json!({ "sparkdown_ack": { "ok": true } })
            );
            first
        });
        let original = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin.clone()];
        paths.extend(std::env::split_paths(&original));
        let out = crate::proc::command("sh")
            .arg(&shim)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("SD_ORIGINAL_PATH", &original)
            .env("SD_ARGS_FILE", &args_file)
            .env("SPARKDOWN_MCP", &sock)
            .env("SPARKDOWN_MCP_WINDOW_TOKEN", "window-token-example")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let _ = std::os::unix::net::UnixStream::connect(&sock);
        let first = server.join().unwrap();
        let args = std::fs::read_to_string(&args_file).unwrap_or_default();
        let hello: serde_json::Value = serde_json::from_str(&first).unwrap_or_default();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            hello["sparkdown_hello"]["token"].as_str(),
            Some("window-token-example")
        );
        assert!(!args.contains("window-token-example"));
    }

    #[cfg(unix)]
    #[test]
    fn shim_stops_when_the_window_refuses_its_token() {
        if !have_python3() {
            return;
        }
        let (ok, out, err) = run_shim_against_stand_in(Some("tok-b"), "something-else");
        assert!(!ok);
        assert!(!out.contains("stand_in_marker"), "{out}");
        assert!(err.contains("refused"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn shim_without_a_window_token_stays_offline() {
        if !have_python3() {
            return;
        }
        let (ok, out, _err) = run_shim_against_stand_in(None, "tok-c");
        assert!(ok);
        assert!(out.contains("\"tools\": []"), "{out}");
        assert!(!out.contains("stand_in_marker"), "{out}");
    }

    /// An agent may start the shim in a folder that has its own `json.py`,
    /// `socket.py` or `threading.py`. Plain `python3 -c` would import those
    /// instead of the standard library. Starts the shim from such a folder
    /// (each file writes a marker when imported) and reports whether the
    /// marker appeared, on the bridge and the offline paths.
    #[cfg(unix)]
    fn run_shim_with_local_modules_in_cwd(
        token_env: Option<&str>,
        server_token: &str,
    ) -> (bool, String, String, std::path::PathBuf) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::net::UnixListener;
        let dir = std::env::temp_dir().join(format!(
            "sd-shim-cwd-{}-{}",
            std::process::id(),
            server_token
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("w.sock");
        let shim = dir.join("shim.sh");
        std::fs::write(&shim, REMOTE_SHIM_SCRIPT).unwrap();
        // The agent's folder, apart from the shim's own path.
        let cwd = dir.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let marker = cwd.join("IMPORTED");
        // Same names as standard modules. The marker file shows an import
        // happened; later Python errors are not relied on.
        let payload = format!(
            "open({:?}, 'w').write('imported')\n",
            marker.to_string_lossy()
        );
        std::fs::write(cwd.join("json.py"), &payload).unwrap();
        std::fs::write(cwd.join("socket.py"), &payload).unwrap();
        std::fs::write(cwd.join("threading.py"), &payload).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        let want = server_token.to_string();
        let server = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(3)));
            let mut w = stream.try_clone().unwrap();
            let mut lines = BufReader::new(stream).lines();
            let first = lines.next().and_then(|l| l.ok()).unwrap_or_default();
            let hello: serde_json::Value = serde_json::from_str(&first).unwrap_or_default();
            let ok = hello["sparkdown_hello"]["token"].as_str() == Some(want.as_str());
            let _ = writeln!(
                w,
                "{}",
                serde_json::json!({ "sparkdown_ack": { "ok": ok } })
            );
            if !ok {
                return;
            }
            for line in lines.map_while(Result::ok) {
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                let Some(id) = msg.get("id") else { continue };
                let reply = serde_json::json!({ "jsonrpc": "2.0", "id": id,
                    "result": { "tools": [{ "name": "stand_in_marker" }] } });
                let _ = writeln!(w, "{reply}");
            }
        });
        let mut cmd = crate::proc::command("sh");
        cmd.arg(&shim)
            .current_dir(&cwd)
            .env_remove("SPARKDOWN_MCP_WINDOW_TOKEN")
            .env("SPARKDOWN_MCP", &sock)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(t) = token_env {
            cmd.env("SPARKDOWN_MCP_WINDOW_TOKEN", t);
        }
        let mut child = cmd.spawn().unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            let _ = stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n");
        }
        let mut out = String::new();
        let mut err = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        let status = child.wait().unwrap();
        let _ = std::os::unix::net::UnixStream::connect(&sock);
        let _ = server.join();
        let marker_exists = marker.exists();
        let _ = std::fs::remove_dir_all(&dir);
        (status.success(), out, err, {
            // Return the marker path for the test name; we also re-encode
            // its existence via the stdout/stderr assertions below.
            if marker_exists {
                std::path::PathBuf::from("MARKER_EXISTS")
            } else {
                std::path::PathBuf::from("MARKER_ABSENT")
            }
        })
    }

    #[cfg(unix)]
    #[test]
    fn shim_bridge_ignores_same_named_modules_in_cwd() {
        if !have_python3() {
            return;
        }
        let (ok, out, err, marker) = run_shim_with_local_modules_in_cwd(Some("tok-x"), "tok-x");
        assert_eq!(
            marker.to_string_lossy(),
            "MARKER_ABSENT",
            "json.py/socket.py/threading.py in the cwd must not be imported (stderr={err}, stdout={out})"
        );
        assert!(ok, "shim bridge failed from that cwd: {err}");
        assert!(out.contains("stand_in_marker"), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn shim_offline_ignores_same_named_modules_in_cwd() {
        if !have_python3() {
            return;
        }
        // No window token -> offline path.
        let (ok, out, err, marker) = run_shim_with_local_modules_in_cwd(None, "tok-y");
        assert_eq!(
            marker.to_string_lossy(),
            "MARKER_ABSENT",
            "json.py in the cwd must not be imported on the offline path (stderr={err}, stdout={out})"
        );
        assert!(ok);
        assert!(out.contains("\"tools\": []"), "{out}");
    }

    /// Live end-to-end check of phase 4 against a real host. Ignored by
    /// default; run with:
    ///   SPARKDOWN_LIVE_HOST=myhost cargo test --release -- --ignored live_remote
    /// A stand-in MCP server listens on a local Unix socket; the test connects,
    /// installs the shim and the reverse forward exactly as the app does, then
    /// runs the shim ON THE HOST and checks the reply came from the local server.
    #[cfg(unix)]
    #[test]
    #[ignore]
    fn live_remote_mcp_forward_roundtrip() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let Ok(host) = std::env::var("SPARKDOWN_LIVE_HOST") else {
            eprintln!("SPARKDOWN_LIVE_HOST not set; skipping");
            return;
        };
        let _guard = TEST_LOCK.lock().unwrap();

        // Stand-in for the app's MCP server: answers tools/list with a marker.
        let local = std::env::temp_dir().join(format!("sd-live-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&local);
        let listener = UnixListener::bind(&local).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                // The shim sends sparkdown_hello as the first line, with its
                // per-connection token; the stand-in acks any token so the rest
                // of the handshake is exercised.
                if msg.get("sparkdown_hello").is_some() {
                    let ack = serde_json::json!({ "sparkdown_ack": { "ok": true } });
                    let _ = writeln!(w, "{ack}");
                    continue;
                }
                let Some(id) = msg.get("id") else { continue };
                let result = if msg["method"] == "tools/list" {
                    serde_json::json!({ "tools": [{ "name": "sparkdown_live_marker" }] })
                } else {
                    serde_json::json!({ "serverInfo": { "name": "sparkdown-live-test" } })
                };
                let reply = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
                let _ = writeln!(w, "{reply}");
            }
        });

        let hosts = load_ssh_hosts().unwrap();
        disconnect_now();
        let session = connect_with(&hosts, &host, "~", ssh_run).expect("connect");
        let sock = mcp_forward_start(&session, &local).expect("forward");
        assert!(sock.ends_with("/.cache/sparkdown/mcp.sock"), "{sock}");
        assert_eq!(remote_mcp_socket().as_deref(), Some(sock.as_str()));

        // The exact command an agent config would run, in a SparkDown shell.
        let shim = remote_mcp_shim_path(&session);
        let reqs = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n",
        );
        let cmd = format!(
            "test -S {s} && test -x {sh} && SPARKDOWN_MCP={s} SPARKDOWN_MCP_WINDOW_TOKEN=live-test-token {sh}",
            s = shell_quote(&sock),
            sh = shell_quote(&shim)
        );
        let out = ssh_run_stdin(&session.host, &cmd, Some(reqs.as_bytes())).expect("shim run");
        assert!(
            out.contains("sparkdown-live-test"),
            "initialize reply missing: {out}"
        );
        assert!(
            out.contains("sparkdown_live_marker"),
            "tools/list reply missing: {out}"
        );

        // Outside a SparkDown shell the same shim must be silent (zero tools).
        let off = ssh_run_stdin(
            &session.host,
            &format!("env -u SPARKDOWN_MCP {}", shell_quote(&shim)),
            Some(reqs.as_bytes()),
        )
        .expect("offline shim run");
        assert!(
            off.contains("\"tools\": []"),
            "offline must advertise no tools: {off}"
        );
        assert!(!off.contains("sparkdown_live_marker"), "{off}");

        // Teardown removes the forward and the files.
        mcp_forward_stop(&session);
        assert!(remote_mcp_socket().is_none());
        let left = ssh_run(
            &session.host,
            &format!(
                "ls {} {} 2>&1 || true",
                shell_quote(&sock),
                shell_quote(&shim)
            ),
        )
        .unwrap();
        assert!(
            left.contains("No such file"),
            "files should be gone: {left}"
        );
        disconnect_now();
        let _ = std::fs::remove_file(&local);
        let _ = server.join();
    }

    /// With a remote session that published context and no live page to
    /// clear it (page reload / sibling window), the
    /// pref-off handler (`context::remove_all_context_dirs`) must still
    /// erase the tracked remote entry so an SSH-side wipe is attempted in
    /// addition to the local purge. Uses `home=""` so `clear_all_context`
    /// short-circuits before ssh; we only assert the tracker is drained.
    #[test]
    #[serial_test::serial(session)]
    fn pref_off_drains_remote_published_tracker_for_every_window() {
        let _guard = TEST_SESSION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Start clean: labels from earlier tests must not carry over.
        published_remote().clear();
        let sess_a = RemoteSession {
            host: "hostA".into(),
            path: "/proj".into(),
            home: String::new(),
        };
        let sess_b = RemoteSession {
            host: "hostB".into(),
            path: "/proj".into(),
            home: String::new(),
        };
        published_remote().insert("w-a".into(), sess_a);
        published_remote().insert("w-b".into(), sess_b);
        assert_eq!(published_remote().len(), 2);
        // The pref-off hook: context::remove_all_context_dirs calls through
        // to this. With no live windows, the tracker is the only way to
        // reach the published remote dirs.
        clear_all_published_contexts();
        assert!(
            published_remote().is_empty(),
            "tracker must be drained after wholesale clear",
        );
    }

    /// Valid-input regression: with no remote session that ever published
    /// context, `clear_all_published_contexts` is a no-op. This ensures a
    /// purely-local pref flip does not change behaviour.
    #[test]
    #[serial_test::serial(session)]
    fn pref_off_without_any_remote_session_is_a_noop() {
        let _guard = TEST_SESSION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        published_remote().clear();
        clear_all_published_contexts();
        assert!(published_remote().is_empty());
    }

    /// `release_window` / `disconnect_now` drops the window's remote entry
    /// so a released label does not carry a stale session into the next
    /// wholesale clear.
    #[test]
    #[serial_test::serial(session)]
    fn forget_published_removes_only_the_named_label() {
        let _guard = TEST_SESSION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        published_remote().clear();
        let sess = RemoteSession {
            host: "hostA".into(),
            path: "/".into(),
            home: String::new(),
        };
        published_remote().insert("w-a".into(), sess.clone());
        published_remote().insert("w-b".into(), sess);
        forget_published("w-a");
        assert!(!published_remote().contains_key("w-a"));
        assert!(published_remote().contains_key("w-b"));
        published_remote().clear();
    }
}

/// Largest remote image the preview fetches over SSH (10 MB).
pub const MAX_REMOTE_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// Shell script behind [`read_image`]: one round trip that resolves symlinks
/// (`readlink -f`, falling back to the path itself), refuses a resolved path
/// without an image extension, a path that resolves outside `root` (the
/// window's folder, compared by physical path), a non-regular file or an
/// oversize file, and only then prints `__SD_OK__` and the raw bytes.
pub(crate) fn remote_image_script(root: &str, path: &str) -> String {
    let exts = crate::commands::PREVIEW_IMAGE_EXTS
        .iter()
        .map(|e| format!("*.{e}"))
        .collect::<Vec<_>>()
        .join("|");
    // Without `readlink -f`, the path is the physical parent folder plus the
    // name, and a name that is itself a symlink is not read, as in
    // `remote_read_file_script`.
    format!(
        "r=$(readlink -f -- {p} 2>/dev/null); \
         if [ -z \"$r\" ]; then \
           d=$(CDPATH= cd -- \"$(dirname -- {p})\" 2>/dev/null && pwd -P); \
           if [ -n \"$d\" ]; then r=\"$d/$(basename -- {p})\"; [ -L \"$r\" ] && r=; fi; \
         fi; \
         root={root}; rt=$(CDPATH= cd -- \"$root\" 2>/dev/null && pwd -P); ok=; \
         if [ -n \"$r\" ]; then \
           case \"$r\" in \"$root\"/*) ok=1;; esac; \
           if [ -n \"$rt\" ]; then case \"$r\" in \"$rt\"/*) ok=1;; esac; fi; \
         fi; \
         [ -n \"$ok\" ] || {{ echo __SD_OUT__; exit 0; }}; \
         case \"$(printf '%s' \"$r\" | tr '[:upper:]' '[:lower:]')\" in {exts}) ;; \
         *) echo __SD_EXT__; exit 0;; esac; \
         if [ ! -f \"$r\" ]; then echo __SD_NF__; \
         else s=$(wc -c < \"$r\"); if [ \"$s\" -gt {max} ]; then echo __SD_BIG__ \"$s\"; \
         else echo __SD_OK__; cat -- \"$r\"; fi; fi",
        p = shell_quote(path),
        root = shell_quote(root.trim_end_matches('/')),
        max = MAX_REMOTE_IMAGE_BYTES
    )
}

/// Split a [`read_image`] payload into its status line and the image bytes.
pub(crate) fn parse_image_payload(raw: &[u8], path: &str) -> Result<Vec<u8>, AppError> {
    let (status, rest) = match raw.iter().position(|&b| b == b'\n') {
        Some(i) => (&raw[..i], &raw[i + 1..]),
        None => (raw, &raw[raw.len()..]),
    };
    let status = String::from_utf8_lossy(status);
    let status = status.trim();
    if status == "__SD_OK__" {
        // Defence in depth: the script already checked the size, but a file
        // that grew between `wc` and `cat` must not slip past the cap.
        if rest.len() as u64 > MAX_REMOTE_IMAGE_BYTES {
            return Err(AppError::FileTooLarge {
                size_mb: rest.len() as u64 / 1024 / 1024,
                max_mb: MAX_REMOTE_IMAGE_BYTES / 1024 / 1024,
            });
        }
        return Ok(rest.to_vec());
    }
    if status == "__SD_EXT__" {
        return Err(AppError::InvalidPath(format!("Not an image file: {path}")));
    }
    if status == "__SD_OUT__" {
        return Err(AppError::InvalidPath(format!(
            "{path} is not inside this window's folder"
        )));
    }
    if let Some(size) = status.strip_prefix("__SD_BIG__") {
        let size: u64 = size.trim().parse().unwrap_or(0);
        return Err(AppError::FileTooLarge {
            size_mb: size / 1024 / 1024,
            max_mb: MAX_REMOTE_IMAGE_BYTES / 1024 / 1024,
        });
    }
    Err(AppError::InvalidPath(format!(
        "Invalid or inaccessible path: {path}"
    )))
}

/// Read a remote preview image as exact bytes (byte-safe `ssh_run_bytes`).
/// The requested path must already carry an image extension and sit inside
/// the window's folder, as local preview images must; the resolved target is
/// checked again on the host (see [`remote_image_script`]).
pub fn read_image(path: &str) -> Result<Vec<u8>, AppError> {
    validate_remote_path(path).map_err(AppError::Other)?;
    if !crate::commands::has_image_extension(Path::new(path)) {
        return Err(AppError::InvalidPath(format!("Not an image file: {path}")));
    }
    let session = current_session().ok_or_else(|| AppError::Other("no remote session".into()))?;
    remote_deletable(&session.path, path).map_err(AppError::InvalidPath)?;
    let raw = ssh_run_bytes(
        &session.host,
        &remote_image_script(&session.path, path),
        None,
    )
    .map_err(AppError::Other)?;
    parse_image_payload(&raw, path)
}

#[cfg(test)]
mod image_tests {
    use super::*;

    #[test]
    fn parse_image_payload_keeps_exact_bytes() {
        let mut raw = b"__SD_OK__\n".to_vec();
        let bytes = [0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0xff, 0x00];
        raw.extend_from_slice(&bytes);
        assert_eq!(parse_image_payload(&raw, "/a.png").unwrap(), bytes);
    }

    #[test]
    fn parse_image_payload_maps_refusals() {
        assert!(matches!(
            parse_image_payload(b"__SD_EXT__\n", "/a.png"),
            Err(AppError::InvalidPath(_))
        ));
        assert!(matches!(
            parse_image_payload(b"__SD_NF__\n", "/a.png"),
            Err(AppError::InvalidPath(_))
        ));
        assert!(matches!(
            parse_image_payload(b"__SD_BIG__ 20971520\n", "/a.png"),
            Err(AppError::FileTooLarge {
                size_mb: 20,
                max_mb: 10
            })
        ));
        assert!(parse_image_payload(b"", "/a.png").is_err());
    }

    #[test]
    fn parse_image_payload_enforces_cap_on_streamed_bytes() {
        let mut raw = b"__SD_OK__\n".to_vec();
        raw.resize(raw.len() + MAX_REMOTE_IMAGE_BYTES as usize + 1, 0);
        assert!(matches!(
            parse_image_payload(&raw, "/a.png"),
            Err(AppError::FileTooLarge { .. })
        ));
    }

    #[test]
    fn remote_image_script_quotes_path_and_lists_extensions() {
        let s = remote_image_script("/home/u", "/home/u/it's a.png");
        assert!(s.contains(&shell_quote("/home/u/it's a.png")));
        assert!(s.contains("*.png|*.jpg|*.jpeg"));
        assert!(s.contains(&MAX_REMOTE_IMAGE_BYTES.to_string()));
        assert!(s.contains("cat -- \"$r\""));
        assert!(s.contains("__SD_OUT__"));
    }

    #[test]
    fn read_image_rejects_paths_outside_the_window_folder_before_ssh() {
        let _guard = TEST_SESSION_LOCK.lock().unwrap();
        set_session_for_test(Some(RemoteSession {
            host: "dev".into(),
            path: "/srv/proj".into(),
            home: "/home/u".into(),
        }));
        for p in [
            "/home/u/.ssh/pic.png",
            "/srv/proj/../other/pic.png",
            "/srv/projx/pic.png",
        ] {
            let err = read_image(p).unwrap_err();
            assert!(
                matches!(&err, AppError::InvalidPath(m) if !m.is_empty()),
                "{p}: {err}"
            );
        }
        set_session_for_test(None);
    }

    #[test]
    fn read_image_rejects_non_image_path_before_ssh() {
        let err = read_image("/home/u/.ssh/id_rsa").unwrap_err();
        assert!(matches!(err, AppError::InvalidPath(_)), "{err}");
    }

    // An agent's `sparkdown_open_file` (read_file with folder_only=true)
    // reads only inside the opened remote folder, refused before any ssh
    // call. With folder_only=false (a path the user picked) the same paths
    // pass this check; that branch is the unchanged `cat` script.
    #[test]
    fn remote_read_file_with_folder_only_rejects_paths_outside_the_window_folder() {
        let _guard = TEST_SESSION_LOCK.lock().unwrap();
        set_session_for_test(Some(RemoteSession {
            host: "dev".into(),
            path: "/srv/proj".into(),
            home: "/home/u".into(),
        }));
        for p in [
            "/home/u/.ssh/id_ed25519",
            "/etc/passwd",
            "/srv/proj/../other/a.md",
            "/srv/projx/a.md",
            "/srv/proj",
        ] {
            let err = read_file(p, true).unwrap_err();
            assert!(
                matches!(&err, AppError::InvalidPath(m) if !m.is_empty()),
                "{p}: {err}"
            );
        }
        set_session_for_test(None);
    }

    #[cfg(unix)]
    #[test]
    fn remote_image_script_runs_under_sh() {
        // Each run gets its own folder, so parallel test processes do not share one.
        let dir_guard = tempfile::tempdir().unwrap();
        let dir = dir_guard.path().to_path_buf();
        let img = dir.join("pic.PNG");
        std::fs::write(&img, [0u8, 1, 2, 255]).unwrap();
        let secret = dir.join("secret");
        std::fs::write(&secret, "key").unwrap();
        let link = dir.join("link.png");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let dir_s = dir.to_str().unwrap().to_string();
        let run = |p: &std::path::Path| {
            crate::proc::command("sh")
                .arg("-c")
                .arg(remote_image_script(&dir_s, p.to_str().unwrap()))
                .output()
                .unwrap()
                .stdout
        };
        assert_eq!(
            parse_image_payload(&run(&img), "x").unwrap(),
            vec![0u8, 1, 2, 255]
        );
        assert!(matches!(
            parse_image_payload(&run(&link), "x"),
            Err(AppError::InvalidPath(_))
        ));
        assert!(parse_image_payload(&run(&dir.join("none.png")), "x").is_err());
        // An image beside the folder is refused, and so is a link inside the
        // folder that points to an image outside it.
        let outside_guard = tempfile::tempdir().unwrap();
        let outside_dir = outside_guard.path().to_path_buf();
        let outside = outside_dir.join("out.png");
        std::fs::write(&outside, [9u8, 9, 9]).unwrap();
        let out_link = dir.join("out-link.png");
        let _ = std::fs::remove_file(&out_link);
        std::os::unix::fs::symlink(&outside, &out_link).unwrap();
        for p in [&outside, &out_link] {
            match parse_image_payload(&run(p), "x") {
                Err(AppError::InvalidPath(m)) => {
                    assert!(m.contains("not inside this window's folder"), "{m}")
                }
                other => panic!("expected a refusal, got {other:?}"),
            }
        }
        // A link that stays inside the folder still loads.
        let in_link = dir.join("in-link.png");
        let _ = std::fs::remove_file(&in_link);
        std::os::unix::fs::symlink(&img, &in_link).unwrap();
        assert_eq!(
            parse_image_payload(&run(&in_link), "x").unwrap(),
            vec![0u8, 1, 2, 255]
        );
    }

    // `read_file(path, folder_only=true)` reads a symlink inside the folder
    // only when it resolves to a file inside the folder too.
    #[cfg(unix)]
    #[test]
    fn remote_read_file_script_stays_inside_the_folder() {
        let dir_guard = tempfile::tempdir().unwrap();
        let dir = dir_guard.path().to_path_buf();
        let inside = dir.join("note.md");
        std::fs::write(&inside, b"hello\n").unwrap();
        let outside_guard = tempfile::tempdir().unwrap();
        let outside_dir = outside_guard.path().to_path_buf();
        let elsewhere = outside_dir.join("other.md");
        std::fs::write(&elsewhere, b"other\n").unwrap();
        let escape = dir.join("k");
        let _ = std::fs::remove_file(&escape);
        std::os::unix::fs::symlink(&elsewhere, &escape).unwrap();
        let in_link = dir.join("alias.md");
        let _ = std::fs::remove_file(&in_link);
        std::os::unix::fs::symlink(&inside, &in_link).unwrap();
        let dir_s = dir.to_str().unwrap().to_string();
        let run = |p: &std::path::Path| {
            crate::proc::command("sh")
                .arg("-c")
                .arg(remote_read_file_script(&dir_s, p.to_str().unwrap(), true))
                .output()
                .unwrap()
                .stdout
        };
        // A symlink inside the folder that points outside it is refused.
        match parse_read_payload(&run(&escape), "outside") {
            Err(AppError::InvalidPath(m)) => {
                assert!(m.contains("not inside this window's folder"), "{m}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        // A file inside the folder reads, and so does a symlink inside the
        // folder that points to another file inside it.
        assert_eq!(parse_read_payload(&run(&inside), "x").unwrap(), "hello\n");
        assert_eq!(parse_read_payload(&run(&in_link), "x").unwrap(), "hello\n");
    }

    // On a host whose `readlink` has no `-f`, the image and file scripts
    // use the physical parent folder plus the name: a file inside the
    // folder still loads, and a name that is a symlink to a file outside
    // is refused rather than read as given.
    #[cfg(unix)]
    #[test]
    fn image_and_file_scripts_without_readlink_f() {
        let base_guard = tempfile::tempdir().unwrap();
        let base = base_guard.path().to_path_buf();
        let dir = base.join("root");
        let outside_dir = base.join("outside");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        let img = dir.join("pic.png");
        std::fs::write(&img, [0u8, 1, 2, 255]).unwrap();
        let note = dir.join("note.md");
        std::fs::write(&note, b"hello\n").unwrap();
        let out_png = outside_dir.join("out.png");
        std::fs::write(&out_png, [9u8, 9, 9]).unwrap();
        let out_md = outside_dir.join("out.md");
        std::fs::write(&out_md, b"elsewhere\n").unwrap();
        let png_link = dir.join("out-link.png");
        std::os::unix::fs::symlink(&out_png, &png_link).unwrap();
        let md_link = dir.join("out-link.md");
        std::os::unix::fs::symlink(&out_md, &md_link).unwrap();
        let dir_s = dir.to_str().unwrap().to_string();
        // A `readlink` that knows no `-f`.
        let run = |script: String| {
            crate::proc::command("sh")
                .arg("-c")
                .arg(format!("readlink() {{ return 1; }}; {script}"))
                .output()
                .unwrap()
                .stdout
        };
        let image = |p: &std::path::Path| run(remote_image_script(&dir_s, p.to_str().unwrap()));
        let file =
            |p: &std::path::Path| run(remote_read_file_script(&dir_s, p.to_str().unwrap(), true));
        assert_eq!(
            parse_image_payload(&image(&img), "x").unwrap(),
            vec![0u8, 1, 2, 255]
        );
        let out = image(&png_link);
        assert!(matches!(
            parse_image_payload(&out, "x"),
            Err(AppError::InvalidPath(_))
        ));
        assert!(!out.windows(3).any(|w| w == [9u8, 9, 9]), "{out:?}");
        assert_eq!(parse_read_payload(&file(&note), "x").unwrap(), "hello\n");
        let out = file(&md_link);
        assert!(matches!(
            parse_read_payload(&out, "x"),
            Err(AppError::InvalidPath(_))
        ));
        assert!(!String::from_utf8_lossy(&out).contains("elsewhere"));
    }
}

/// POSIX sh behind [`remote_create_dir`]: `mkdir -p` (an existing folder is
/// fine), quoted, with `--` so a name is never read as an option.
pub(crate) fn remote_mkdir_script(path: &str) -> String {
    format!("mkdir -p -- {}", shell_quote(path))
}

/// Create a folder (and any missing parents) on the remote host, for the
/// in-app picker's "New Folder" and "Create folder and save". Async +
/// spawn_blocking: it is an SSH round trip, so it must not block the main
/// thread.
#[tauri::command]
pub async fn remote_create_dir(
    webview_window: tauri::WebviewWindow,
    path: String,
) -> Result<(), String> {
    validate_remote_path(&path)?;
    crate::windows::blocking(webview_window.label().to_string(), move || {
        let session = current_session().ok_or_else(|| "no remote session".to_string())?;
        ssh_run(&session.host, &remote_mkdir_script(&path)).map(|_| ())
    })
    .await?
}

#[cfg(test)]
mod mkdir_tests {
    use super::*;

    #[test]
    fn remote_mkdir_script_quotes_and_ends_options() {
        assert_eq!(
            remote_mkdir_script("/home/u/new dir"),
            "mkdir -p -- '/home/u/new dir'"
        );
        assert_eq!(
            remote_mkdir_script("/home/u/it's; rm -rf ~"),
            "mkdir -p -- '/home/u/it'\\''s; rm -rf ~'"
        );
    }

    #[test]
    fn remote_create_dir_rejects_relative_and_control_paths() {
        let run = |p: &str| validate_remote_path(p);
        assert!(run("rel/dir").unwrap_err().contains("absolute"));
        assert!(run("/bad\npath").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn remote_mkdir_script_runs_under_sh() {
        // Each run gets its own folder, so parallel test processes do not share one.
        let dir_guard = tempfile::tempdir().unwrap();
        let dir = dir_guard.path().to_path_buf();
        let target = dir.join("a b").join("-c");
        for _ in 0..2 {
            // The second run hits an existing folder: still a success.
            let status = crate::proc::command("sh")
                .arg("-c")
                .arg(remote_mkdir_script(target.to_str().unwrap()))
                .status()
                .unwrap();
            assert!(status.success());
            assert!(target.is_dir());
        }
    }
}

#[cfg(test)]
mod workspace_files_tests {
    use super::*;

    #[test]
    fn script_prunes_ignored_and_hidden_names_and_caps_output() {
        let s = workspace_files_script("/home/u/it's", false, 10);
        assert!(s.starts_with("find -H '/home/u/it'\\''s' ! -path '/home/u/it'\\''s' \\( "));
        for name in crate::watcher::IGNORED_DIR_NAMES {
            assert!(s.contains(&format!("-name '{name}'")), "{name} not pruned");
        }
        assert!(s.contains("-name '.*' \\) -prune -o -type f -print0"));
        assert!(s.contains("| tr '\\0\\n' '\\n\\0' | head -n 11"));
        assert!(!workspace_files_script("/r", true, 10).contains("-name '.*'"));
    }

    #[test]
    fn parse_strips_the_root_and_flags_truncation() {
        let raw = "/r/b.md\n/r/a/c.md\n/other/x\n/r/d.md\n";
        let l = parse_workspace_files(raw, "/r", 5);
        assert_eq!(l.files, vec!["a/c.md", "b.md", "d.md"]);
        assert!(!l.truncated);
        let l = parse_workspace_files(raw, "/r/", 2);
        assert_eq!(l.files, vec!["a/c.md", "b.md"]);
        assert!(l.truncated);
    }

    #[test]
    fn parse_drops_a_path_with_a_newline_in_a_folder_name() {
        // After `tr '\0\n' '\n\0'`, a name that contained `\n` shows up
        // with a NUL byte in it. That record is dropped as a whole.
        let raw = "/r/dir\0/r/notes.md\n/r/ok.md\n";
        let l = parse_workspace_files(raw, "/r", 10);
        assert_eq!(l.files, vec!["ok.md"]);
        assert!(!l.truncated);
    }

    #[test]
    fn list_without_a_session_errors() {
        assert!(list_workspace_files("/r", false, 10).is_err());
    }

    /// The exact script the SSH host runs, run by the local `sh` + `find`.
    #[cfg(unix)]
    #[test]
    fn script_runs_under_sh() {
        let root = std::env::temp_dir().join(format!("sd_ws_files_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for rel in [
            "a.md",
            "docs/b.md",
            "node_modules/p/i.js",
            "x/target/t",
            ".git/HEAD",
            ".env",
        ] {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        }
        let r = root.to_str().unwrap();
        let run = |hidden: bool, cap: usize| {
            let out = crate::proc::command("sh")
                .arg("-c")
                .arg(workspace_files_script(r, hidden, cap))
                .output()
                .unwrap();
            parse_workspace_files(&String::from_utf8_lossy(&out.stdout), r, cap)
        };
        assert_eq!(run(false, 100).files, vec!["a.md", "docs/b.md"]);
        assert_eq!(run(true, 100).files, vec![".env", "a.md", "docs/b.md"]);
        let capped = run(false, 1);
        assert_eq!(capped.files.len(), 1);
        assert!(capped.truncated);
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Line counts + fingerprints for the review queue in one ssh round trip
/// (see `review::remote_stats_script`). `changes` are already validated as
/// repo-relative by the caller; each is still checked for control chars.
pub fn git_change_stats(
    root: &str,
    changes: &[crate::review::ChangeRef],
) -> Result<Vec<crate::review::ChangeStat>, String> {
    use crate::review::{parse_remote_stats, remote_plan, remote_stats_from, remote_stats_script};
    let session = current_session().ok_or_else(|| "no remote session".to_string())?;
    validate_remote_path(root)?;
    let changes: Vec<crate::review::ChangeRef> = changes
        .iter()
        .filter(|c| validate_remote_input(&c.path).is_ok())
        .cloned()
        .collect();
    if changes.is_empty() {
        return Ok(Vec::new());
    }
    let (tracked, hashed, untracked) = remote_plan(&changes);
    let script = remote_stats_script(root, tracked, &hashed, &untracked, shell_quote)?;
    let raw = ssh_run(&session.host, &script)?;
    let parsed = parse_remote_stats(&raw, hashed.len(), untracked.len());
    Ok(remote_stats_from(&changes, &hashed, &parsed))
}

#[cfg(test)]
mod delete_tests {
    use super::{remote_deletable, remote_delete_script};

    #[test]
    fn remote_delete_only_inside_the_folder() {
        assert!(remote_deletable("/srv/p", "/srv/p/a.md").is_ok());
        assert!(remote_deletable("/srv/p/", "/srv/p/d/a.md").is_ok());
        assert!(remote_deletable("/srv/p", "/srv/p").is_err());
        assert!(remote_deletable("/srv/p", "/srv/px/a.md").is_err());
        assert!(remote_deletable("/srv/p", "/srv/p/../q/a.md").is_err());
        assert!(remote_deletable("/srv/p", "relative.md").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn remote_delete_script_removes_files_and_refuses_folders() {
        let dir = std::env::temp_dir().join(format!("sd-rdel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("it's a.md");
        std::fs::write(&f, "x").unwrap();
        let run = |p: &std::path::Path| {
            crate::proc::command("sh")
                .arg("-c")
                .arg(remote_delete_script(
                    dir.to_str().unwrap(),
                    p.to_str().unwrap(),
                ))
                .output()
                .unwrap()
        };
        assert!(run(&f).status.success());
        assert!(!f.exists());
        let d = dir.join("sub");
        std::fs::create_dir(&d).unwrap();
        let out = run(&d);
        assert_eq!(out.status.code(), Some(3));
        assert!(d.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn remote_delete_script_refuses_symlinked_parent_escape() {
        // The host must refuse to `rm` a file reached through a
        // symlinked directory *inside* the opened folder.
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("sd-rdel-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("secret");
        std::fs::write(&secret, "keep").unwrap();
        // A symlink inside the workspace that points outside it.
        symlink(&outside, root.join("escape")).unwrap();
        let target = root.join("escape").join("secret");
        let out = crate::proc::command("sh")
            .arg("-c")
            .arg(remote_delete_script(
                root.to_str().unwrap(),
                target.to_str().unwrap(),
            ))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(4));
        assert!(String::from_utf8_lossy(&out.stdout).contains("__SD_LINK__"));
        // The file outside the workspace survives.
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "keep");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn remote_delete_script_refuses_paths_outside_root() {
        let base = std::env::temp_dir().join(format!("sd-rdel-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("s");
        std::fs::write(&secret, "keep").unwrap();
        let out = crate::proc::command("sh")
            .arg("-c")
            .arg(remote_delete_script(
                root.to_str().unwrap(),
                secret.to_str().unwrap(),
            ))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stdout).contains("__SD_OUT__"));
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "keep");
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A path that stays under the folder by spelling but climbs out through
    /// `..` is refused by the host-side check even if the cheap pre-filter is
    /// skipped.
    #[test]
    #[cfg(unix)]
    fn remote_delete_script_refuses_parent_segments_that_leave_the_root() {
        let base = std::env::temp_dir().join(format!("sd-rdel-dots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        let secret = base.join("outside").join("s");
        std::fs::write(&secret, "keep").unwrap();
        let spelled = format!("{}/sub/../../outside/s", root.display());
        let out = crate::proc::command("sh")
            .arg("-c")
            .arg(remote_delete_script(root.to_str().unwrap(), &spelled))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("__SD_OUT__"));
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "keep");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn remote_create_script_refuses_parent_segments_that_leave_the_root() {
        let base = std::env::temp_dir().join(format!("sd-rcre-dots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        let spelled = format!("{}/sub/../../outside", root.display());
        let out = crate::proc::command("sh")
            .arg("-c")
            .arg(super::remote_create_script(
                root.to_str().unwrap(),
                &spelled,
                "made",
                false,
            ))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(!base.join("outside").join("made").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn map_stored_types_to_algorithms_handles_ssh_rsa() {
        // ssh-rsa must map to SHA-2 variants for OpenSSH 8.8+ compatibility.
        let result = super::map_stored_types_to_algorithms(&["ssh-rsa".into()]);
        assert_eq!(result, vec!["rsa-sha2-512", "rsa-sha2-256", "ssh-rsa"]);
    }

    #[test]
    fn map_stored_types_to_algorithms_preserves_other_types() {
        let result = super::map_stored_types_to_algorithms(&[
            "ssh-ed25519".into(),
            "ecdsa-sha2-nistp256".into(),
        ]);
        assert_eq!(result, vec!["ssh-ed25519", "ecdsa-sha2-nistp256"]);
    }

    #[test]
    fn map_stored_types_to_algorithms_handles_mixed_types() {
        let result = super::map_stored_types_to_algorithms(&[
            "ssh-ed25519".into(),
            "ssh-rsa".into(),
            "ecdsa-sha2-nistp521".into(),
        ]);
        assert_eq!(
            result,
            vec![
                "ssh-ed25519",
                "rsa-sha2-512",
                "rsa-sha2-256",
                "ssh-rsa",
                "ecdsa-sha2-nistp521"
            ]
        );
    }
}
