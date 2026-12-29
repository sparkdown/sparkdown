//! Agent context bridge.
//!
//! Publishes what the user is looking at in SparkDown to a small directory any
//! agent can read — the same agent-agnostic move as the file watcher, in the
//! other direction. We don't integrate with vendor APIs; we write files, and
//! every agent already knows how to read files.
//!
//! Layout (under the per-user runtime dir, keyed by workspace root):
//!   <base>/sparkdown/<key>/context.json    — active file, tabs, dirty flags
//!   <base>/sparkdown/<key>/buffers/<name>  — shadow copies of unsaved buffers
//!
//! `<base>` is `$XDG_RUNTIME_DIR` on Linux (per-user, mode 0700) or the
//! per-user temp dir elsewhere (`$TMPDIR` on macOS) — the same base mcp.rs
//! uses for its socket. Each level we create is 0700 and verified to be a real
//! directory we own, so on a shared machine no other user can pre-create the
//! tree (e.g. symlinking `buffers/` at the victim's files) and turn our
//! cleanup and writes against them.
//!
//! The embedded terminal exports SPARKDOWN_CONTEXT=<that dir> so an agent can
//! be told, once, "read $SPARKDOWN_CONTEXT/context.json". Unsaved (even
//! never-saved) buffers become readable through their shadow files.

use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Max bytes we'll mirror for one unsaved buffer (agents don't need more, and
/// this is rewritten on every debounced update). Shared with mcp.rs, which
/// caps the same buffer text in its in-memory snapshot.
pub(crate) const MAX_BUFFER_BYTES: usize = 2 * 1024 * 1024;

/// Deadline for the login-shell probes below. A blocking shell profile
/// (a `~/.zprofile` that waits on the network, etc.) must not hang a caller —
/// especially `login_shell_path`, which memoizes inside `OnceLock::get_or_init`
/// and would otherwise stall every later caller forever.
const SHELL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// One unsaved buffer to mirror into the context dir.
#[derive(Deserialize)]
pub struct ShadowBuffer {
    pub name: String,
    pub content: String,
}

/// Stable short key for a workspace root (hash of the path). Used for the
/// context dir and tmux session prefixes.
///
/// An inline FNV-1a rather than `DefaultHasher`: `DefaultHasher`'s output is
/// explicitly NOT guaranteed stable across Rust releases, and this key names
/// both the on-disk context dir and (via terminal.rs) the tmux session
/// prefix — a value that changed on a toolchain upgrade would silently orphan
/// running sessions so they stopped reattaching. FNV-1a is fixed forever.
pub fn workspace_key(root: &str) -> String {
    // FNV-1a, 64-bit (fixed constants, no crate).
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET_BASIS;
    for byte in root.as_bytes() {
        h ^= *byte as u64;
        h = h.wrapping_mul(PRIME);
    }
    format!("{h:016x}")
}

/// Base holding every per-workspace context dir: `<runtime>/sparkdown`. Mirrors
/// `mcp::mcp_socket_path`: `$XDG_RUNTIME_DIR` (per-user, 0700) on Linux when
/// set, `$TMPDIR` on macOS, or `~/.cache` on Linux. Windows uses temp_dir().
fn context_root() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v).join("sparkdown"));
    }
    #[cfg(target_os = "macos")]
    {
        Some(std::env::temp_dir().join("sparkdown"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".cache").join("sparkdown"))
    }
    #[cfg(not(unix))]
    {
        Some(std::env::temp_dir().join("sparkdown"))
    }
}

/// Context dir for a workspace root: stable across runs, safe for concurrent
/// workspaces.
pub fn context_dir_for(root: &str) -> Option<PathBuf> {
    context_root().map(|r| r.join(workspace_key(root)))
}

/// Which context dirs (by `workspace_key`) each window has written, so a
/// closed window's dirs can be removed even if its page never ran its own
/// clear (a crashed or killed webview).
fn written_dirs() -> std::sync::MutexGuard<'static, HashMap<String, HashSet<String>>> {
    static DIRS: OnceLock<Mutex<HashMap<String, HashSet<String>>>> = OnceLock::new();
    DIRS.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `true` for a name `workspace_key` produces (16 lowercase hex digits).
/// Only such entries are ever removed from the context base, which also
/// holds `mcp.sock` and `instance.lock`.
fn is_context_key(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether context dirs may be listed and removed under `base`: it must be a
/// real directory (not a link, junction or other reparse point) owned by the
/// current user. Only reads metadata: unlike [`ensure_owned_dir`], it never
/// creates `base` or changes its permissions, since the purge runs at startup,
/// at exit and when the pref is switched off. `false` (nothing is removed)
/// when `base` is missing, is a link, or belongs to another user.
fn base_can_be_purged(base: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(base) else {
        return false;
    };
    if !meta.file_type().is_dir() {
        return false;
    }
    base_owner_is_current_user(base, &meta)
}

#[cfg(unix)]
fn base_owner_is_current_user(_base: &Path, meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.uid() == current_euid()
}

#[cfg(windows)]
fn base_owner_is_current_user(base: &Path, meta: &std::fs::Metadata) -> bool {
    if windows_acl::is_reparse_point(meta) {
        return false;
    }
    windows_acl::require_owner_is_current_user(base).is_ok()
}

#[cfg(not(any(unix, windows)))]
fn base_owner_is_current_user(_base: &Path, _meta: &std::fs::Metadata) -> bool {
    // Other platforms: symlink_metadata already turned down a link.
    true
}

/// Remove every context dir under `base` whose name is not in `keep`.
/// Only real directories with a key-shaped name are removed; a link is
/// left alone, so nothing outside `base` is touched. Errors are ignored.
/// All dirs share one retry budget (see [`remove_context_dirs`]).
fn remove_context_dirs_in(base: &Path, keep: &HashSet<String>) {
    // A link at `base` itself would make `read_dir` and `remove_dir_all`
    // below work in the folder it points to.
    if !base_can_be_purged(base) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_context_key(name) || keep.contains(name) {
            continue;
        }
        let is_dir = std::fs::symlink_metadata(entry.path())
            .map(|m| m.file_type().is_dir())
            .unwrap_or(false);
        if is_dir {
            dirs.push(entry.path());
        }
    }
    let _ = remove_context_dirs(&dirs);
}

/// Remove every local context dir on this machine: at startup (left over
/// from a run that ended without its own clear), at exit, and when
/// "Share editor context with agents" is switched off, since one window's
/// clear only covers the folders that window wrote.
///
/// Also wipes the per-client cache dir on every remote host any window has
/// published context to (see `crate::remote::clear_all_published_contexts`),
/// so a pref flip in one window erases unsaved-buffer residue in sibling
/// windows' SSH workspaces without needing their pages to cooperate.
pub fn remove_all_context_dirs() {
    written_dirs().clear();
    if let Some(base) = context_root() {
        remove_context_dirs_in(&base, &HashSet::new());
    }
    crate::remote::clear_all_published_contexts();
}

/// A window closed: remove the context dirs it wrote that no other open
/// window has written too.
pub fn release_window(label: &str) {
    // Drop the window's remote-published entry too: the matching SSH-side
    // wipe is `remote::release_window`'s job (it owns the session), this
    // just stops the tracker from carrying a stale entry for a window
    // that is on its way out.
    crate::remote::forget_published(label);
    let Some(base) = context_root() else { return };
    let freed = release_keys(&mut written_dirs(), label);
    // As in `remove_context_dirs_in`: `base.join(key)` would go through a link
    // at `base`. The window's entry is already dropped; only the removal on
    // disk is skipped.
    if !base_can_be_purged(&base) {
        return;
    }
    let dirs: Vec<PathBuf> = freed.into_iter().map(|key| base.join(key)).collect();
    let _ = remove_context_dirs(&dirs);
}

/// Drop `label`'s entry and return the ones no other window still uses.
fn release_keys(map: &mut HashMap<String, HashSet<String>>, label: &str) -> Vec<String> {
    let Some(mine) = map.remove(label) else {
        return Vec::new();
    };
    mine.into_iter()
        .filter(|k| !map.values().any(|other| other.contains(k)))
        .collect()
}

/// Remove one context dir and everything in it. A missing dir is success.
///
/// On Windows, a dir that another thread is in the middle of deleting cannot
/// be opened, and the open fails with "Access is denied" (os error 5). The
/// clear of one workspace (`agent_context_clear`) and the wholesale removers
/// (`remove_all_context_dirs`, `release_window`) can overlap on the same dir,
/// so any of them can see that error. Retry it for about a second in total.
/// Access denied can also be a real permission problem, so it counts as
/// success only once the dir is actually gone (or a retry reports NotFound);
/// otherwise the first error is returned. Other errors are returned at once.
fn remove_context_dir(dir: &Path) -> std::io::Result<()> {
    remove_context_dir_with(
        dir,
        &mut |p| std::fs::remove_dir_all(p),
        &mut |d| std::thread::sleep(d),
        &mut REMOVE_RETRY_BUDGET.clone(),
    )
}

/// Remove several context dirs with one retry budget between them, so a
/// purge of N stuck dirs waits about [`REMOVE_RETRY_BUDGET`] in total, not
/// that long for each dir. The purge runs on the main thread (startup, exit,
/// the pref switch and the window close handler), where a wait is a frozen
/// window. Every dir still gets its own first attempt once the budget is
/// spent, so a dir that can be removed right away is never skipped.
/// Returns the first error after trying all of them.
fn remove_context_dirs(dirs: &[PathBuf]) -> std::io::Result<()> {
    let mut budget = REMOVE_RETRY_BUDGET;
    let mut first_error: Option<std::io::Error> = None;
    for dir in dirs {
        let result = remove_context_dir_with(
            dir,
            &mut |p| std::fs::remove_dir_all(p),
            &mut |d| std::thread::sleep(d),
            &mut budget,
        );
        if let Err(e) = result {
            first_error.get_or_insert(e);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// How long the retries of one [`remove_context_dir`], or of one
/// [`remove_context_dirs`] call, wait in total.
const REMOVE_RETRY_BUDGET: Duration = Duration::from_millis(1000);
/// Pause between two retries.
const REMOVE_RETRY_PAUSE: Duration = Duration::from_millis(50);

/// The retry time a removal may still use: what is left of `budget` after
/// the time used so far.
///
/// `budget` counts time on the clock, not only the pauses that were asked
/// for. A pause can last longer than asked when the machine is busy, and a
/// removal attempt takes time too; both use up the budget. The pauses asked
/// for also count, so a wait that returns early still uses up the budget.
fn retry_time_left(budget: Duration, started: Instant, paused: Duration) -> Duration {
    budget.saturating_sub(started.elapsed().max(paused))
}

/// [`remove_context_dir`] with the removal and the wait passed in, so a test
/// can produce the Windows "access denied while another thread deletes it"
/// result on any platform. `budget` is the time still available; the time
/// this call takes is taken off it, so callers that share one budget share
/// the deadline. A pause is cut to the time left, and no new attempt starts
/// once the time is used up.
fn remove_context_dir_with(
    dir: &Path,
    remove: &mut dyn FnMut(&Path) -> std::io::Result<()>,
    wait: &mut dyn FnMut(Duration),
    budget: &mut Duration,
) -> std::io::Result<()> {
    let started = Instant::now();
    let allowed = *budget;
    let mut paused = Duration::ZERO;
    let mut first_denied: Option<std::io::Error> = None;
    let outcome = loop {
        match remove(dir) {
            Ok(()) => break Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                if dir_is_gone(dir) {
                    break Ok(());
                }
                if first_denied.is_none() {
                    first_denied = Some(e);
                }
                let left = retry_time_left(allowed, started, paused);
                if left.is_zero() {
                    break Err(None);
                }
                let pause = REMOVE_RETRY_PAUSE.min(left);
                wait(pause);
                paused += pause;
                if retry_time_left(allowed, started, paused).is_zero() {
                    break Err(None);
                }
            }
            Err(e) => break Err(Some(e)),
        }
    };
    *budget = retry_time_left(allowed, started, paused);
    match outcome {
        Ok(()) => Ok(()),
        Err(Some(e)) => Err(e),
        Err(None) => {
            if dir_is_gone(dir) {
                Ok(())
            } else {
                Err(first_denied.expect("set on the first access denied"))
            }
        }
    }
}

/// `true` only when `dir` is confirmed missing. On Windows a dir that is
/// pending deletion can fail this check with access denied; that is not
/// taken as gone.
fn dir_is_gone(dir: &Path) -> bool {
    matches!(std::fs::symlink_metadata(dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// File-name-safe version of a tab title ("Untitled" → "Untitled.md").
fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "buffer.md".to_string()
    } else {
        cleaned
    }
}

/// Write the context snapshot. `context_json` is composed by the frontend
/// (which owns tab/editor state); we add the self-describing README and the
/// shadow buffers, and return the directory path.
/// README so an agent that only ls's the dir still understands it.
const CONTEXT_README: &str = "SparkDown agent context.\n\
    context.json describes what the user is viewing in the SparkDown editor:\n\
    the active file (its `path`, or a `shadow` path under buffers/ when the\n\
    buffer is unsaved), dirty state, and all open tabs. Shadow files under\n\
    buffers/ are live mirrors of unsaved editor buffers - read them like\n\
    regular files, but do not edit them; edit the real `path` when one exists.\n";

/// `async` + `spawn_blocking`: on a remote session this batches into an ssh
/// round trip; even locally it does file I/O (mkdir/write). A sync Tauri 2
/// command would run this on the main thread and could freeze the UI.
#[tauri::command]
pub async fn agent_context_update(
    webview_window: tauri::WebviewWindow,
    store: tauri::State<'_, crate::session::ConfigStore>,
    root: String,
    context_json: String,
    buffers: Vec<ShadowBuffer>,
) -> Result<String, String> {
    // Live gate on the shared preference (Settings → Agents → Share editor
    // context with agents). Reads the authoritative value from the shared
    // store so a window that has not reloaded after another window flipped
    // the toggle still refuses to write unsaved buffer text to the context
    // dir. The command stays infallible for the caller: the frontend treats
    // the empty string as "nothing published" and agent.clear() is
    // responsible for removing any residue the bridge wrote before.
    if !store.pref_bool("agent_context_enabled", true) {
        return Ok(String::new());
    }
    crate::windows::spawn_scoped(webview_window.label().to_string(), move || {
        agent_context_update_impl(root, context_json, buffers)
    })
    .await
    .map_err(|e| format!("agent_context_update task failed: {e}"))?
}

fn agent_context_update_impl(
    root: String,
    context_json: String,
    buffers: Vec<ShadowBuffer>,
) -> Result<String, String> {
    // Remote workspace: the agent runs on the remote host, so the context
    // must live there too (one batched ssh round trip).
    if crate::remote::is_active() {
        let bufs: Vec<(String, String)> = buffers
            .iter()
            .map(|b| {
                (
                    sanitize_name(&b.name),
                    truncate_at_char_boundary(&b.content, MAX_BUFFER_BYTES).to_string(),
                )
            })
            .collect();
        return crate::remote::agent_context_update(&root, &context_json, CONTEXT_README, &bufs);
    }

    let Some(dir) = context_dir_for(&root) else {
        return Err("no per-user context directory available".into());
    };
    let buf_dir = dir.join("buffers");
    // Create the tree owner-only AND verify each level is a real directory we
    // own — never follow a symlink or reuse another user's dir. On a shared
    // Linux box `$XDG_RUNTIME_DIR` is per-user, but if it is unset the base
    // falls back to a world-writable /tmp; without this check another local
    // user could pre-create `<key>/` or `buffers/` as a symlink to files in
    // the victim's home, and the cleanup loop below (plus every write) would
    // hit those targets instead.
    secure_context_tree(&buf_dir).map_err(|e| format!("context dir: {e}"))?;
    written_dirs()
        .entry(crate::windows::current_label())
        .or_default()
        .insert(workspace_key(&root));

    write_private_file(&dir.join("context.json"), context_json.as_bytes())
        .map_err(|e| format!("context write: {e}"))?;
    let _ = write_private_file(&dir.join("README.md"), CONTEXT_README.as_bytes());

    // Replace the shadow set wholesale so stale buffers don't linger.
    if let Ok(entries) = std::fs::read_dir(&buf_dir) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    for buf in &buffers {
        let content = truncate_at_char_boundary(&buf.content, MAX_BUFFER_BYTES);
        let _ = write_private_file(&buf_dir.join(sanitize_name(&buf.name)), content.as_bytes());
    }

    Ok(dir.to_string_lossy().into_owned())
}

/// Remove a workspace's context dir (quit, bridge disabled, folder closed).
/// The shadows are unsaved user text; they must not outlive the session.
///
/// `async` + `spawn_blocking`: a remote session's cleanup is an ssh call;
/// even locally `remove_dir_all` can block on many files. Keep it off Tauri
/// 2's main thread.
#[tauri::command]
pub async fn agent_context_clear(
    webview_window: tauri::WebviewWindow,
    root: String,
) -> Result<(), String> {
    crate::windows::spawn_scoped(webview_window.label().to_string(), move || {
        agent_context_clear_impl(root)
    })
    .await
    .map_err(|e| format!("agent_context_clear task failed: {e}"))?
}

fn agent_context_clear_impl(root: String) -> Result<(), String> {
    if crate::remote::is_active() {
        return crate::remote::agent_context_clear(&root);
    }
    let key = workspace_key(&root);
    for keys in written_dirs().values_mut() {
        keys.remove(&key);
    }
    let Some(base) = context_root() else {
        return Ok(()); // Nothing to clear if no context dir is available.
    };
    // As in `remove_context_dirs_in`: nothing is removed through a link at
    // `base`. The entry above is already dropped.
    if !base_can_be_purged(&base) {
        return Ok(());
    }
    let dir = base.join(&key);
    match remove_context_dir(&dir) {
        Ok(()) => Ok(()),
        Err(e) => Err(format!("context clear: {e}")),
    }
}

/// Cut `s` to at most `max` bytes without splitting a UTF-8 sequence.
/// `String::truncate` panics on a non-boundary — and the release profile
/// aborts on panic, so a 2 MiB buffer with a multibyte char at the limit
/// would have taken the whole app down. Shared with mcp.rs.
pub(crate) fn truncate_at_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Write one file of the context folder: new files are 0600 on Unix, and on
/// Windows get a DACL granting only the current user and SYSTEM (not the
/// parent directory's inherited ACL), so `context.json` / `README.md` /
/// `buffers/<name>` stay private to this account under a shared `%TMP%`.
fn write_private_file(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    crate::fsio::create_private_file(path)?.write_all(data)?;
    #[cfg(windows)]
    windows_acl::set_owner_only_dacl(path, false)?;
    Ok(())
}

/// Create `<runtime>/sparkdown/<key>/buffers` and its parents down from the
/// `sparkdown` root, each 0700 and verified to be a real directory we own. The
/// runtime base itself (`$XDG_RUNTIME_DIR` / `$TMPDIR`) is already per-user, so
/// we start hardening at the first level we create.
#[cfg(unix)]
fn secure_context_tree(buf_dir: &Path) -> std::io::Result<()> {
    let key_dir = buf_dir
        .parent()
        .ok_or_else(|| std::io::Error::other("buffers dir has no parent"))?;
    let sd_root = key_dir
        .parent()
        .ok_or_else(|| std::io::Error::other("context dir has no parent"))?;
    for level in [sd_root, key_dir, buf_dir] {
        ensure_owned_dir(level)?;
    }
    Ok(())
}

/// Non-Unix (Windows) twin of the Unix walk above. The base can be a shared
/// `%TMP%` (e.g. a machine-wide `TMP=C:\Temp`), so each level we create gets
/// a DACL that does not inherit from the parent and grants only the current
/// user and SYSTEM, and an
/// existing level is required to be a real directory (not a reparse point /
/// junction) owned by the current user or the token's default owner (the
/// SID Windows assigns to objects this process creates) — the Windows
/// equivalent of the Unix `symlink_metadata` + `euid` + 0o700 checks.
#[cfg(not(unix))]
fn secure_context_tree(buf_dir: &Path) -> std::io::Result<()> {
    let key_dir = buf_dir
        .parent()
        .ok_or_else(|| std::io::Error::other("buffers dir has no parent"))?;
    let sd_root = key_dir
        .parent()
        .ok_or_else(|| std::io::Error::other("context dir has no parent"))?;
    for level in [sd_root, key_dir, buf_dir] {
        ensure_owned_dir(level)?;
    }
    Ok(())
}

/// Windows equivalent of the Unix `ensure_owned_dir`: create `dir` with a
/// non-inheriting DACL granting only the current user and SYSTEM, or if it
/// already exists require it to be a real directory (not a reparse
/// point / junction) owned by the current user or the token's default
/// owner, then reapply that DACL so a wider ACL inherited from a shared
/// parent is replaced.
///
/// Crate-visible so `mcp.rs` (PrivateCwd) can use the same rule.
#[cfg(windows)]
pub(crate) fn ensure_owned_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    // symlink_metadata, not metadata: a junction / symlink here is refused,
    // not followed.
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    if windows_acl::is_reparse_point(&meta) {
        return Err(std::io::Error::other(format!(
            "{} is a reparse point (junction or link), not a plain directory",
            dir.display()
        )));
    }
    windows_acl::require_owner_is_current_user(dir)?;
    windows_acl::set_owner_only_dacl(dir, true)?;
    Ok(())
}

/// Accept the folder or file owner when it is the process token's user
/// or the token's default owner (`TokenOwner`) — the SID Windows assigns
/// to objects this process creates. An elevated Administrators member
/// creates folders owned by the Administrators group, not the user SID;
/// those folders are still this process's own. Compared case-insensitively.
/// Windows-only at runtime; compiled on other OSes so the unit tests can
/// exercise the rule without a Windows target.
#[cfg(any(windows, test))]
pub(crate) fn owner_matches_token(owner: &str, token_user: &str, token_owner: &str) -> bool {
    owner.eq_ignore_ascii_case(token_user) || owner.eq_ignore_ascii_case(token_owner)
}

#[cfg(any(windows, test))]
/// The error for a folder owned by another account: names the folder,
/// who owns it and who SparkDown expected (the signed-in user), and what
/// to do about it.
fn owner_mismatch_message(path: &Path, owner_sid: &str, want_sid: &str) -> String {
    let me = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) if !d.is_empty() && !u.is_empty() => format!("{d}\\{u} ({want_sid})"),
        (_, Ok(u)) if !u.is_empty() => format!("{u} ({want_sid})"),
        _ => want_sid.to_string(),
    };
    format!(
        "The folder {} belongs to another account (owner {owner_sid}); SparkDown expected it to belong to {me}. Delete the folder or take ownership of it, then try again.",
        path.display()
    )
}

/// Windows ACL helpers used by [`ensure_owned_dir`] and
/// [`write_private_file`] above and by `mcp::create_private_dir` /
/// `mcp::ensure_private_dir`. Kept together so the raw Win32 calls live
/// in one place.
#[cfg(windows)]
pub(crate) mod windows_acl {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::path::Path;
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{LocalFree, ERROR_SUCCESS};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetNamedSecurityInfoW, SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    };

    /// `FILE_ATTRIBUTE_REPARSE_POINT` from `Win32::Storage::FileSystem`; we
    /// inline the constant so we do not need to enable that feature just to
    /// test one bit on a `Metadata`.
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    /// True when `meta` describes a reparse point (symlink, junction, mount
    /// point). `std::fs::FileType::is_symlink` catches name-surrogate
    /// reparse points but not every reparse tag we care about, so inspect
    /// the raw attributes bit directly.
    pub(crate) fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    /// Encode a path as a NUL-terminated UTF-16 buffer for the Win32 API.
    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// RAII wrapper for a pointer that must be freed with `LocalFree`.
    struct LocalPtr<T>(*mut T);
    impl<T> Drop for LocalPtr<T> {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // Invariants: `self.0` came from a Win32 call that documents
                // `LocalFree` as its matching deallocator (e.g.
                // ConvertStringSecurityDescriptorToSecurityDescriptorW,
                // ConvertSidToStringSidW, GetNamedSecurityInfoW's returned
                // descriptor).
                unsafe { LocalFree(self.0.cast()) };
            }
        }
    }

    /// Reject `dir`/`file` when its NTFS owner is neither the current
    /// process's user nor the token's default owner (`TokenOwner`). The
    /// default owner is the SID Windows stamps on objects this process
    /// creates; for an elevated Administrators member that is the
    /// Administrators group, not the user SID. A folder owned by a
    /// different account is still refused. SIDs are compared as strings
    /// (the same form `mcp::current_user_sid` returns).
    pub(crate) fn require_owner_is_current_user(path: &Path) -> std::io::Result<()> {
        let want = crate::mcp::current_user_sid()?;
        let token_owner = crate::mcp::current_token_owner_sid()?;
        let path_w = wide(path);
        let mut owner: PSID = std::ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // Invariants: `path_w` is NUL-terminated UTF-16; all out-pointers are
        // valid; on success the returned `sd` must be freed with LocalFree.
        let rc = unsafe {
            GetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        let _sd_guard = LocalPtr::<std::ffi::c_void>(sd.cast());
        if rc != ERROR_SUCCESS {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        let mut sid_w: *mut u16 = std::ptr::null_mut();
        // Invariants: `owner` points into the SD we hold; `sid_w` is a valid
        // out-pointer.
        let ok: BOOL = unsafe { ConvertSidToStringSidW(owner, &mut sid_w) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let _sid_guard = LocalPtr::<u16>(sid_w);
        // Invariants: on success `sid_w` is a NUL-terminated UTF-16 string.
        let got = unsafe {
            let n = (0..).take_while(|&i| *sid_w.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(sid_w, n))
        };
        if !super::owner_matches_token(&got, &want, &token_owner) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                super::owner_mismatch_message(path, &got, &want),
            ));
        }
        Ok(())
    }

    /// Replace `path`'s DACL with a non-inheriting one (`P`: no inherited ACEs)
    /// that grants `FA` (`FILE_ALL_ACCESS`) only to the current user and to
    /// SYSTEM. `inheritable` adds the object/container inherit flags so new
    /// children of a directory start with the same ACL; files pass `false`.
    pub(crate) fn set_owner_only_dacl(path: &Path, inheritable: bool) -> std::io::Result<()> {
        let sid = crate::mcp::current_user_sid()?;
        let flags = if inheritable { "OICI" } else { "" };
        let sddl = format!("D:P(A;{flags};FA;;;{sid})(A;{flags};FA;;;SY)");
        let sddl_w: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // Invariants: `sddl_w` is NUL-terminated UTF-16; `sd` is a valid
        // out-pointer; on success the returned SD must be freed with
        // LocalFree.
        let ok: BOOL = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_w.as_ptr(),
                SDDL_REVISION_1 as u32,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let _sd_guard = LocalPtr::<std::ffi::c_void>(sd.cast());
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut present: BOOL = 0;
        let mut defaulted: BOOL = 0;
        // Invariants: `sd` is a valid descriptor; the out-pointers are
        // valid; the DACL pointer aliases memory owned by `sd` and lives
        // until `_sd_guard` drops.
        let ok: BOOL =
            unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if present == 0 {
            return Err(std::io::Error::other("the built descriptor has no DACL"));
        }
        let path_w = wide(path);
        // Invariants: `path_w` is NUL-terminated UTF-16; `dacl` is a valid DACL
        // from the SD above. PROTECTED_DACL_SECURITY_INFORMATION drops
        // inherited ACEs, so a shared parent's ACL grants no one else access.
        let rc = unsafe {
            SetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null_mut(),
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        Ok(())
    }
}

/// Create `dir` mode 0700 if it is absent, then require it to be a real
/// directory (not a symlink), owned by the current effective uid, with no
/// group/other permission bits. Anything else means another user may control
/// it, so we refuse rather than write through it.
///
/// Crate-visible so `mcp.rs` (socket parent dir) and `main.rs`
/// (fallback instance lock dir) can reuse the exact same hardening
/// instead of a path-based `chmod` that follows symlinks.
#[cfg(unix)]
pub(crate) fn ensure_owned_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    // symlink_metadata, NOT metadata: a symlink planted here must be rejected,
    // not silently followed.
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is not a directory (possible symlink attack)",
            dir.display()
        )));
    }
    if meta.uid() != current_euid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is not owned by the current user", dir.display()),
        ));
    }
    // A pre-existing dir we own but with loose bits: tighten it (fails loudly
    // if we somehow cannot).
    if meta.mode() & 0o077 != 0 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// The current effective uid, for the ownership check above. No `libc`
/// dependency: `geteuid(2)` takes no arguments and cannot fail.
#[cfg(unix)]
pub(crate) fn current_euid() -> u32 {
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid() has no arguments, no error path, and no side effects.
    unsafe { geteuid() }
}

/// A known agent CLI and whether it's installed (found on PATH).
#[derive(serde::Serialize, Clone)]
pub struct AgentCli {
    pub id: String,
    pub label: String,
    pub bin: String,
    pub found: bool,
}

/// PATH as the user's login shell sees it. macOS GUI apps inherit launchd's
/// minimal PATH (/usr/bin:/bin:…), NOT the shell profile's — so agent CLIs
/// installed via Homebrew/npm/~/.local/bin are invisible to the app process.
/// Ask the login shell (the same one the embedded terminal runs) once and
/// cache it. Falls back to the process PATH.
///
/// Windows: the process PATH as is. There is no `$SHELL` to ask, and a GUI
/// app started from Explorer already gets the user + system PATH from the
/// registry (the same PATH the embedded PowerShell inherits).
pub fn login_shell_path() -> String {
    #[cfg(windows)]
    {
        std::env::var("PATH").unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        use std::sync::OnceLock;
        static PATH: OnceLock<String> = OnceLock::new();
        PATH.get_or_init(|| {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
            probe_login_path(&shell)
        })
        .clone()
    }
}

/// Run `shell -lc 'printf %s "$PATH"'` and return the PATH it prints,
/// or the process PATH if the shell fails, times out or prints nothing.
///
/// Timeout-guarded: a profile that never returns must not wedge the
/// `OnceLock` in [`login_shell_path`] forever (it would block every future
/// PATH lookup). The shell runs in a private per-call working directory
/// (see `mcp::PrivateCwd`), never the shared temp dir; if that directory
/// cannot be made the probe is skipped.
#[cfg(not(windows))]
fn probe_login_path(shell: &str) -> String {
    let process_path = || std::env::var("PATH").unwrap_or_default();
    let Ok(cwd) = crate::mcp::private_cwd_or_temp() else {
        return process_path();
    };
    crate::mcp::run_with_timeout(
        shell,
        &["-lc", "printf %s \"$PATH\""],
        cwd.path(),
        SHELL_PROBE_TIMEOUT,
    )
    .ok()
    .filter(|(ok, _, _)| *ok)
    .map(|(_, stdout, _)| stdout.trim().to_string())
    .filter(|p| !p.is_empty())
    .unwrap_or_else(process_path)
}

fn on_path(bin: &str) -> bool {
    find_on_path(bin).is_some()
}

/// Absolute path of `bin` on the login shell's PATH, if present. On Windows
/// a bare name is tried with each `%PATHEXT%` extension (see
/// [`path_candidates`]), so `claude` finds `claude.exe` or npm's `claude.cmd`.
pub fn find_on_path(bin: &str) -> Option<PathBuf> {
    let pathext = std::env::var("PATHEXT").unwrap_or_default();
    find_in_path(bin, &login_shell_path(), &pathext, cfg!(windows))
}

/// [`find_on_path`] with every input explicit, so the Windows rules can be
/// tested on any OS.
///
/// Empty PATH elements (e.g. `PATH="/usr/bin:"`) are skipped, and only
/// absolute candidates are returned. `std::env::split_paths` yields the
/// empty string for an empty element, which `Path::join` leaves as the bare
/// name (`claude`) — handing that relative name to `proc::command` would
/// let the spawned child resolve it against its own cwd (the agent cwd),
/// so a placed `./claude` in a relative directory could win.
pub(crate) fn find_in_path(bin: &str, path: &str, pathext: &str, windows: bool) -> Option<PathBuf> {
    let names = path_candidates(bin, pathext, windows);
    std::env::split_paths(path)
        // Reject empty elements and any relative directory: a resolved
        // program handed to the child must be absolute, so the child's cwd
        // cannot steer the binary lookup.
        .filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
        .find_map(|dir| {
            names.iter().find_map(|name| {
                let candidate = dir.join(name);
                // Belt and braces: the join of an absolute dir with a bare
                // name is itself absolute, but assert it so a future change
                // can't regress silently.
                if !candidate.is_absolute() {
                    return None;
                }
                is_runnable_file(&candidate, windows).then_some(candidate)
            })
        })
}

/// `%PATHEXT%` when the variable is unset.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// File names to look for in one PATH directory.
///
/// Unix: the bare name. Windows: a name that already has an extension
/// (`pwsh.exe`) as is; else the name plus each `%PATHEXT%` extension in
/// order, then `.ps1`. The bare name is NOT tried on Windows: npm writes an
/// extensionless POSIX `sh` script next to `claude.cmd` / `claude.ps1`, and
/// Windows cannot run it. `.ps1` comes last: PowerShell (the terminal shell)
/// runs a script-only install too.
pub(crate) fn path_candidates(bin: &str, pathext: &str, windows: bool) -> Vec<String> {
    if !windows || Path::new(bin).extension().is_some() {
        return vec![bin.to_string()];
    }
    let pathext = if pathext.trim().is_empty() {
        DEFAULT_PATHEXT
    } else {
        pathext
    };
    let mut exts: Vec<String> = Vec::new();
    for e in pathext.split(';').map(str::trim) {
        let e = e.to_ascii_lowercase();
        if e.len() > 1 && e.starts_with('.') && !exts.contains(&e) {
            exts.push(e);
        }
    }
    if !exts.iter().any(|e| e == ".ps1") {
        exts.push(".ps1".into());
    }
    exts.into_iter().map(|e| format!("{bin}{e}")).collect()
}

/// A file we could run. Windows: any non-directory entry, including the
/// 0-byte App Execution Alias reparse points in `WindowsApps` (a Store
/// install of `pwsh.exe` is one), which `is_file()` cannot follow.
fn is_runnable_file(p: &Path, windows: bool) -> bool {
    if windows {
        return std::fs::symlink_metadata(p)
            .map(|m| !m.is_dir())
            .unwrap_or(false);
    }
    p.is_file() && is_executable(p)
}

/// Whether the login shell can run `bin` — catches aliases and shell
/// functions (e.g. a `codex` alias) that a PATH file-scan can't see. One
/// interactive-shell invocation per binary, done once at detect time.
///
/// Windows: always false. The PATH + PATHEXT scan finds `.exe` files, npm's
/// `.cmd` / `.ps1` shims and Store aliases; a function defined only in a
/// PowerShell profile is not detected (the user can still type it).
fn shell_can_run(bin: &str) -> bool {
    // Only allow simple command names; anything else can't be a chip.
    if !bin
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return false;
    }
    if cfg!(windows) {
        return false;
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    shell_can_run_with(&shell, bin)
}

/// `shell -lic 'command -v bin'`, true when it exits 0.
///
/// Timeout-guarded like [`login_shell_path`]: an interactive profile that
/// blocks (network prompt, `read`, …) must not hang agent detection. Runs in
/// a private per-call working directory (see `mcp::PrivateCwd`); false if
/// that cannot be made.
fn shell_can_run_with(shell: &str, bin: &str) -> bool {
    let Ok(cwd) = crate::mcp::private_cwd_or_temp() else {
        return false;
    };
    crate::mcp::run_with_timeout(
        shell,
        &["-lic", &format!("command -v {bin} >/dev/null 2>&1")],
        cwd.path(),
        SHELL_PROBE_TIMEOUT,
    )
    .map(|(ok, _, _)| ok)
    .unwrap_or(false)
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_p: &Path) -> bool {
    true
}

/// Detect which agent CLIs are installed: fast PATH scan first (using the
/// login shell's PATH), then an alias/function-aware shell check for the
/// rest. The list is deliberately small and well-known; anything else the
/// user just types themselves.
// Async so the shell probes run on Tauri's worker pool, never blocking the
// UI thread (each interactive-shell check can take ~100ms+).
#[tauri::command]
pub async fn detect_agents(webview_window: tauri::WebviewWindow) -> Vec<AgentCli> {
    let _scope = crate::windows::enter(webview_window.label());
    let known: [(&str, &str, &str); 8] = [
        ("claude", "Claude Code", "claude"),
        ("codex", "Codex", "codex"),
        ("kiro", "Kiro", "kiro-cli"),
        ("grok", "Grok", "grok"),
        ("cursor", "Cursor CLI", "cursor-agent"),
        ("opencode", "opencode", "opencode"),
        ("antigravity", "Antigravity", "agy"),
        ("gemini", "Gemini", "gemini"),
    ];
    // Remote workspace: the chips launch agents in the REMOTE shell, so ask
    // the remote login shell what it can run (one round trip). A failed
    // probe reports nothing found rather than the local machine's agents.
    if crate::remote::is_active() {
        let bins: Vec<&str> = known.iter().map(|(_, _, b)| *b).collect();
        let found = crate::remote::detect_agent_bins(&bins).unwrap_or_default();
        return known
            .iter()
            .map(|(id, label, bin)| AgentCli {
                id: id.to_string(),
                label: label.to_string(),
                bin: bin.to_string(),
                found: found.iter().any(|f| f == bin),
            })
            .collect();
    }
    known
        .iter()
        .map(|(id, label, bin)| AgentCli {
            id: id.to_string(),
            label: label.to_string(),
            bin: bin.to_string(),
            found: on_path(bin) || shell_can_run(bin),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn owner_mismatch_message_names_the_folder_and_the_expected_owner() {
        let m = owner_mismatch_message(
            Path::new(r"C:\Temp\sparkdown\k"),
            "S-1-5-32-544",
            "S-1-5-21-1-2-3-1001",
        );
        assert!(m.contains(r"C:\Temp\sparkdown\k"), "{m}");
        assert!(m.contains("S-1-5-32-544"), "{m}");
        assert!(m.contains("expected it to belong to"), "{m}");
        assert!(m.contains("S-1-5-21-1-2-3-1001"), "{m}");
    }

    #[test]
    fn owner_matches_token_accepts_the_user_or_the_token_default_owner() {
        const USER: &str = "S-1-5-21-1-2-3-500";
        const ADMINS: &str = "S-1-5-32-544";
        const OTHER: &str = "S-1-5-21-9-9-9-1001";
        // Unelevated: default owner is the user.
        assert!(owner_matches_token(USER, USER, USER));
        // Elevated: folders the process creates are owned by Administrators.
        assert!(owner_matches_token(ADMINS, USER, ADMINS));
        // Still accept a folder the user themselves own.
        assert!(owner_matches_token(USER, USER, ADMINS));
        // A different account is refused, whether or not the token default
        // owner is the Administrators group.
        assert!(!owner_matches_token(OTHER, USER, ADMINS));
        assert!(!owner_matches_token(OTHER, USER, USER));
        // SID strings are compared case-insensitively.
        assert!(owner_matches_token("s-1-5-32-544", USER, ADMINS));
    }

    use super::*;

    #[test]
    fn context_keys_are_sixteen_lowercase_hex_digits() {
        assert!(is_context_key(&workspace_key("/w")));
        assert!(!is_context_key("mcp.sock"));
        assert!(!is_context_key("instance.lock"));
        assert!(!is_context_key("A430D84680AABD0B"));
        assert!(!is_context_key("a430d84680aabd0"));
    }

    #[test]
    fn removing_context_dirs_leaves_other_entries_and_kept_keys() {
        let base = std::env::temp_dir().join(format!("sd-ctx-purge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let gone = workspace_key("/gone");
        let kept = workspace_key("/kept");
        for d in [&gone, &kept, &"notakey".to_string()] {
            std::fs::create_dir_all(base.join(d).join("buffers")).unwrap();
            std::fs::write(base.join(d).join("buffers").join("x.md"), "text").unwrap();
        }
        std::fs::write(base.join("mcp.sock"), "").unwrap();
        remove_context_dirs_in(&base, &HashSet::from([kept.clone()]));
        assert!(!base.join(&gone).exists());
        assert!(base.join(&kept).join("buffers").join("x.md").exists());
        assert!(base.join("notakey").exists());
        assert!(base.join("mcp.sock").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn removing_context_dirs_leaves_a_link_and_its_target() {
        let base = std::env::temp_dir().join(format!("sd-ctx-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep.md"), "mine").unwrap();
        let inner = base.join("ctx");
        std::fs::create_dir_all(&inner).unwrap();
        let key = workspace_key("/linked");
        std::os::unix::fs::symlink(&outside, inner.join(&key)).unwrap();
        remove_context_dirs_in(&inner, &HashSet::new());
        assert!(std::fs::symlink_metadata(inner.join(&key)).is_ok());
        assert!(outside.join("keep.md").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A link at the context root: the purge removes nothing in the folder
    /// the link points to, and leaves the link itself.
    #[cfg(unix)]
    #[test]
    fn purge_leaves_the_target_of_a_link_at_the_context_root() {
        let scratch = tempfile::tempdir().unwrap();
        let target = scratch.path().join("elsewhere");
        let hex = "0123456789abcdef";
        assert!(is_context_key(hex));
        std::fs::create_dir_all(target.join(hex)).unwrap();
        std::fs::write(target.join(hex).join("file.txt"), "keep me").unwrap();
        let base = scratch.path().join("sparkdown");
        std::os::unix::fs::symlink(&target, &base).unwrap();
        remove_context_dirs_in(&base, &HashSet::new());
        assert!(target.join(hex).join("file.txt").exists());
        assert!(std::fs::symlink_metadata(&base).is_ok());
    }

    /// A real context root owned by this user: key-named dirs are removed as
    /// before.
    #[test]
    fn purge_removes_key_dirs_under_a_real_context_root() {
        let scratch = tempfile::tempdir().unwrap();
        let base = scratch.path().join("sparkdown");
        let key = workspace_key("/valid");
        std::fs::create_dir_all(base.join(&key).join("buffers")).unwrap();
        std::fs::write(base.join(&key).join("buffers").join("x.md"), "t").unwrap();
        remove_context_dirs_in(&base, &HashSet::new());
        assert!(!base.join(&key).exists());
        assert!(base.exists());
    }

    #[test]
    fn a_closed_window_releases_only_dirs_no_other_window_uses() {
        let mut map: HashMap<String, HashSet<String>> = HashMap::new();
        map.insert(
            "w-a".into(),
            HashSet::from(["k1".to_string(), "k2".to_string()]),
        );
        map.insert("w-b".into(), HashSet::from(["k2".to_string()]));
        let mut freed = release_keys(&mut map, "w-a");
        freed.sort();
        assert_eq!(freed, vec!["k1".to_string()]);
        assert!(!map.contains_key("w-a"));
        assert_eq!(release_keys(&mut map, "w-b"), vec!["k2".to_string()]);
        assert!(release_keys(&mut map, "w-c").is_empty());
    }

    /// Switching context sharing off (`remove_all_context_dirs`) also drains
    /// the published-remote tracker, running the SSH-side wipe for every
    /// tracked session, so a sibling window's
    /// `<remote $HOME>/.cache/sparkdown/<client-id>/<key>/buffers/*` does not
    /// stay behind. The primed entries have an empty `$HOME`, so
    /// `clear_all_context` returns before any real ssh. The local-tree
    /// purge is checked alongside.
    #[test]
    #[serial_test::serial(session)]
    fn pref_off_drains_remote_tracker_and_still_purges_local_tree() {
        // Seed the remote tracker as if two sibling windows had published
        // context on two hosts (page reloaded / sibling window).
        crate::remote::test_published_remote_clear();
        crate::remote::test_insert_published_remote("w-a", "hostA");
        crate::remote::test_insert_published_remote("w-b", "hostB");
        assert_eq!(crate::remote::test_published_remote_len(), 2);

        // Valid-input side: a key-shaped local dir must still be removed,
        // a non-key entry and the mcp.sock-style sibling must be kept.
        // (Covers the existing local semantics.)
        let base = std::env::temp_dir().join(format!("sd-ctx-prefoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let gone = workspace_key("/ctx-gone");
        std::fs::create_dir_all(base.join(&gone).join("buffers")).unwrap();
        std::fs::write(
            base.join(&gone).join("buffers").join("secret.md"),
            "unsaved",
        )
        .unwrap();
        std::fs::create_dir_all(base.join("notakey")).unwrap();
        std::fs::write(base.join("mcp.sock"), "").unwrap();
        remove_context_dirs_in(&base, &HashSet::new());
        assert!(!base.join(&gone).exists(), "local key dir must be gone");
        assert!(base.join("notakey").exists());
        assert!(base.join("mcp.sock").exists());
        let _ = std::fs::remove_dir_all(&base);

        // The real pref-off entry point: what `save_config` calls when
        // "Share editor context with agents" is switched off.
        remove_all_context_dirs();

        // The tracker is drained (an SSH-side wipe was attempted for every
        // tracked session).
        assert_eq!(
            crate::remote::test_published_remote_len(),
            0,
            "remove_all_context_dirs must drain the published-remote tracker",
        );
    }

    #[test]
    #[serial_test::serial(session)]
    fn pref_off_without_any_remote_published_is_still_a_valid_local_purge() {
        // Valid-input regression: with no remote-published entries,
        // `remove_all_context_dirs` behaves exactly like before: it clears
        // the local written-dirs map and purges the local tree. No ssh
        // call fires because the tracker is empty.
        crate::remote::test_published_remote_clear();
        written_dirs()
            .entry("w-local".into())
            .or_default()
            .insert("somekey".into());
        remove_all_context_dirs();
        assert!(written_dirs().is_empty());
        assert_eq!(crate::remote::test_published_remote_len(), 0);
    }

    #[test]
    #[serial_test::serial(session)]
    fn release_window_drops_the_windows_remote_tracker_entry() {
        // Closing one window must drop its remote-tracker entry so a
        // later wholesale clear does not retry an SSH wipe for a dead
        // window label. Other windows' entries stay.
        crate::remote::test_published_remote_clear();
        crate::remote::test_insert_published_remote("w-close", "h1");
        crate::remote::test_insert_published_remote("w-keep", "h2");
        release_window("w-close");
        assert_eq!(crate::remote::test_published_remote_len(), 1);
        crate::remote::test_published_remote_clear();
    }

    #[test]
    fn sanitizes_buffer_names() {
        assert_eq!(sanitize_name("Untitled"), "Untitled");
        assert_eq!(sanitize_name("my spec/../etc"), "my_spec_.._etc");
        assert_eq!(sanitize_name(""), "buffer.md");
    }

    #[test]
    fn truncation_never_splits_a_multibyte_char() {
        // 'é' is 2 bytes; a cut at byte 3 lands inside the second 'é'.
        let s = "aéé";
        assert_eq!(truncate_at_char_boundary(s, 3), "aé");
        assert_eq!(truncate_at_char_boundary(s, 5), "aéé");
        assert_eq!(truncate_at_char_boundary(s, 0), "");
        // 4-byte emoji straddling the real limit.
        let big = format!("{}😀", "x".repeat(MAX_BUFFER_BYTES - 2));
        let cut = truncate_at_char_boundary(&big, MAX_BUFFER_BYTES);
        assert_eq!(cut.len(), MAX_BUFFER_BYTES - 2);
        assert!(cut.chars().all(|c| c == 'x'));
    }

    /// Uses the real shared context root, which the pref-off tests purge
    /// wholesale (remove_all_context_dirs). Run under their serial key so a
    /// purge cannot overlap this clear: on Windows, opening a directory that
    /// another thread is in the middle of deleting fails with
    /// "Access is denied. (os error 5)".
    #[test]
    #[serial_test::serial(session)]
    fn clear_removes_the_context_dir_and_tolerates_absence() {
        let root = format!("/tmp/sd-test-{}", std::process::id());
        let dir = context_dir_for(&root).unwrap();
        std::fs::create_dir_all(dir.join("buffers")).unwrap();
        std::fs::write(dir.join("buffers").join("x.md"), "secret").unwrap();
        agent_context_clear_impl(root.clone()).unwrap();
        assert!(!dir.exists());
        agent_context_clear_impl(root).unwrap(); // already gone: not an error
    }

    #[test]
    fn context_dir_is_stable_and_distinct() {
        let a1 = context_dir_for("/Users/x/proj-a").unwrap();
        let a2 = context_dir_for("/Users/x/proj-a").unwrap();
        let b = context_dir_for("/Users/x/proj-b").unwrap();
        assert_eq!(a1, a2);
        assert_ne!(a1, b);
    }

    #[test]
    fn workspace_key_is_fnv1a_and_toolchain_stable() {
        // Canonical FNV-1a/64 test vector; a DefaultHasher would differ and
        // could change between Rust releases, orphaning tmux sessions.
        assert_eq!(workspace_key("hello"), "a430d84680aabd0b");
        assert_eq!(workspace_key("/Users/x/proj-a"), "f551ff7622e69587");
    }

    /// A `buffers/` symlink planted by another user must be refused, not
    /// followed — otherwise our cleanup loop would delete the link's target.
    #[cfg(unix)]
    #[test]
    fn refuses_a_symlinked_buffers_dir() {
        let base = std::env::temp_dir().join(format!(
            "sd-sym-{}-{}",
            std::process::id(),
            workspace_key("sym-test")
        ));
        let key_dir = base.join("sparkdown").join("k");
        std::fs::create_dir_all(&key_dir).unwrap();
        let victim = base.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::os::unix::fs::symlink(&victim, key_dir.join("buffers")).unwrap();
        // ensure_owned_dir must reject the symlink at the buffers level.
        let err = secure_context_tree(&key_dir.join("buffers")).unwrap_err();
        assert!(
            err.to_string().contains("not a directory"),
            "unexpected error: {err}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Windows twin of `refuses_a_symlinked_buffers_dir`: a junction
    /// (directory reparse point) at `buffers/`, made by another local
    /// account, is refused by `secure_context_tree`, so its target does not
    /// receive `context.json` or the shadow buffers.
    #[cfg(windows)]
    #[test]
    fn refuses_a_reparse_point_buffers_dir() {
        let base = std::env::temp_dir().join(format!(
            "sd-junction-{}-{}",
            std::process::id(),
            workspace_key("junction-test")
        ));
        let key_dir = base.join("sparkdown").join("k");
        std::fs::create_dir_all(&key_dir).unwrap();
        let target = base.join("target");
        std::fs::create_dir_all(&target).unwrap();
        // Create a directory junction with `mklink /J` (needs no privilege).
        let status = crate::proc::command("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                &key_dir.join("buffers").to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        let err = secure_context_tree(&key_dir.join("buffers")).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("reparse") || msg.contains("not a directory"),
            "unexpected error: {err}"
        );
        // The target directory must still be intact — we did not write through
        // the junction.
        assert!(target.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Normal Windows flow: a fresh context tree is created, is not a
    /// reparse point, and its owner is the current user or the token's
    /// default owner. A file written via `write_private_file` gets its
    /// own DACL instead of the parent's.
    #[cfg(windows)]
    #[test]
    fn windows_context_tree_is_owner_only_and_not_a_reparse_point() {
        use super::windows_acl;
        let base = std::env::temp_dir().join(format!(
            "sd-wintree-{}-{}",
            std::process::id(),
            workspace_key("wintree")
        ));
        let _ = std::fs::remove_dir_all(&base);
        let key_dir = base.join("sparkdown").join("k");
        let buf_dir = key_dir.join("buffers");
        std::fs::create_dir_all(base.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&base).unwrap();
        secure_context_tree(&buf_dir).unwrap();
        for level in [&base.join("sparkdown"), &key_dir, &buf_dir] {
            let meta = std::fs::symlink_metadata(level).unwrap();
            assert!(meta.is_dir(), "{} is not a directory", level.display());
            assert!(
                !windows_acl::is_reparse_point(&meta),
                "{} is a reparse point",
                level.display()
            );
            windows_acl::require_owner_is_current_user(level).unwrap();
        }
        let f = buf_dir.join("Untitled.md");
        write_private_file(&f, b"hello").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"hello");
        windows_acl::require_owner_is_current_user(&f).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn path_candidates_use_pathext_on_windows_only() {
        assert_eq!(path_candidates("claude", ".EXE;.CMD", false), ["claude"]);
        assert_eq!(
            path_candidates("claude", ".COM;.EXE;.BAT;.CMD", true),
            [
                "claude.com",
                "claude.exe",
                "claude.bat",
                "claude.cmd",
                "claude.ps1"
            ]
        );
        // Unset PATHEXT: the Windows default list.
        assert_eq!(
            path_candidates("codex", " ", true),
            [
                "codex.com",
                "codex.exe",
                "codex.bat",
                "codex.cmd",
                "codex.ps1"
            ]
        );
        // .ps1 already listed: kept in place, not added twice.
        assert_eq!(
            path_candidates("x", ".PS1;.EXE;.exe", true),
            ["x.ps1", "x.exe"]
        );
        // A name with an extension is looked up as is.
        assert_eq!(path_candidates("pwsh.exe", ".EXE", true), ["pwsh.exe"]);
    }

    /// The Windows lookup rules against a real directory (runs on any OS):
    /// npm's three shims resolve to the `.cmd` (never the extensionless sh
    /// script); an `.exe` earlier on PATH wins; a `.ps1`-only install is
    /// found; dirs with spaces and an apostrophe are fine.
    #[test]
    fn windows_lookup_finds_npm_shims_and_exes() {
        let base = std::env::temp_dir().join(format!("sd find O'Brien {}", std::process::id()));
        let npm = base.join("npm dir");
        let native = base.join("native");
        std::fs::create_dir_all(&npm).unwrap();
        std::fs::create_dir_all(&native).unwrap();
        for f in [
            "claude",
            "claude.cmd",
            "claude.ps1",
            "only.ps1",
            "codex.cmd",
        ] {
            std::fs::write(npm.join(f), "x").unwrap();
        }
        std::fs::write(native.join("codex.exe"), "x").unwrap();
        std::fs::create_dir_all(npm.join("adir.exe")).unwrap();
        let path = std::env::join_paths([&native, &npm]).unwrap();
        let path = path.to_string_lossy();
        let found = |bin: &str| find_in_path(bin, &path, ".COM;.EXE;.BAT;.CMD", true);
        assert_eq!(found("claude"), Some(npm.join("claude.cmd")));
        assert_eq!(found("codex"), Some(native.join("codex.exe")));
        assert_eq!(found("only"), Some(npm.join("only.ps1")));
        assert_eq!(found("adir"), None, "a directory is not a program");
        assert_eq!(found("missing"), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `find_in_path` must reject empty and relative PATH elements, so the
    /// spawned child cannot resolve `argv[0]` against its own cwd when we
    /// hand it a bare name from an empty PATH entry or a relative directory.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn find_in_path_rejects_relative_entries() {
        use std::fs::File;
        use std::os::unix::fs::PermissionsExt;

        let temp_base =
            std::env::temp_dir().join(format!("sd-find-in-path-test-{}", std::process::id()));
        std::fs::create_dir_all(&temp_base).unwrap();

        let relative_dir = temp_base.join("relative");
        std::fs::create_dir(&relative_dir).unwrap();

        let fake_claude = relative_dir.join("claude");
        File::create(&fake_claude).unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Restores the working directory even if an assertion fails.
        struct RestoreCwd(PathBuf);
        impl Drop for RestoreCwd {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let _restore = RestoreCwd(std::env::current_dir().unwrap());
        std::env::set_current_dir(&temp_base).unwrap();

        // With the real file present, a relative PATH entry would find it
        // but find_in_path must reject it
        let result = find_in_path("claude", "./relative:/usr/bin", "", false);
        assert!(
            result.is_none(),
            "find_in_path should reject relative PATH entries even when the file exists"
        );

        // Empty PATH entry should also be rejected
        assert_eq!(find_in_path("claude", ":/usr/bin", "", false), None);
        assert_eq!(find_in_path("claude", "", "", false), None);

        let _ = std::fs::remove_dir_all(&temp_base);
    }

    /// The login-shell PATH probe spawns the shell in a private per-call
    /// directory, not the shared temp dir.
    #[test]
    #[cfg(unix)]
    fn login_path_probe_uses_private_cwd() {
        let shell = crate::mcp::cwd_probe::FakeShell::new("login");
        let path = probe_login_path(shell.path());
        assert!(
            path.contains("__SD_PATH__"),
            "the probe output was used, not the process PATH: {path}"
        );
        shell.assert_ran_in_private_cwd();
    }

    /// The `command -v` probe spawns the shell in a private per-call
    /// directory, not the shared temp dir.
    #[test]
    #[cfg(unix)]
    fn shell_can_run_probe_uses_private_cwd() {
        let shell = crate::mcp::cwd_probe::FakeShell::new("canrun");
        assert!(shell_can_run_with(shell.path(), "claude"));
        shell.assert_ran_in_private_cwd();
    }

    /// A context dir under the real context root, removed again on drop (also
    /// when an assertion fails). `buffers/` is made read-only on Unix, so
    /// removing the tree fails with permission denied, which stands in for the
    /// Windows "Access is denied" while another thread deletes the same dir.
    #[cfg(unix)]
    struct DeniedDir {
        root: String,
        dir: PathBuf,
        /// Only the original removes the dir on drop; a clone handed to the
        /// helper thread must not, or it would delete the dir by itself.
        owner: bool,
    }

    #[cfg(unix)]
    impl DeniedDir {
        fn new(tag: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let root = format!("/tmp/sd-denied-{tag}-{}", std::process::id());
            let dir = context_dir_for(&root).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("buffers")).unwrap();
            std::fs::write(dir.join("buffers").join("x.md"), "text").unwrap();
            std::fs::set_permissions(dir.join("buffers"), std::fs::Permissions::from_mode(0o555))
                .unwrap();
            Self {
                root,
                dir,
                owner: true,
            }
        }

        fn buffers_mode(&self, mode: u32) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                self.dir.join("buffers"),
                std::fs::Permissions::from_mode(mode),
            );
        }

        /// Run `action` on another thread after `delay`, like the other side of
        /// the race finishing.
        fn later(
            &self,
            delay: Duration,
            action: impl FnOnce(&Self) + Send + 'static,
        ) -> std::thread::JoinHandle<()>
        where
            Self: Clone,
        {
            let me = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                action(&me);
            })
        }
    }

    #[cfg(unix)]
    impl Clone for DeniedDir {
        fn clone(&self) -> Self {
            Self {
                root: self.root.clone(),
                dir: self.dir.clone(),
                owner: false,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for DeniedDir {
        fn drop(&mut self) {
            if !self.owner {
                return;
            }
            self.buffers_mode(0o755);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(session)]
    fn clear_retries_access_denied_until_the_other_remover_is_done() {
        let d = DeniedDir::new("clear-retry");
        assert!(
            std::fs::remove_dir_all(&d.dir).is_err(),
            "setup: removing the read-only tree must fail"
        );
        // The other remover finishes 300 ms later: the tree becomes removable
        // again and is still there, so this clear has to remove it.
        let other = d.later(Duration::from_millis(300), |d| d.buffers_mode(0o755));
        let result = agent_context_clear_impl(d.root.clone());
        other.join().unwrap();
        assert_eq!(
            result,
            Ok(()),
            "clear must wait out a passing access denied"
        );
        assert!(!d.dir.exists());
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(session)]
    fn clear_returns_access_denied_when_the_dir_stays() {
        let d = DeniedDir::new("clear-stays");
        let result = agent_context_clear_impl(d.root.clone());
        assert!(result.is_err());
        let msg = result.unwrap_err();
        assert!(msg.starts_with("context clear: "), "{msg}");
        assert!(d.dir.join("buffers").join("x.md").exists());
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(session)]
    fn release_window_retries_access_denied_until_the_dir_can_be_removed() {
        let d = DeniedDir::new("release-retry");
        let label = format!("w-denied-{}", std::process::id());
        written_dirs()
            .entry(label.clone())
            .or_default()
            .insert(workspace_key(&d.root));
        let other = d.later(Duration::from_millis(300), |d| d.buffers_mode(0o755));
        release_window(&label);
        other.join().unwrap();
        assert_eq!(
            usize::from(d.dir.exists()),
            0,
            "release_window must wait out a passing access denied"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(session)]
    fn remove_all_context_dirs_retries_access_denied_until_the_dir_can_be_removed() {
        let d = DeniedDir::new("purge-retry");
        let other = d.later(Duration::from_millis(300), |d| d.buffers_mode(0o755));
        remove_all_context_dirs();
        other.join().unwrap();
        assert_eq!(
            usize::from(d.dir.exists()),
            0,
            "remove_all_context_dirs must wait out a passing access denied"
        );
    }

    /// Read-only dirs under key-shaped names in a private base: removing them
    /// is refused until the mode is restored, like a dir another thread is
    /// still deleting.
    #[cfg(unix)]
    struct StuckDirs {
        base: PathBuf,
        dirs: Vec<PathBuf>,
    }

    #[cfg(unix)]
    impl StuckDirs {
        fn new(tag: &str, n: usize) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let base = std::env::temp_dir().join(format!("sd-ctx-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let dirs: Vec<PathBuf> = (0..n)
                .map(|i| {
                    let dir = base.join(workspace_key(&format!("/{tag}-{i}")));
                    std::fs::create_dir_all(dir.join("buffers")).unwrap();
                    std::fs::write(dir.join("buffers").join("x.md"), "text").unwrap();
                    std::fs::set_permissions(
                        dir.join("buffers"),
                        std::fs::Permissions::from_mode(0o555),
                    )
                    .unwrap();
                    dir
                })
                .collect();
            Self { base, dirs }
        }

        /// `false` when permissions are not enforced (running as root), so
        /// there is nothing to wait on.
        fn is_enforced(&self) -> bool {
            std::fs::remove_dir_all(&self.dirs[0]).is_err()
        }
    }

    #[cfg(unix)]
    impl Drop for StuckDirs {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            for dir in &self.dirs {
                let _ = std::fs::set_permissions(
                    dir.join("buffers"),
                    std::fs::Permissions::from_mode(0o755),
                );
            }
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[cfg(unix)]
    #[test]
    fn purge_of_stuck_dirs_costs_about_one_budget() {
        let stuck = StuckDirs::new("purge-budget", 3);
        if !stuck.is_enforced() {
            eprintln!("SKIP purge_of_stuck_dirs_costs_about_one_budget: the read-only dir can be removed, so permissions are not enforced (running as root)");
            return;
        }
        let started = std::time::Instant::now();
        remove_context_dirs_in(&stuck.base, &HashSet::new());
        let elapsed = started.elapsed();
        // Three dirs sharing one budget take about one budget; allow twice
        // that. A budget per dir would take three times as long.
        assert_eq!(
            elapsed.saturating_sub(REMOVE_RETRY_BUDGET * 2),
            Duration::ZERO
        );
        assert!(stuck.dirs.iter().all(|d| d.exists()));
    }

    #[cfg(unix)]
    #[test]
    fn purge_still_removes_free_dirs_after_the_budget_is_spent() {
        let stuck = StuckDirs::new("purge-free", 3);
        if !stuck.is_enforced() {
            eprintln!("SKIP purge_still_removes_free_dirs_after_the_budget_is_spent: the read-only dir can be removed, so permissions are not enforced (running as root)");
            return;
        }
        let free: Vec<PathBuf> = (0..6)
            .map(|i| {
                let dir = stuck.base.join(workspace_key(&format!("/free-{i}")));
                std::fs::create_dir_all(dir.join("buffers")).unwrap();
                dir
            })
            .collect();
        remove_context_dirs_in(&stuck.base, &HashSet::new());
        assert_eq!(free.iter().filter(|d| d.exists()).count(), 0);
        assert_eq!(stuck.dirs.iter().filter(|d| d.exists()).count(), 3);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(session)]
    fn release_window_of_stuck_dirs_costs_about_one_budget() {
        let stuck: Vec<DeniedDir> = (0..3)
            .map(|i| DeniedDir::new(&format!("release-budget-{i}")))
            .collect();
        if std::fs::remove_dir_all(&stuck[0].dir).is_ok() {
            eprintln!("SKIP release_window_of_stuck_dirs_costs_about_one_budget: the read-only dir can be removed, so permissions are not enforced (running as root)");
            return;
        }
        let label = format!("w-stuck-{}", std::process::id());
        for d in &stuck {
            written_dirs()
                .entry(label.clone())
                .or_default()
                .insert(workspace_key(&d.root));
        }
        let started = std::time::Instant::now();
        release_window(&label);
        let elapsed = started.elapsed();
        assert_eq!(
            elapsed.saturating_sub(REMOVE_RETRY_BUDGET * 2),
            Duration::ZERO
        );
        assert_eq!(stuck.iter().filter(|d| d.dir.exists()).count(), 3);
    }

    /// A wait that lasts three times as long as asked, like a pause that runs
    /// late because the machine is busy.
    fn late_wait(d: Duration) {
        std::thread::sleep(d * 3);
    }

    fn always_denied(_: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ))
    }

    #[test]
    fn retries_stop_at_the_deadline_when_pauses_run_late() {
        let dir = std::env::temp_dir().join(format!("sd-ctx-late-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut budget = REMOVE_RETRY_BUDGET;
        let started = std::time::Instant::now();
        let result = remove_context_dir_with(&dir, &mut always_denied, &mut late_wait, &mut budget);
        let elapsed = started.elapsed();
        let still_there = dir.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        // Pauses that take three times as long still end near one budget.
        // Counting only the pauses asked for waits about three budgets.
        assert_eq!(
            elapsed.saturating_sub(REMOVE_RETRY_BUDGET * 2),
            Duration::ZERO
        );
        assert!(still_there);
    }
}
