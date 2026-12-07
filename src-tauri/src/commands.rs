use crate::config::AppConfig;
use crate::menu::AppMenuHandle;
use crate::PendingFiles;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager, State, WebviewWindow};
use thiserror::Error;

/// Guards Linux/Windows brand-menu popups against re-entry.
///
/// muda 0.20 (pulled in by tauri 2.12 / #171) holds `Menu.platform`'s
/// `RefCell` borrow across GTK's nested `main_iteration` loop in
/// `show_context_menu_for_gtk_window` (`muda` `items/menu.rs:601`). A second
/// `popup_menu_at` while the first is still open panics with
/// `RefCell already borrowed` (E2E P0, 2026-10-02 tip AppImage).
static APP_MENU_POPUP_OPEN: AtomicBool = AtomicBool::new(false);

/// Application error type for all Tauri commands. Serialized as a plain string
/// to the frontend so error messages are human-readable in dialogs.
#[derive(Debug, Error)]
pub enum AppError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid path: {0}")]
    InvalidPath(String),
    #[error("File too large ({size_mb} MB). Maximum supported size is {max_mb} MB.")]
    FileTooLarge { size_mb: u64, max_mb: u64 },
    #[error("Rate limit exceeded, please try again shortly")]
    RateLimited,
    #[error("Config error: {0}")]
    Config(String),
    #[error("{0}")]
    Other(String),
}

impl Serialize for AppError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

/// A single entry in a directory listing, returned by [`list_directory`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    /// The file or directory name (not full path).
    pub name: String,
    /// The absolute path to this entry.
    pub path: String,
    /// Whether this entry is a directory (including symlinks to directories).
    pub is_dir: bool,
    /// Whether this entry is a symbolic link. The explorer marks links and
    /// the Delete prompt names the resolved target.
    #[serde(default)]
    pub is_symlink: bool,
    /// Resolved absolute target of the symlink, when `is_symlink` is true
    /// and the target can be resolved. Display only; never the path any
    /// action is taken on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symlink_target: Option<String>,
}

/// Maximum file size: 50 MB
const MAX_FILE_SIZE: u64 = 50 * 1024 * 1024;

/// Minimum interval between write operations to the SAME path (milliseconds).
const MIN_WRITE_INTERVAL_MS: u64 = 50;

/// How long a path's last-write time is remembered. Bounds the map: a path not
/// written within this window is forgotten (and would pass the next check).
const RATE_LIMIT_RETAIN_MS: u64 = 1_000;

/// Per-path rate limiter for write operations. Enforces a minimum interval
/// between consecutive writes to the SAME file, so runaway saves of one
/// document can't flood disk I/O — while a legitimate save of a different file
/// (e.g. a user save right after an export or perf-trace write) is never
/// wrongly rejected. Managed as Tauri state; injected into [`write_file`].
pub struct WriteRateLimiter {
    last_write_ms: Mutex<HashMap<PathBuf, u64>>,
}

impl Default for WriteRateLimiter {
    fn default() -> Self {
        Self {
            last_write_ms: Mutex::new(HashMap::new()),
        }
    }
}

impl WriteRateLimiter {
    fn check(&self, path: &Path) -> Result<(), AppError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        // A poisoned lock still leaves usable data; recover rather than fail
        // a save.
        let mut map = self
            .last_write_ms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Keep the map bounded: drop paths untouched within the window.
        map.retain(|_, &mut last| now.saturating_sub(last) < RATE_LIMIT_RETAIN_MS);
        if let Some(&last) = map.get(path) {
            if now.saturating_sub(last) < MIN_WRITE_INTERVAL_MS {
                return Err(AppError::RateLimited);
            }
        }
        map.insert(path.to_path_buf(), now);
        Ok(())
    }
}

/// Validates and canonicalizes a file path to prevent directory traversal attacks.
/// Returns the canonical absolute path if valid.
pub(crate) fn validate_path(path: &str) -> Result<PathBuf, AppError> {
    let path = Path::new(path);

    // Canonicalize to resolve .. and symlinks, which also validates existence
    let canonical = path.canonicalize().map_err(|_| {
        AppError::InvalidPath(format!("Invalid or inaccessible path: {}", path.display()))
    })?;

    Ok(canonical)
}

/// Validates a path for write operations. Unlike validate_path, this allows
/// non-existent files (for "Save As") but still validates the parent directory.
fn validate_write_path(path: &str) -> Result<PathBuf, AppError> {
    let path = Path::new(path);

    // canonicalize() below reads links itself, like fsio::write_atomic, so
    // each link on the way must pass the same owner rule as there (the one
    // Linux applies to links in /tmp-like folders).
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        crate::fsio::check_symlink_chain(path).map_err(|e| AppError::InvalidPath(e.to_string()))?;
    }

    // If file exists, canonicalize it
    if path.exists() {
        return validate_path(
            path.to_str()
                .ok_or_else(|| AppError::InvalidPath("Invalid UTF-8 in path".into()))?,
        );
    }

    // For new files, validate the parent directory exists and is accessible
    let parent = path
        .parent()
        .ok_or_else(|| AppError::InvalidPath("No parent directory".into()))?;

    if !parent.exists() {
        return Err(AppError::InvalidPath(format!(
            "Parent directory does not exist: {}",
            parent.display()
        )));
    }

    let canonical_parent = parent.canonicalize().map_err(|_| {
        AppError::InvalidPath(format!(
            "Cannot access parent directory: {}",
            parent.display()
        ))
    })?;

    // Reconstruct the full path with canonical parent + filename
    let filename = path
        .file_name()
        .ok_or_else(|| AppError::InvalidPath("No filename".into()))?;

    Ok(canonical_parent.join(filename))
}

/// Validates a path for Delete **without following a symlink in the final
/// component**. Uses `symlink_metadata` to
/// detect the entry type, then canonicalises only the *parent* directory and
/// re-attaches the original filename, so a symlink entry resolves to the link
/// itself rather than its target. Returns the resolved absolute path and
/// whether the entry is a symlink.
///
/// Canonicalising the full path would move the link's target to the Trash
/// instead of the link the user picked.
fn validate_delete_path(path: &str) -> Result<(PathBuf, bool), AppError> {
    let p = Path::new(path);

    // symlink_metadata() does not follow the final component, so the link
    // itself is inspected rather than its target.
    let meta = fs::symlink_metadata(p).map_err(|_| {
        AppError::InvalidPath(format!("Invalid or inaccessible path: {}", p.display()))
    })?;
    let is_symlink = meta.file_type().is_symlink();

    // Canonicalise only the parent directory and re-attach the final
    // component (matches validate_write_path). For a non-symlink this is
    // equivalent to canonicalising the whole path; for a symlink it keeps
    // the link itself as the target of the operation.
    let parent = p
        .parent()
        .ok_or_else(|| AppError::InvalidPath("No parent directory".into()))?;
    let filename = p
        .file_name()
        .ok_or_else(|| AppError::InvalidPath("No filename".into()))?;
    let canonical_parent = parent.canonicalize().map_err(|_| {
        AppError::InvalidPath(format!(
            "Cannot access parent directory: {}",
            parent.display()
        ))
    })?;
    Ok((canonical_parent.join(filename), is_symlink))
}

/// Read a file's contents as UTF-8. Validates the path to prevent directory
/// traversal and rejects files larger than 50 MB to prevent memory exhaustion.
///
/// Opening a file also grants the asset protocol read access to that file only,
/// and records the file's canonical parent directory in `opened_dirs` so preview
/// images in the same directory can be loaded. The asset scope ships empty (see
/// tauri.conf.json) and is widened only here, in [`list_directory`] (one
/// directory, non-recursively), and in [`allow_preview_assets`] (one image file
/// at a time, bounded by containment).
///
/// `async` + `spawn_blocking`: a synchronous `#[tauri::command]` runs on the
/// main thread in Tauri 2, so when a remote session is active the (blocking)
/// ssh round trip would freeze the UI — potentially for minutes on a
/// half-open connection. The frontend already `invoke`s this asynchronously.
#[tauri::command]
pub async fn read_file(
    webview_window: tauri::WebviewWindow,
    app: AppHandle,
    path: String,
    folder_only: Option<bool>,
) -> Result<String, AppError> {
    let label = webview_window.label().to_string();
    crate::windows::spawn_scoped(label.clone(), move || {
        if crate::remote::is_active() {
            return crate::remote::read_file(&path, folder_only.unwrap_or(false));
        }
        // Paths from a document link, terminal output or an agent must be
        // inside this window's folder; paths the user picked are not checked.
        if folder_only.unwrap_or(false) {
            let canon = validate_path(&path)?;
            let folder = crate::windows::registry()
                .get(&label)
                .and_then(|e| e.folder.clone());
            check_in_folder(folder.as_ref(), &canon, &path)?;
        }
        let (contents, safe_path) = read_local_file(&path)?;
        // Grant only the opened file, not the parent directory recursively
        let _ = app.asset_protocol_scope().allow_file(&safe_path);

        // Preview images in the same directory can be loaded.
        remember_opened_dir(&label, &safe_path);

        Ok(contents)
    })
    .await
    .map_err(|e| AppError::Other(format!("read task failed: {e}")))?
}

/// Record the canonical parent directory of a file this window opened or
/// saved in `opened_dirs`: preview images there can load, and pasted or
/// dropped images can be stored there (images.rs).
fn remember_opened_dir(label: &str, file: &Path) {
    if let Some(parent) = file.parent() {
        let mut reg = crate::windows::registry();
        if let Some(entry) = reg.windows.get_mut(label) {
            entry
                .opened_dirs
                .insert(parent.to_string_lossy().to_string());
        }
    }
}

/// Refuse `canon` (a canonical local path) unless it is `folder` or inside
/// it. A window without a folder refuses every path.
fn check_in_folder(
    folder: Option<&crate::windows::FolderId>,
    canon: &Path,
    path: &str,
) -> Result<(), AppError> {
    if folder.is_some_and(|f| f.contains_local(&canon.to_string_lossy())) {
        Ok(())
    } else {
        Err(AppError::InvalidPath(format!(
            "{path} is not inside this window's folder"
        )))
    }
}

/// Validate, size-check and read a local file, returning its text and the
/// canonical path. Split out from [`read_file`] so the read logic is testable
/// without a Tauri `AppHandle`.
fn read_local_file(path: &str) -> Result<(String, PathBuf), AppError> {
    let safe_path = validate_path(path)?;

    let metadata = fs::metadata(&safe_path)?;
    // #47: a directory never opens as a file tab, whatever path led here.
    if metadata.is_dir() {
        return Err(AppError::InvalidPath(format!(
            "Path is a directory: {path}"
        )));
    }
    // Only regular files may back a tab. Character devices, block devices,
    // FIFOs, sockets and procfs entries report `metadata.len() == 0` or a
    // meaningless value, so trusting the stat size would let an unbounded read
    // grow the heap until the process is OOM-killed or block a thread forever.
    if !metadata.is_file() {
        return Err(AppError::InvalidPath(format!("Not a regular file: {path}")));
    }
    if metadata.len() > MAX_FILE_SIZE {
        return Err(AppError::FileTooLarge {
            size_mb: metadata.len() / 1024 / 1024,
            max_mb: MAX_FILE_SIZE / 1024 / 1024,
        });
    }

    // Open with O_NONBLOCK so a FIFO doesn't block waiting for a writer, then
    // fstat the opened fd and require is_file() to guard against TOCTOU races.
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&safe_path)?
    };
    #[cfg(not(unix))]
    let file = fs::File::open(&safe_path)?;

    let file_metadata = file.metadata()?;
    if !file_metadata.is_file() {
        return Err(AppError::InvalidPath(format!("Not a regular file: {path}")));
    }

    // Bound the read independently of `metadata.len()`: the stat value is a
    // TOCTOU snapshot. Reading `MAX_FILE_SIZE + 1` lets us detect a file that
    // grew past the limit between the stat and the read.
    let mut contents = String::new();
    let read = file.take(MAX_FILE_SIZE + 1).read_to_string(&mut contents)? as u64;
    if read > MAX_FILE_SIZE {
        return Err(AppError::FileTooLarge {
            size_mb: read / 1024 / 1024,
            max_mb: MAX_FILE_SIZE / 1024 / 1024,
        });
    }
    Ok((contents, safe_path))
}

/// Append one frontend crash-log entry to `<app log dir>/crash-YYYY-MM-DD.log`.
/// Owned by the backend so the path is always the platform log directory —
/// the old frontend version wrote a *relative* path through `write_file`,
/// which resolved to the process cwd (`/` when launched from Finder) and,
/// during a remote session, to the remote host. Capped at 256 KB per file
/// so a crash loop cannot fill the disk.
#[tauri::command]
pub fn append_crash_log(app_handle: AppHandle, entry: String) -> Result<(), AppError> {
    const MAX_LOG_BYTES: u64 = 256 * 1024;
    let dir = app_handle
        .path()
        .app_log_dir()
        .map_err(|e| AppError::Config(e.to_string()))?;
    crate::fsio::create_private_dir_all(&dir)?;
    let date = chrono_date_utc();
    let path = dir.join(format!("crash-{date}.log"));
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() >= MAX_LOG_BYTES {
            return Ok(());
        }
    }
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&path)?;
    f.write_all(entry.as_bytes())?;
    Ok(())
}

/// `YYYY-MM-DD` in UTC without pulling in a date crate: civil-from-days
/// (Howard Hinnant's algorithm) over the Unix epoch.
fn chrono_date_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Whether `path` points at a directory. Used to route OS drag-and-drop:
/// dropped directories become the sidebar root, files open as tabs.
#[tauri::command]
pub async fn is_directory(webview_window: tauri::WebviewWindow, path: String) -> bool {
    // Off the main thread: on a remote session this is a blocking ssh call.
    crate::windows::spawn_scoped(webview_window.label().to_string(), move || {
        is_directory_impl(&path)
    })
    .await
    .unwrap_or(false)
}

fn is_directory_impl(path: &str) -> bool {
    if crate::remote::is_active() {
        return crate::remote::is_directory(path);
    }
    // Validation here would reject non-existent paths, but this function
    // intentionally returns false for those (not an error), so use direct check
    Path::new(path).is_dir()
}

/// Sent to the webview when a Linux Export PDF dialog is done with: the
/// print finished or failed, or the dialog was cancelled. WebKitGTK sends
/// no `afterprint` for a cancelled dialog.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const PRINT_ENDED_EVENT: &str = "print://ended";

/// Open the platform print dialog for the calling webview (Export PDF). The
/// page's print stylesheet limits the output to the rendered document; the
/// dialog's own PDF destination writes the file (macOS: PDF > Save as PDF,
/// Windows: Save as PDF / Microsoft Print to PDF, Linux: Print to File).
/// Native rather than `window.print()`, which does nothing in WKWebView.
///
/// On Linux the dialog opens after this returns and the webview gets
/// [`PRINT_ENDED_EVENT`] once it is done (printed, failed or cancelled).
///
/// `pdf_path` is the file to suggest (see [`pdf_output_path`]). Only the
/// Linux dialog takes it: GTK's Print to File otherwise offers `output.pdf`
/// in the process's working folder, often `/`. macOS and Windows suggest the
/// page title as the name in a folder they pick themselves.
#[tauri::command]
pub fn print_webview(webview: tauri::Webview, pdf_path: Option<String>) -> Result<(), AppError> {
    #[cfg(target_os = "linux")]
    {
        use tauri::Emitter;
        let path = webview.app_handle().path();
        let fallback = path
            .document_dir()
            .ok()
            .filter(|d| d.is_dir())
            .or_else(|| path.home_dir().ok());
        let target = pdf_output_path(pdf_path.as_deref().unwrap_or(""), fallback.as_deref());
        let uri = target.and_then(|t| tauri::Url::from_file_path(t).ok());
        let ended = webview.clone();
        let notify = move || {
            let label = ended.label().to_string();
            let _ = ended.emit_to(label.as_str(), PRINT_ENDED_EVENT, ());
        };
        webview
            .with_webview(move |platform| linux_print::open_dialog(&platform.inner(), uri, notify))
            .map_err(|e| AppError::Other(format!("Could not open the print dialog: {e}")))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pdf_path;
        webview
            .print()
            .map_err(|e| AppError::Other(format!("Could not open the print dialog: {e}")))
    }
}

/// The PDF file Export PDF suggests. An absolute `suggested` path is kept
/// (with `.pdf` added if it has another extension); anything else counts as
/// a file name only and goes in `fallback_dir`. `None` when there is no
/// name or no folder to put it in, so the dialog keeps its own default.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn pdf_output_path(suggested: &str, fallback_dir: Option<&Path>) -> Option<PathBuf> {
    let suggested = Path::new(suggested.trim());
    let mut out = if suggested.is_absolute() {
        suggested.to_path_buf()
    } else {
        let name = suggested.file_name()?;
        fallback_dir?.join(name)
    };
    let is_pdf = out
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
    if !is_pdf {
        let mut name = out.file_name()?.to_os_string();
        name.push(".pdf");
        out.set_file_name(name);
    }
    Some(out)
}

#[cfg(target_os = "linux")]
mod linux_print {
    use std::cell::Cell;
    use std::rc::Rc;

    use gtk::glib;
    use gtk::prelude::*;
    use webkit2gtk::{PrintOperation, PrintOperationExt, PrintOperationResponse};

    /// Open WebKit's print dialog with Print to File set to `uri` (PDF), as
    /// a child of the webview's window, and return at once. `ended` runs
    /// once when the dialog is cancelled or the print finishes or fails.
    ///
    /// The dialog runs a nested main loop until it closes. It starts from an
    /// idle callback rather than here: this runs inside `with_webview`,
    /// which holds the webview's window-id lock while it calls us, and any
    /// command reply during the nested loop takes that lock again. Running
    /// the dialog here left the app waiting on itself.
    pub fn open_dialog(
        webview: &webkit2gtk::WebView,
        uri: Option<tauri::Url>,
        ended: impl FnOnce() + 'static,
    ) {
        let op = PrintOperation::new(webview);
        if let Some(uri) = uri {
            let settings = gtk::PrintSettings::new();
            settings.set("output-uri", Some(uri.as_str()));
            settings.set("output-file-format", Some("pdf"));
            op.set_print_settings(&settings);
        }
        let parent = webview
            .toplevel()
            .and_then(|w| w.downcast::<gtk::Window>().ok());

        let ended = once(ended);
        let on_finished = ended.clone();
        op.connect_finished(move |_| on_finished());
        let on_failed = ended.clone();
        op.connect_failed(move |_, _| on_failed());
        glib::idle_add_local_once(move || {
            if op.run_dialog(parent.as_ref()) != PrintOperationResponse::Print {
                ended();
            }
        });
    }

    /// `f` behind a guard so only the first of several callers runs it.
    fn once(f: impl FnOnce() + 'static) -> Rc<dyn Fn()> {
        let slot = Cell::new(Some(Box::new(f) as Box<dyn FnOnce()>));
        Rc::new(move || {
            if let Some(f) = slot.take() {
                f();
            }
        })
    }
}

/// Copy plain text to the system clipboard (file name / path menu actions).
#[tauri::command]
pub fn copy_text(text: String) -> Result<(), AppError> {
    set_clipboard_text(&text)
}

/// Copy a file reference to the clipboard so it can be pasted into Finder /
/// other apps as the actual file. macOS only (uses native NSPasteboard API);
/// elsewhere falls back to copying the path as text.
#[tauri::command]
pub fn copy_file(path: String) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        copy_file_macos(&path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        set_clipboard_text(&path)
    }
}

#[cfg(target_os = "macos")]
fn copy_file_macos(path: &str) -> Result<(), AppError> {
    let path_obj = Path::new(path);
    if !path_obj.exists() {
        return Err(AppError::InvalidPath(format!(
            "File does not exist: {}",
            path
        )));
    }

    let status = crate::proc::command("osascript")
        .arg("-e")
        .arg("on run argv")
        .arg("-e")
        .arg("  set the clipboard to (POSIX file (item 1 of argv))")
        .arg("-e")
        .arg("end run")
        .arg(path)
        .status()?;

    if !status.success() {
        return Err(AppError::Other("Failed to copy file to clipboard".into()));
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn set_clipboard_text(text: &str) -> Result<(), AppError> {
    use std::io::Write;
    let mut child = crate::proc::command("pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| AppError::Other("no pbcopy stdin".into()))?
        .write_all(text.as_bytes())?;
    child.wait()?;
    Ok(())
}

/// #130: one long-lived arboard handle. On X11 the owner of a selection has
/// to stay alive to serve it, so the handle is kept for the app's lifetime.
#[cfg(not(target_os = "macos"))]
fn with_clipboard<T>(
    f: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>,
) -> Result<T, AppError> {
    use std::sync::Mutex;
    static CLIP: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);
    let mut g = CLIP.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        *g = Some(
            arboard::Clipboard::new().map_err(|e| AppError::Other(format!("clipboard: {e}")))?,
        );
    }
    let clip = g.as_mut().expect("clipboard set above");
    f(clip).map_err(|e| AppError::Other(format!("clipboard: {e}")))
}

#[cfg(not(target_os = "macos"))]
fn set_clipboard_text(text: &str) -> Result<(), AppError> {
    with_clipboard(|c| c.set_text(text.to_string()))
}

#[cfg(not(target_os = "macos"))]
fn get_clipboard_text() -> Result<String, AppError> {
    match with_clipboard(|c| c.get_text()) {
        Ok(t) => Ok(t),
        // Empty or non-text clipboard: nothing to paste (the terminal then
        // sends ^V for Ctrl+V).
        Err(_) => Ok(String::new()),
    }
}

#[cfg(target_os = "macos")]
fn get_clipboard_text() -> Result<String, AppError> {
    let out = crate::proc::command("pbpaste").output()?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// #130: read the system clipboard's text for a terminal paste ("" if none).
#[tauri::command]
pub async fn read_clipboard_text() -> Result<String, AppError> {
    tauri::async_runtime::spawn_blocking(get_clipboard_text)
        .await
        .map_err(|e| AppError::Other(format!("clipboard task failed: {e}")))?
}

/// Write content to a file. Validates the path and enforces a per-path rate
/// limit (50 ms minimum between writes to the same file) to prevent runaway
/// saves. The replace is atomic (see fsio.rs).
#[tauri::command]
pub async fn write_file(
    webview_window: tauri::WebviewWindow,
    limiter: State<'_, WriteRateLimiter>,
    path: String,
    content: String,
) -> Result<(), AppError> {
    // Rate-limit check is cheap and stays on the calling thread; the blocking
    // write (local atomic replace, or a remote ssh round trip) goes to the
    // blocking pool so a remote save can't freeze the main thread.
    limiter.check(Path::new(&path))?;
    let label = webview_window.label().to_string();
    crate::windows::spawn_scoped(label.clone(), move || {
        write_file_impl(&path, &content)?;
        // A document saved to a new folder (Save As) can take pasted images.
        if !crate::remote::is_active() {
            if let Ok(saved) = validate_path(&path) {
                remember_opened_dir(&label, &saved);
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| AppError::Other(format!("write task failed: {e}")))?
}

fn write_file_impl(path: &str, content: &str) -> Result<(), AppError> {
    if crate::remote::is_active() {
        return crate::remote::write_file(path, content);
    }
    // validate_write_path already requires the parent directory to exist (it
    // errors otherwise), so no create_dir_all is needed here.
    let safe_path = validate_write_path(path)?;
    // #47: never "save" over a directory (a folder that ended up in a tab).
    if safe_path.is_dir() {
        return Err(AppError::InvalidPath(format!(
            "Path is a directory: {path}"
        )));
    }

    // Temp file + fsync + rename: a crash mid-save never truncates the file.
    Ok(crate::fsio::write_atomic(&safe_path, content.as_bytes())?)
}

/// What [`delete_path`] did: moved to the OS trash, or (remote, which has no
/// trash) deleted for good. The frontend says which in its confirm (#121).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteOutcome {
    Trashed,
    Deleted,
}

/// #121: only something strictly inside this window's own folder can be
/// deleted: never the folder itself, never anything outside it, and never
/// from a window with no folder.
pub(crate) fn check_deletable(
    folder: Option<&crate::windows::FolderId>,
    path: &str,
) -> Result<(), String> {
    let Some(f) = folder else {
        return Err("This window has no folder open".into());
    };
    if !f.contains_local(path) {
        return Err(format!("{path} is not inside this window's folder"));
    }
    // Inside both ways = the same folder.
    let as_root = crate::windows::FolderId::Local {
        path: path.to_string(),
    };
    let crate::windows::FolderId::Local { path: root } = f else {
        return Err("This window's folder is remote".into());
    };
    if as_root.contains_local(root) {
        return Err("Can't delete the open folder itself".into());
    }
    Ok(())
}

/// Delete a file or folder from the explorer (#121), after the frontend's
/// confirm. Local: moved to the OS trash (macOS Trash, Windows Recycle Bin,
/// freedesktop trash); if the trash fails the file is left alone, never
/// removed for good. Remote: no trash over SSH, so files only, removed for
/// good (the confirm says so).
#[tauri::command]
pub async fn delete_path(
    webview_window: tauri::WebviewWindow,
    path: String,
) -> Result<DeleteOutcome, AppError> {
    let label = webview_window.label().to_string();
    crate::windows::spawn_scoped(label.clone(), move || {
        if crate::remote::is_active() {
            return crate::remote::delete_file(&path).map(|()| DeleteOutcome::Deleted);
        }
        // Resolve the path *without* following a final symlink, so deleting
        // a symlink entry moves the link itself, not what it points at. The
        // folder check runs on this path, so a link whose own location is
        // outside the window folder is refused.
        let (canon, _is_symlink) = validate_delete_path(&path)?;
        let canon_s = canon.to_string_lossy().to_string();
        let folder = crate::windows::registry()
            .get(&label)
            .and_then(|e| e.folder.clone());
        check_deletable(folder.as_ref(), &canon_s).map_err(AppError::InvalidPath)?;
        trash::delete(&canon)
            .map_err(|e| AppError::Other(format!("Couldn't move {path} to the trash: {e}")))?;
        Ok(DeleteOutcome::Trashed)
    })
    .await
    .map_err(|e| AppError::Other(format!("delete task failed: {e}")))?
}

/// A single new file or folder name typed in the explorer: not empty, not
/// `.`/`..`, no path separators or control characters, and nothing Windows
/// can't store (so a repo stays checkout-able everywhere).
pub(crate) fn valid_entry_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("A name is required".into());
    }
    if name == "." || name == ".." {
        return Err(format!("“{name}” is not a valid name"));
    }
    if let Some(c) = name.chars().find(|c| {
        c.is_control() || matches!(c, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*')
    }) {
        return Err(format!("A name can't contain “{}”", c.escape_default()));
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Err("A name can't end with a space or a dot".into());
    }
    Ok(())
}

/// Local half of [`create_entry`]: `parent` must be this window's folder or
/// inside it; the new item is created exclusively (an existing name is an
/// error, never overwritten). Returns the new item's path.
pub(crate) fn create_entry_local(
    folder: Option<&crate::windows::FolderId>,
    parent: &str,
    name: &str,
    is_dir: bool,
) -> Result<String, AppError> {
    valid_entry_name(name).map_err(AppError::InvalidPath)?;
    let canon = validate_path(parent)?;
    if !canon.is_dir() {
        return Err(AppError::InvalidPath(format!("Not a folder: {parent}")));
    }
    let Some(f) = folder else {
        return Err(AppError::InvalidPath(
            "This window has no folder open".into(),
        ));
    };
    if !f.contains_local(&canon.to_string_lossy()) {
        return Err(AppError::InvalidPath(format!(
            "{parent} is not inside this window's folder"
        )));
    }
    let target = Path::new(parent).join(name);
    let made = if is_dir {
        fs::create_dir(&target)
    } else {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map(|_| ())
    };
    match made {
        Ok(()) => Ok(target.to_string_lossy().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(AppError::Other(format!("“{name}” already exists")))
        }
        Err(e) => Err(AppError::Other(format!("Couldn't create “{name}”: {e}"))),
    }
}

/// Explorer → New File / New Folder: create `name` inside `parent` (local or
/// on the remote host). Never replaces an existing item.
#[tauri::command]
pub async fn create_entry(
    webview_window: tauri::WebviewWindow,
    parent: String,
    name: String,
    is_dir: bool,
) -> Result<String, AppError> {
    let label = webview_window.label().to_string();
    crate::windows::spawn_scoped(label.clone(), move || {
        if crate::remote::is_active() {
            return crate::remote::create_entry(&parent, &name, is_dir);
        }
        let folder = crate::windows::registry()
            .get(&label)
            .and_then(|e| e.folder.clone());
        create_entry_local(folder.as_ref(), &parent, &name, is_dir)
    })
    .await
    .map_err(|e| AppError::Other(format!("create task failed: {e}")))?
}

/// `file://` URI for a local absolute path (percent-encoding everything but
/// unreserved characters and `/`), for the freedesktop FileManager1 call.
#[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
pub(crate) fn file_uri(path: &str) -> String {
    let mut out = String::from("file://");
    for b in path.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Explorer → Reveal in Finder / File Explorer / file manager: show the item
/// selected in the OS file manager. Local folders only.
#[tauri::command]
pub async fn reveal_path(
    webview_window: tauri::WebviewWindow,
    path: String,
) -> Result<(), AppError> {
    let label = webview_window.label().to_string();
    crate::windows::spawn_scoped(label.clone(), move || {
        if crate::remote::is_active() {
            return Err(AppError::Other(
                "Reveal isn't available for a remote folder".into(),
            ));
        }
        let canon = validate_path(&path)?;
        let folder = crate::windows::registry()
            .get(&label)
            .and_then(|e| e.folder.clone());
        if !folder.is_some_and(|f| f.contains_local(&canon.to_string_lossy())) {
            return Err(AppError::InvalidPath(format!(
                "{path} is not inside this window's folder"
            )));
        }
        reveal_impl(&canon)
    })
    .await
    .map_err(|e| AppError::Other(format!("reveal task failed: {e}")))?
}

fn reveal_impl(path: &Path) -> Result<(), AppError> {
    let quiet = |c: &mut std::process::Command| {
        c.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
    };
    #[cfg(target_os = "macos")]
    {
        let mut c = crate::proc::command("open");
        c.arg("-R").arg(path);
        quiet(&mut c);
        let st = c.status()?;
        if !st.success() {
            return Err(AppError::Other("Finder couldn't show the item".into()));
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        // explorer.exe exits 1 even on success; don't read its status.
        // canonicalize() adds \\?\, which explorer doesn't understand.
        let s = path.to_string_lossy();
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
        let mut c = crate::proc::command("explorer.exe");
        c.arg(format!("/select,{s}"));
        quiet(&mut c);
        let mut child = c.spawn()?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        // freedesktop FileManager1.ShowItems selects the item (Nautilus,
        // Dolphin, Nemo, Thunar…); without it, open the containing folder.
        let uri = file_uri(&path.to_string_lossy());
        let mut c = crate::proc::command("dbus-send");
        c.args([
            "--session",
            "--print-reply",
            "--reply-timeout=3000",
            "--dest=org.freedesktop.FileManager1",
            "--type=method_call",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1.ShowItems",
        ])
        .arg(format!("array:string:{uri}"))
        .arg("string:");
        quiet(&mut c);
        if c.status().map(|s| s.success()).unwrap_or(false) {
            return Ok(());
        }
        let dir = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        let mut c = crate::proc::command("xdg-open");
        c.arg(dir);
        quiet(&mut c);
        let mut child = c.spawn()?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

/// List the contents of a directory. Returns entries sorted with directories
/// first, then files, alphabetical within each group. Skips hidden files
/// (dot-prefixed) unless `include_hidden` is true. Detects circular symlinks.
#[tauri::command]
pub async fn list_directory(
    webview_window: tauri::WebviewWindow,
    app: AppHandle,
    path: String,
    include_hidden: Option<bool>,
) -> Result<Vec<FileEntry>, AppError> {
    let include_hidden = include_hidden.unwrap_or(false);
    // Off the main thread: on a remote session this is a blocking ssh call.
    crate::windows::spawn_scoped(webview_window.label().to_string(), move || {
        if crate::remote::is_active() {
            return crate::remote::list_directory(&path, include_hidden);
        }
        let safe_path = validate_path(&path)?;
        let entries = list_directory_impl(&path, include_hidden)?;
        // Grant the asset protocol read access to the browsed directory,
        // non-recursively, so preview images that live directly in it
        // load. Skip the grant for the filesystem root, `/Users`,
        // `/home` and the home directory; such a wide grant is not useful
        // for previews.
        #[cfg(unix)]
        let home = std::env::var_os("HOME").and_then(|h| fs::canonicalize(h).ok());
        #[cfg(windows)]
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .and_then(|h| fs::canonicalize(h).ok());
        #[cfg(not(any(unix, windows)))]
        let home: Option<PathBuf> = None;

        if !is_too_shallow_for_asset_grant(&safe_path, home.as_deref()) {
            let _ = app
                .asset_protocol_scope()
                .allow_directory(&safe_path, false);
        }
        Ok(entries)
    })
    .await
    .map_err(|e| AppError::Other(format!("list task failed: {e}")))?
}

/// List a local directory's entries. Split out from [`list_directory`] so the
/// listing logic is testable without a Tauri `AppHandle`.
fn list_directory_impl(path: &str, include_hidden: bool) -> Result<Vec<FileEntry>, AppError> {
    let safe_path = validate_path(path)?;

    if !safe_path.is_dir() {
        return Err(AppError::InvalidPath(format!(
            "Path is not a directory: {}",
            safe_path.display()
        )));
    }

    let mut entries = Vec::new();
    let read_dir = fs::read_dir(&safe_path)?;
    // Entry paths keep the caller's spelling of the directory (e.g. /tmp/x on
    // macOS, where /tmp → /private/tmp), not the canonical one: tabs, git
    // badges and reveal-on-switch compare against the path the user opened.
    let base = Path::new(path.trim_end_matches(['/', '\\']));
    let base = if base.as_os_str().is_empty() {
        Path::new(path)
    } else {
        base
    };

    for entry in read_dir {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();

        if !include_hidden && name.starts_with('.') {
            continue;
        }

        // file_type() uses readdir's d_type when available (no extra stat on
        // macOS), unlike metadata() which always stats. We only need is_dir.
        // Fall back to metadata() if the type is unknown (e.g. some FUSE FSes).
        let ft = entry.file_type();
        let is_symlink = matches!(ft, Ok(ref t) if t.is_symlink());
        let (is_dir, symlink_target) = match ft {
            Ok(ref t) if !t.is_symlink() => (t.is_dir(), None),
            // Symlink: follow via canonicalize to detect circular links and to
            // learn the resolved target type for display. The resolved path is
            // never the path any action is taken on (see delete_path): Delete
            // on a symlink acts on the link itself.
            _ => match entry.path().canonicalize() {
                Ok(real) => {
                    // Skip entries that point back to a parent of the listing
                    // directory (circular symlink protection)
                    if safe_path.starts_with(&real) {
                        continue;
                    }
                    let dir = real.is_dir();
                    let target = if is_symlink {
                        Some(real.to_string_lossy().into_owned())
                    } else {
                        None
                    };
                    (dir, target)
                }
                // Broken symlink — treat as file, target is the raw link read
                // (best-effort, display-only).
                Err(_) => {
                    let target = if is_symlink {
                        fs::read_link(entry.path())
                            .ok()
                            .map(|p| p.to_string_lossy().into_owned())
                    } else {
                        None
                    };
                    (false, target)
                }
            },
        };

        entries.push(FileEntry {
            path: base.join(&name).to_string_lossy().into_owned(),
            name,
            is_dir,
            is_symlink,
            symlink_target,
        });
    }

    // Sort: directories first, then files, alphabetical within each group
    entries.sort_by(|a, b| match (a.is_dir, b.is_dir) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    });

    Ok(entries)
}

/// Load this window's view of the configuration: shared preferences plus
/// its own session (open files, folder). See session.rs.
#[tauri::command]
pub fn load_config(
    webview_window: tauri::WebviewWindow,
    store: State<'_, crate::session::ConfigStore>,
) -> Result<AppConfig, AppError> {
    Ok(store.load_for(webview_window.label()))
}

/// The saved tabs of local folder `dir` (opened from Recent folders or
/// Open Folder in an empty window), or `None` when it has none.
#[tauri::command]
pub fn folder_session(
    dir: String,
    store: State<'_, crate::session::ConfigStore>,
) -> Option<crate::session::FolderTabs> {
    let folder = crate::windows::local_folder_id(&dir).ok()?;
    store.folder_tabs(&folder)
}

/// Put a folder at the front of the recent folders (see
/// [`ConfigStore::remember_recent`]); returns the new list.
#[tauri::command]
pub fn remember_recent_folder(
    store: State<'_, crate::session::ConfigStore>,
    entry: String,
    drop: Vec<String>,
) -> Vec<String> {
    store.remember_recent(&entry, &drop)
}

/// Save this window's configuration (debounced by the frontend). The core
/// merges it: only preferences this window changed are written, and its
/// session goes to its own section.
#[tauri::command]
pub fn save_config(
    app: AppHandle,
    webview_window: tauri::WebviewWindow,
    store: State<'_, crate::session::ConfigStore>,
    config: AppConfig,
) -> Result<(), AppError> {
    let label = webview_window.label();
    let folder = crate::windows::registry()
        .get(label)
        .and_then(|w| w.folder.clone().map(|f| (f, w.display.clone())));
    let saved = store
        .save_from(label, &config, folder)
        .map_err(AppError::Config);
    // Editor context sharing is off after this save (in any window): drop
    // the cached text of every window and every context dir on disk, not
    // only the folders this window wrote.
    if !store.pref_bool("agent_context_enabled", true) {
        if let Some(mcp) = app.try_state::<std::sync::Arc<crate::mcp::McpState>>() {
            mcp.disable_all();
        }
        crate::context::remove_all_context_dirs();
    }
    saved
}

/// Returns and clears any file paths received via macOS "Open With" or CLI args
/// before the frontend was ready.
#[tauri::command]
pub fn get_pending_files(
    state: State<'_, PendingFiles>,
    webview_window: tauri::WebviewWindow,
) -> Vec<String> {
    state.take_startup(webview_window.label())
}

/// Terminates the application. The frontend calls this only after the
/// unsaved-changes guard has run, so it is safe to exit immediately.
#[tauri::command]
pub fn quit(app_handle: AppHandle, webview_window: tauri::WebviewWindow) -> Result<(), String> {
    // Only the window that owns the quit flow, after it resolved every
    // window's unsaved work, may end the process (#88).
    if !crate::lifecycle::quit_gate().exit(webview_window.label()) {
        return Err("no quit in progress for this window".into());
    }
    crate::windows::set_quitting();
    if let Ok(config) = crate::config::config_path(&app_handle) {
        crate::session::hold_quit_lock(&config);
    }
    #[cfg(target_os = "linux")]
    for (paths, new_window) in crate::lifecycle::take_deferred_launches() {
        let _ = crate::proc::spawn_self_after_exit(&paths, new_window);
    }
    // The session is on disk before any window closes: a launch right
    // after the windows disappear reads this quit's tabs. The flush at
    // exit then has nothing new to write.
    if let Some(store) = app_handle.try_state::<crate::session::ConfigStore>() {
        let _ = store.flush();
    }
    crate::mcp::shutdown(); // remove the MCP socket file
    app_handle.exit(0);
    Ok(())
}

/// Stores the HTML served by the `htmlpreview://` protocol. The frontend pushes
/// the current document here before pointing the (script-enabled) preview
/// iframe at the protocol, so live edits are reflected on each render.
#[tauri::command]
pub fn set_html_preview(state: State<'_, crate::HtmlPreview>, html: String) {
    if let Ok(mut guard) = state.html.lock() {
        *guard = html;
    }
}

/// Syncs the "Allow JavaScript in HTML Preview" menu checkmark. Called when the
/// toggle is flipped from the preview's floating button so the menu reflects it.
#[tauri::command]
pub fn set_html_js_checked(state: State<'_, crate::HtmlJsMenuItem>, checked: bool) {
    let _ = state.0.set_checked(checked);
}

/// Pops up the native app menu at a window-relative point (Windows/Linux
/// toolbar icon). Coordinates are logical pixels from the window's top-left
/// (typically the brand button's bottom-left from getBoundingClientRect).
/// Cursor-based `popup_menu` is unreliable on Wayland (Omarchy/Hyprland):
/// GDK often cannot read the pointer, so the menu lands at (0,0) or centered.
/// On macOS the same menu is the system menu bar, so this command is unused.
///
/// Re-entrant calls are ignored: muda holds a `RefCell` borrow for the whole
/// popup lifetime (see [`APP_MENU_POPUP_OPEN`]), so a second invoke while the
/// menu is open would panic the process.
#[tauri::command]
pub fn show_app_menu(
    window: WebviewWindow,
    menu: State<'_, AppMenuHandle>,
    x: f64,
    y: f64,
) -> Result<(), AppError> {
    if APP_MENU_POPUP_OPEN.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    let result = window
        .popup_menu_at(&menu.0, tauri::LogicalPosition::new(x, y))
        .map_err(|e| AppError::Other(e.to_string()));
    APP_MENU_POPUP_OPEN.store(false, Ordering::Release);
    result
}

/// Validate a URL for [`open_external`]: only http(s) with a host, or mailto.
/// Returns the normalized URL string handed to the platform opener.
pub(crate) fn validate_external_url(raw: &str) -> Result<String, AppError> {
    let url = tauri::Url::parse(raw.trim())
        .map_err(|_| AppError::Other(format!("Invalid URL: {raw}")))?;
    let ok = match url.scheme() {
        "http" | "https" => url.host_str().is_some_and(|h| !h.is_empty()),
        "mailto" => true,
        _ => false,
    };
    if !ok {
        return Err(AppError::Other(format!("Refusing to open URL: {raw}")));
    }
    // Url serializes percent-encoded, so no whitespace/control chars remain;
    // it always starts with the scheme, so it can't be read as a CLI flag.
    Ok(url.into())
}

/// Open an http(s)/mailto link from the preview in the user's default
/// browser / mail client. The URL is passed as a single argv entry to the
/// platform opener, never through a shell string.
#[tauri::command]
pub fn open_external(url: String) -> Result<(), AppError> {
    let url = validate_external_url(&url)?;
    #[cfg(target_os = "macos")]
    let mut cmd = crate::proc::command("open");
    #[cfg(target_os = "windows")]
    let mut cmd = {
        // url.dll's FileProtocolHandler = ShellExecute on the URL, with no
        // cmd.exe parsing (cmd /c start would interpret & and ^).
        let mut c = crate::proc::command("rundll32.exe");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = crate::proc::command("xdg-open");
    let mut child = cmd
        .arg(&url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    // Reap the opener off the main thread (xdg-open can linger).
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// File extensions the preview may load as images (lowercase, no dot).
pub(crate) const PREVIEW_IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "avif", "bmp", "ico",
];

/// Most paths one [`allow_preview_assets`] call may grant. A document with
/// more distinct images than this is resolved over several renders.
const MAX_PREVIEW_ASSETS_PER_CALL: usize = 512;

/// True when `path` ends in one of [`PREVIEW_IMAGE_EXTS`] (case-insensitive).
pub(crate) fn has_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let e = e.to_ascii_lowercase();
            PREVIEW_IMAGE_EXTS.contains(&e.as_str())
        })
        .unwrap_or(false)
}

/// Canonicalize a frontend-supplied base directory for preview-image
/// containment checks. Returns `None` when the input is not an absolute,
/// existing directory, or when it's too shallow (filesystem root or home).
fn canonical_dir(path: &str, home: Option<&Path>) -> Option<PathBuf> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return None;
    }
    let canon = fs::canonicalize(p).ok()?;
    if !canon.is_dir() {
        return None;
    }
    // Refuse too-shallow directories
    if is_too_shallow_for_asset_grant(&canon, home) {
        return None;
    }
    Some(canon)
}

/// Validate a base directory for preview-image grants. Returns `Some` only when
/// the directory is absolute, existing, not too shallow (not `/` or home), and
/// is either inside the window folder or equal to one of the opened directories.
fn validated_base_dir(
    base: &str,
    folder: Option<&crate::windows::FolderId>,
    opened_dirs: &HashSet<String>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let canon = canonical_dir(base, home)?;
    // base_dir must be inside the window folder or equal to an opened dir
    let in_folder = folder
        .as_ref()
        .is_some_and(|f| f.contains_local(&canon.to_string_lossy()));
    let is_opened_dir = opened_dirs.iter().any(|od| {
        if let Ok(od_canon) = fs::canonicalize(od) {
            od_canon == canon
        } else {
            false
        }
    });
    if in_folder || is_opened_dir {
        Some(canon)
    } else {
        None
    }
}

/// Decide whether a preview image path should be granted to the asset protocol.
/// Returns `true` if the canonical image path is inside the window folder, or
/// sits directly in the directory of a file opened with `read_file` (an
/// `opened_dirs` entry that [`is_too_shallow_for_asset_grant`] accepts) or in
/// the validated base directory.
///
/// Outside the window folder the match is same-directory, not recursive:
/// `read_file` records the parent of every file it reads, so opening
/// `~/proj/src/main.rs` lets images in `~/proj/src` load, but not images in
/// folders below it. A base directory is validated by being inside the folder
/// (already covered by the first check) or equal to an opened directory, so
/// the same rule applies to it.
fn preview_image_allowed(
    canonical: &Path,
    folder: Option<&crate::windows::FolderId>,
    opened_dirs: &HashSet<String>,
    base_dir: Option<&Path>,
    home: Option<&Path>,
) -> bool {
    let path_str = canonical.to_string_lossy();

    // Check if image is inside the window's root folder
    if let Some(f) = folder {
        if f.contains_local(&path_str) {
            return true;
        }
    }

    // Same directory as a file opened in this window. Entries at root or
    // home depth (/, /Users, /home, the home directory) never count.
    if let Some(image_parent) = canonical.parent() {
        for dir in opened_dirs {
            let Ok(od_canon) = fs::canonicalize(dir) else {
                continue;
            };
            if is_too_shallow_for_asset_grant(&od_canon, home) {
                continue;
            }
            if od_canon == image_parent {
                return true;
            }
        }
    }

    // Directly in the validated base directory.
    if let (Some(base), Some(image_parent)) = (base_dir, canonical.parent()) {
        if image_parent == base {
            return true;
        }
    }

    false
}

/// Skip the automatic asset-protocol grant for the filesystem root,
/// `/Users`, `/home` and the home directory. Listing those paths still
/// works; only the grant is skipped.
fn is_too_shallow_for_asset_grant(path: &Path, home: Option<&Path>) -> bool {
    if !path.is_absolute() {
        return true;
    }
    // Check if path equals home directory
    if let Some(h) = home {
        if path == h {
            return true;
        }
    }
    let depth = path
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .count();
    depth < 2
}

/// Per-call grant logic of [`allow_preview_assets`], with the actual scope grant
/// passed in so it can be tested: validates `base_dir`, checks each path with
/// [`check_preview_image`] and [`preview_image_allowed`], and calls `grant` only
/// for allowed images. Returns one flag per input path.
fn grant_preview_images(
    paths: &[String],
    base_dir: Option<&str>,
    folder: Option<&crate::windows::FolderId>,
    opened_dirs: &HashSet<String>,
    home: Option<&Path>,
    mut grant: impl FnMut(&Path) -> bool,
) -> Vec<bool> {
    // An opened directory lets images directly in it load, so one that is the
    // filesystem root, `/Users`, `/home` or the home directory (a file opened
    // straight from there records its parent) would cover far too much. The
    // same guard `list_directory` applies to its grant is applied here.
    let opened_dirs: HashSet<String> = opened_dirs
        .iter()
        .filter(|d| {
            fs::canonicalize(d)
                .map(|canon| !is_too_shallow_for_asset_grant(&canon, home))
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    let opened_dirs = &opened_dirs;
    let base_dir_validated =
        base_dir.and_then(|bd| validated_base_dir(bd, folder, opened_dirs, home));
    paths
        .iter()
        .map(|p| {
            let canonical = match check_preview_image(p) {
                Ok(c) => c,
                Err(_) => return false,
            };
            if !preview_image_allowed(
                &canonical,
                folder,
                opened_dirs,
                base_dir_validated.as_deref(),
                home,
            ) {
                return false;
            }
            grant(&canonical)
        })
        .collect()
}

/// Validate one preview image path: absolute, resolves (symlinks included)
/// to a regular file, and the RESOLVED path has an image extension. Checking
/// the canonical path means `logo.png -> ~/.ssh/id_rsa` is refused.
fn check_preview_image(path: &str) -> Result<PathBuf, AppError> {
    let p = Path::new(path);
    if path.is_empty() || !p.is_absolute() {
        return Err(AppError::InvalidPath(format!(
            "Not an absolute path: {path}"
        )));
    }
    let canonical = fs::canonicalize(p)
        .map_err(|_| AppError::InvalidPath(format!("Invalid or inaccessible path: {path}")))?;
    let meta = fs::metadata(&canonical)?;
    if !meta.is_file() {
        return Err(AppError::InvalidPath(format!("Not a regular file: {path}")));
    }
    if !has_image_extension(&canonical) {
        return Err(AppError::InvalidPath(format!("Not an image file: {path}")));
    }
    Ok(canonical)
}

/// Grant the asset protocol read access to individual preview images.
///
/// The asset scope ships empty and read_file / list_directory only grant the
/// opened file's directory or the browsed folder. A file opened on its own
/// that references `../img/x.png` would otherwise show a broken image. Each
/// path must pass [`check_preview_image`] and be within the window's folder
/// or one of the directories of files actually opened via read_file; only
/// that exact file is allowed — never its directory. Returns one flag per
/// input path (true = allowed).
#[tauri::command]
pub async fn allow_preview_assets(
    webview_window: tauri::WebviewWindow,
    app: AppHandle,
    paths: Vec<String>,
    base_dir: Option<String>,
) -> Result<Vec<bool>, AppError> {
    if paths.len() > MAX_PREVIEW_ASSETS_PER_CALL {
        return Err(AppError::Other(format!(
            "Too many preview assets in one call (max {MAX_PREVIEW_ASSETS_PER_CALL})"
        )));
    }
    let label = webview_window.label().to_string();
    tauri::async_runtime::spawn_blocking(move || {
        let scope = app.asset_protocol_scope();
        let reg = crate::windows::registry();
        let entry = reg.windows.get(&label);
        let folder = entry.and_then(|w| w.folder.clone());
        let opened_dirs_set = entry.map(|w| &w.opened_dirs).cloned().unwrap_or_default();

        // Get home directory for validation
        #[cfg(unix)]
        let home = std::env::var_os("HOME").and_then(|h| fs::canonicalize(h).ok());
        #[cfg(windows)]
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .and_then(|h| fs::canonicalize(h).ok());
        #[cfg(not(any(unix, windows)))]
        let home: Option<PathBuf> = None;

        drop(reg);

        Ok(grant_preview_images(
            &paths,
            base_dir.as_deref(),
            folder.as_ref(),
            &opened_dirs_set,
            home.as_deref(),
            |canonical| scope.allow_file(canonical).is_ok(),
        ))
    })
    .await
    .map_err(|e| AppError::Other(format!("allow task failed: {e}")))?
}

/// Read one image of a remote document over SSH, as raw bytes (the frontend
/// receives an `ArrayBuffer`). `host` must be the active session's host, so
/// a tab opened on another machine never reads a same-named path here.
/// Image extensions only, capped at [`crate::remote::MAX_REMOTE_IMAGE_BYTES`].
#[tauri::command]
pub async fn remote_read_image(
    webview_window: tauri::WebviewWindow,
    host: String,
    path: String,
) -> Result<tauri::ipc::Response, AppError> {
    crate::windows::spawn_scoped(webview_window.label().to_string(), move || {
        let session = crate::remote::current_session()
            .ok_or_else(|| AppError::Other("no remote session".into()))?;
        if session.host != host {
            return Err(AppError::Other(format!(
                "Image belongs to {host}, but the active session is {}",
                session.host
            )));
        }
        crate::remote::read_image(&path).map(tauri::ipc::Response::new)
    })
    .await
    .map_err(|e| AppError::Other(format!("read task failed: {e}")))?
}

/// Signal that the frontend has painted and the window can be shown (#214).
/// Called once during app initialization, after the DOM is built.
#[tauri::command]
pub fn window_ready(app: tauri::AppHandle, webview_window: tauri::WebviewWindow) {
    // The 3s safety timeout may already have shown this window; calling
    // show() again can raise it over a window that has since been focused.
    crate::windows::show_if_hidden(&webview_window);
    // Focus if create_window requested it (set_focus on a hidden window is lost).
    // Record it in the registry here: some hosts never emit Focused(true)
    // for a window that was created hidden, and routing uses registry.focused()
    // as the caller when a path is forwarded to an already-running process.
    let label = webview_window.label();
    if crate::windows::registry().take_focus_intent(label) {
        let _ = webview_window.set_focus();
        crate::windows::registry().mark_focused(label);
    }
    // #214: Capture initial geometry now that the window is visible. Hidden
    // windows may not fire Moved/Resized events, so we must record geometry
    // explicitly after show() to ensure it's saved for the next launch.
    crate::note_geometry_public(&app, label);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)] // Unix-style absolute paths
    #[test]
    fn pdf_output_path_keeps_an_absolute_path_next_to_the_document() {
        assert_eq!(
            pdf_output_path(
                "/home/me/notes/long.pdf",
                Some(Path::new("/home/me/Documents"))
            ),
            Some(PathBuf::from("/home/me/notes/long.pdf"))
        );
        // Spaces and non-ASCII names stay as they are; the URI escapes them.
        assert_eq!(
            pdf_output_path("/tmp/my notes/résumé.pdf", None),
            Some(PathBuf::from("/tmp/my notes/résumé.pdf"))
        );
    }

    #[cfg(unix)] // Unix-style absolute paths
    #[test]
    fn pdf_output_path_puts_a_bare_name_in_the_fallback_folder() {
        assert_eq!(
            pdf_output_path("Untitled.pdf", Some(Path::new("/home/me/Documents"))),
            Some(PathBuf::from("/home/me/Documents/Untitled.pdf"))
        );
        // A relative path only contributes its file name.
        assert_eq!(
            pdf_output_path("sub/dir/long.pdf", Some(Path::new("/home/me"))),
            Some(PathBuf::from("/home/me/long.pdf"))
        );
        assert_eq!(pdf_output_path("Untitled.pdf", None), None);
        assert_eq!(pdf_output_path("", Some(Path::new("/home/me"))), None);
        assert_eq!(pdf_output_path("   ", Some(Path::new("/home/me"))), None);
    }

    #[cfg(unix)] // Unix-style absolute paths
    #[test]
    fn pdf_output_path_ends_in_pdf() {
        assert_eq!(
            pdf_output_path("/d/v1.2 notes", None),
            Some(PathBuf::from("/d/v1.2 notes.pdf"))
        );
        assert_eq!(
            pdf_output_path("/d/a.PDF", None),
            Some(PathBuf::from("/d/a.PDF"))
        );
        assert_eq!(
            pdf_output_path("report", Some(Path::new("/h"))),
            Some(PathBuf::from("/h/report.pdf"))
        );
    }

    #[cfg(unix)] // Unix-style absolute paths
    #[test]
    fn pdf_output_uri_escapes_the_path() {
        let path = pdf_output_path("/tmp/my notes/a#b.pdf", None).unwrap();
        let uri = tauri::Url::from_file_path(path).unwrap();
        assert_eq!(uri.as_str(), "file:///tmp/my%20notes/a%23b.pdf");
    }

    #[test]
    fn has_image_extension_accepts_only_image_types() {
        for ok in [
            "/a/x.png",
            "/a/x.JPG",
            "/a/x.jpeg",
            "/a/x.gif",
            "/a/x.webp",
            "/a/x.svg",
            "/a/x.avif",
            "/a/x.bmp",
            "/a/x.ico",
        ] {
            assert!(has_image_extension(Path::new(ok)), "{ok}");
        }
        for bad in [
            "/a/x.md",
            "/a/x",
            "/a/.png",
            "/a/id_rsa",
            "/a/x.png.txt",
            "/a/x.html",
        ] {
            assert!(!has_image_extension(Path::new(bad)), "{bad}");
        }
    }

    #[test]
    fn check_preview_image_requires_absolute_existing_image_file() {
        let dir = std::env::temp_dir().join("sparkdown_test_preview_image");
        let img_dir = dir.join("img");
        let doc_dir = dir.join("docs");
        fs::create_dir_all(&img_dir).unwrap();
        fs::create_dir_all(&doc_dir).unwrap();
        let img = img_dir.join("x.png");
        fs::write(&img, b"\x89PNG").unwrap();
        let txt = img_dir.join("notes.txt");
        fs::write(&txt, "secret").unwrap();

        // `docs/../img/x.png` canonicalizes to the image itself.
        let via_parent = format!("{}/../img/x.png", doc_dir.display());
        let got = check_preview_image(&via_parent).unwrap();
        assert_eq!(got, fs::canonicalize(&img).unwrap());

        assert!(check_preview_image("img/x.png").is_err(), "relative path");
        assert!(check_preview_image("").is_err());
        assert!(
            check_preview_image(txt.to_str().unwrap()).is_err(),
            "non-image"
        );
        assert!(
            check_preview_image(img_dir.join("missing.png").to_str().unwrap()).is_err(),
            "missing"
        );
        // A directory named like an image is not a regular file.
        let dir_png = img_dir.join("folder.png");
        fs::create_dir_all(&dir_png).unwrap();
        assert!(
            check_preview_image(dir_png.to_str().unwrap()).is_err(),
            "directory"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn check_preview_image_refuses_image_named_symlink_to_non_image() {
        let dir = std::env::temp_dir().join("sparkdown_test_preview_symlink");
        fs::create_dir_all(&dir).unwrap();
        let secret = dir.join("id_rsa");
        fs::write(&secret, "key").unwrap();
        let link = dir.join("logo.png");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        assert!(check_preview_image(link.to_str().unwrap()).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_external_url_allows_only_http_https_mailto() {
        assert_eq!(
            validate_external_url("https://example.com/a?b=1").unwrap(),
            "https://example.com/a?b=1"
        );
        assert!(validate_external_url("http://example.com").is_ok());
        assert!(validate_external_url("mailto:a@b.c").is_ok());
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "asset://localhost/x",
            "tauri://localhost",
            "-a Calculator",
            "data:text/html,x",
            "https://",
            "not a url",
            "",
        ] {
            assert!(validate_external_url(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn validate_path_rejects_nonexistent() {
        let result = validate_path("/nonexistent/path/abc123.txt");
        assert!(result.is_err());
    }

    #[test]
    fn validate_path_accepts_existing_file() {
        let dir = std::env::temp_dir().join("sparkdown_test_validate");
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("test.txt");
        fs::write(&file, "hello").unwrap();

        let result = validate_path(file.to_str().unwrap());
        assert!(result.is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_path_resolves_dotdot() {
        let dir = std::env::temp_dir().join("sparkdown_test_dotdot");
        let sub = dir.join("sub");
        let _ = fs::create_dir_all(&sub);
        let file = dir.join("target.txt");
        fs::write(&file, "content").unwrap();

        // sub/../target.txt should resolve to dir/target.txt
        let dotdot_path = sub.join("../target.txt");
        let result = validate_path(dotdot_path.to_str().unwrap());
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), file.canonicalize().unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_write_path_allows_new_file() {
        let dir = std::env::temp_dir().join("sparkdown_test_write");
        let _ = fs::create_dir_all(&dir);

        let new_file = dir.join("new_file.md");
        let result = validate_write_path(new_file.to_str().unwrap());
        assert!(result.is_ok());
        // Should have canonical parent + filename
        let canonical = result.unwrap();
        assert_eq!(canonical.file_name().unwrap(), "new_file.md");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_write_path_rejects_nonexistent_parent() {
        let result = validate_write_path("/nonexistent/parent/file.md");
        assert!(result.is_err());
    }

    #[test]
    fn read_file_reads_normal_small_file() {
        let dir = std::env::temp_dir();
        let path = dir.join("sparkdown-test-small.txt");
        std::fs::write(&path, "normal file content").unwrap();
        let res = read_local_file(&path.to_string_lossy());
        std::fs::remove_file(&path).ok();
        assert!(res.is_ok(), "Expected Ok, got: {:?}", res);
        assert_eq!(res.unwrap().0, "normal file content");
    }

    #[test]
    fn read_file_respects_size_limit() {
        let dir = std::env::temp_dir().join("sparkdown_test_size");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let large = dir.join("large.md");
        let big = vec![b'x'; (MAX_FILE_SIZE + 1) as usize];
        fs::write(&large, &big).unwrap();
        let result = read_local_file(large.to_str().unwrap());
        let _ = fs::remove_dir_all(&dir);
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn read_file_refuses_device_files() {
        use std::os::unix::fs::DirBuilderExt;
        let dir =
            std::env::temp_dir().join(format!("sparkdown_test_device_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();

        let fifo = dir.join("fifo");
        let mkfifo = crate::proc::command("mkfifo").arg(&fifo).status().unwrap();
        if !mkfifo.success() {
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        let result = read_local_file(fifo.to_str().unwrap());
        let _ = fs::remove_dir_all(&dir);
        assert!(result.is_err());
        match result {
            Err(AppError::InvalidPath(msg)) if msg.contains("Not a regular file") => (),
            other => panic!("Expected InvalidPath('Not a regular file'), got: {other:?}"),
        }
    }

    #[test]
    fn read_and_write_refuse_a_directory() {
        // #47: a folder can never be read into, or saved from, a file tab.
        let dir =
            std::env::temp_dir().join(format!("sparkdown_test_dir_tab_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("proj")).unwrap();
        let p = dir.join("proj");
        let ps = p.to_str().unwrap();
        let read = read_local_file(ps);
        let write = write_file_impl(ps, "x");
        let still_dir = p.is_dir();
        let _ = fs::remove_dir_all(&dir);
        let read = read.err().map(|e| e.to_string()).unwrap_or_default();
        let write = write.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(read.contains("is a directory"), "{read}");
        assert!(write.contains("is a directory"), "{write}");
        assert!(still_dir);
    }

    #[test]
    fn folder_check_accepts_only_paths_inside_the_folder() {
        use crate::windows::FolderId;
        let dir = std::env::temp_dir().join(format!("sd-infolder-{}", std::process::id()));
        fs::create_dir_all(dir.join("ws/sub")).unwrap();
        let dir = dir.canonicalize().unwrap();
        let ws = dir.join("ws");
        let folder = FolderId::Local {
            path: ws.to_string_lossy().into_owned(),
        };
        let inside = ws.join("sub/a.md");
        let outside = dir.join("b.md");
        assert!(check_in_folder(Some(&folder), &inside, "a.md").is_ok());
        assert!(check_in_folder(Some(&folder), &ws, "ws").is_ok());
        assert!(check_in_folder(Some(&folder), &outside, "b.md").is_err());
        // A sibling whose name starts with the folder's name is outside.
        assert!(check_in_folder(Some(&folder), &dir.join("ws2/a.md"), "x").is_err());
        // No folder open: nothing passes.
        assert!(check_in_folder(None, &inside, "a.md").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_file_rejects_nonexistent() {
        let result = read_local_file("/nonexistent/file.txt");
        assert!(result.is_err());
    }

    #[test]
    fn is_directory_returns_correct_value() {
        let _session_guard = crate::remote::TEST_SESSION_LOCK.lock().unwrap();
        let dir = std::env::temp_dir();
        assert!(is_directory_impl(dir.to_str().unwrap()));
        assert!(!is_directory_impl("/nonexistent/path"));
    }

    #[test]
    fn list_directory_rejects_file_path() {
        let dir = std::env::temp_dir().join("sparkdown_test_listdir");
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("not_a_dir.txt");
        fs::write(&file, "content").unwrap();

        let result = list_directory_impl(file.to_str().unwrap(), false);
        assert!(result.is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_directory_excludes_hidden_by_default() {
        let dir = std::env::temp_dir().join("sparkdown_test_hidden");
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join(".hidden"), "").unwrap();
        fs::write(dir.join("visible.txt"), "").unwrap();

        let result = list_directory_impl(dir.to_str().unwrap(), false).unwrap();
        assert!(result.iter().any(|e| e.name == "visible.txt"));
        assert!(!result.iter().any(|e| e.name == ".hidden"));

        let result_with_hidden = list_directory_impl(dir.to_str().unwrap(), true).unwrap();
        assert!(result_with_hidden.iter().any(|e| e.name == ".hidden"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// A directory reached through a symlink lists entries in the caller's
    /// spelling (tabs and git badges compare against the opened path).
    #[cfg(unix)]
    #[test]
    fn list_directory_keeps_the_callers_path_spelling() {
        let real = std::env::temp_dir().join(format!("sd_ld_real_{}", std::process::id()));
        let link = std::env::temp_dir().join(format!("sd_ld_link_{}", std::process::id()));
        let _ = fs::remove_dir_all(&real);
        let _ = fs::remove_file(&link);
        fs::create_dir_all(real.join("docs")).unwrap();
        fs::write(real.join("a.md"), "").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let via_link = link.to_str().unwrap();
        let entries = list_directory_impl(via_link, false).unwrap();
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            [format!("{via_link}/docs"), format!("{via_link}/a.md")]
        );
        // A trailing slash does not double up.
        let entries = list_directory_impl(&format!("{via_link}/"), false).unwrap();
        assert_eq!(entries[1].path, format!("{via_link}/a.md"));

        let _ = fs::remove_file(&link);
        let _ = fs::remove_dir_all(&real);
    }

    #[test]
    fn list_directory_sorts_dirs_first() {
        let dir = std::env::temp_dir().join("sparkdown_test_sort");
        let _ = fs::create_dir_all(dir.join("aaa_dir"));
        fs::write(dir.join("bbb_file.txt"), "").unwrap();

        let result = list_directory_impl(dir.to_str().unwrap(), false).unwrap();
        // Find positions of our entries
        let dir_pos = result.iter().position(|e| e.name == "aaa_dir");
        let file_pos = result.iter().position(|e| e.name == "bbb_file.txt");

        if let (Some(dp), Some(fp)) = (dir_pos, file_pos) {
            assert!(dp < fp, "Directories should sort before files");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn utc_date_is_iso_and_plausible() {
        let d = chrono_date_utc();
        assert_eq!(d.len(), 10);
        assert_eq!(&d[4..5], "-");
        assert_eq!(&d[7..8], "-");
        let year: i32 = d[..4].parse().unwrap();
        assert!(year >= 2026);
        let month: u32 = d[5..7].parse().unwrap();
        let day: u32 = d[8..10].parse().unwrap();
        assert!((1..=12).contains(&month));
        assert!((1..=31).contains(&day));
    }

    #[test]
    fn rate_limiter_allows_first_call() {
        let limiter = WriteRateLimiter::default();
        assert!(limiter.check(Path::new("/tmp/a.md")).is_ok());
    }

    #[test]
    fn rate_limiter_blocks_rapid_calls_to_same_path() {
        let limiter = WriteRateLimiter::default();
        assert!(limiter.check(Path::new("/tmp/a.md")).is_ok());
        // Immediate second call to the SAME path should be blocked.
        assert!(limiter.check(Path::new("/tmp/a.md")).is_err());
    }

    #[test]
    fn rate_limiter_allows_a_different_path_immediately() {
        let limiter = WriteRateLimiter::default();
        assert!(limiter.check(Path::new("/tmp/a.md")).is_ok());
        // A rapid save of a DIFFERENT file is not runaway; it must pass (this
        // is the perf-trace/export-then-save case the old global limiter broke).
        assert!(limiter.check(Path::new("/tmp/b.md")).is_ok());
    }

    #[test]
    fn rate_limiter_allows_after_interval() {
        let limiter = WriteRateLimiter::default();
        assert!(limiter.check(Path::new("/tmp/a.md")).is_ok());
        std::thread::sleep(std::time::Duration::from_millis(MIN_WRITE_INTERVAL_MS + 10));
        assert!(limiter.check(Path::new("/tmp/a.md")).is_ok());
    }
}

#[cfg(test)]
mod delete_tests {
    use super::*;
    use crate::windows::FolderId;

    fn local(p: &str) -> FolderId {
        FolderId::Local { path: p.into() }
    }

    #[test]
    fn deletes_only_strictly_inside_the_window_folder() {
        let f = local("/w/proj");
        assert!(check_deletable(Some(&f), "/w/proj/a.md").is_ok());
        assert!(check_deletable(Some(&f), "/w/proj/sub/b.md").is_ok());
        assert!(
            check_deletable(Some(&f), "/w/proj").is_err(),
            "the folder itself"
        );
        assert!(
            check_deletable(Some(&f), "/w/proj/").is_err(),
            "the folder itself"
        );
        assert!(
            check_deletable(Some(&f), "/w/project/x.md").is_err(),
            "a sibling prefix"
        );
        assert!(check_deletable(Some(&f), "/etc/passwd").is_err());
        assert!(
            check_deletable(None, "/w/proj/a.md").is_err(),
            "no folder open"
        );
    }

    #[test]
    fn local_delete_moves_to_the_trash_not_gone_for_good() {
        // The real OS trash, as the explorer uses it; the item is found in the
        // trash (Linux/Windows can list it) and purged so no junk is left.
        let name = format!("sparkdown-trash-test-{}.md", std::process::id());
        let file = std::env::temp_dir().join(&name);
        fs::write(&file, "x").unwrap();
        if let Err(e) = trash::delete(&file) {
            // A runner without a usable trash must not pass silently as
            // "deleted": the file has to still be there.
            assert!(file.exists(), "trash failed ({e}) yet the file is gone");
            return;
        }
        assert!(!file.exists());
        #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
        {
            let items: Vec<_> = trash::os_limited::list()
                .unwrap()
                .into_iter()
                .filter(|i| i.name == name.as_str())
                .collect();
            assert_eq!(items.len(), 1, "the file is in the trash");
            trash::os_limited::purge_all(items).unwrap();
        }
    }

    /// A symlink entry resolves to the link itself, not its target, so
    /// Delete removes the link. The folder check uses the link's own
    /// location.
    #[cfg(unix)]
    #[test]
    fn validate_delete_path_does_not_follow_terminal_symlinks() {
        let tag = format!("sd_delpath_{}", std::process::id());
        let root = std::env::temp_dir().join(&tag);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("notes")).unwrap();
        let real = root.join("keep.md");
        fs::write(&real, "important").unwrap();
        let link = root.join("notes").join("scratch.md");
        std::os::unix::fs::symlink("../keep.md", &link).unwrap();

        let (resolved, is_symlink) = validate_delete_path(link.to_str().unwrap()).unwrap();
        assert!(is_symlink, "the explorer entry is a symlink");
        // The resolved path is the link itself (parent canonicalised,
        // filename re-attached) — NOT the target `keep.md`.
        let canon_notes = root.join("notes").canonicalize().unwrap();
        assert_eq!(resolved, canon_notes.join("scratch.md"));
        assert_ne!(resolved.file_name().unwrap(), "keep.md");

        // A regular file resolves as before.
        let (resolved_real, is_symlink_real) =
            validate_delete_path(real.to_str().unwrap()).unwrap();
        assert!(!is_symlink_real);
        assert_eq!(resolved_real, real.canonicalize().unwrap());

        let _ = fs::remove_dir_all(&root);
    }

    /// End to end: moving a symlink entry to the Trash removes the link and
    /// leaves the target as it was. Skipped if the host has no usable trash.
    #[cfg(unix)]
    #[test]
    fn trashing_a_symlink_entry_removes_the_link_not_its_target() {
        let tag = format!("sd_del_symlink_{}", std::process::id());
        let root = std::env::temp_dir().join(&tag);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("notes")).unwrap();
        let real = root.join("keep.md");
        fs::write(&real, "important").unwrap();
        let link = root.join("notes").join("scratch.md");
        std::os::unix::fs::symlink("../keep.md", &link).unwrap();

        let (resolved, is_symlink) = validate_delete_path(link.to_str().unwrap()).unwrap();
        assert!(is_symlink);
        if let Err(e) = trash::delete(&resolved) {
            // No usable trash on this runner: nothing is gone, so the
            // check still holds.
            assert!(
                link.symlink_metadata().is_ok() && real.exists(),
                "trash failed ({e}) yet the tree changed"
            );
            let _ = fs::remove_dir_all(&root);
            return;
        }
        assert!(
            real.exists(),
            "the symlink target must survive a delete of the link"
        );
        assert!(
            link.symlink_metadata().is_err(),
            "the symlink itself is gone"
        );
        #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
        {
            let items: Vec<_> = trash::os_limited::list()
                .unwrap()
                .into_iter()
                .filter(|i| i.name == "scratch.md")
                .collect();
            trash::os_limited::purge_all(items).unwrap();
        }
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod create_entry_tests {
    use super::*;
    use crate::windows::FolderId;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sd_create_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("sub")).unwrap();
        d.canonicalize().unwrap()
    }

    fn folder(d: &Path) -> FolderId {
        FolderId::Local {
            path: d.to_string_lossy().to_string(),
        }
    }

    #[test]
    fn names_are_single_portable_segments() {
        for ok in ["notes.md", "New Folder", ".env", "a-b_c"] {
            assert!(valid_entry_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", "  ", ".", "..", "a/b", "a\\b", "a:b", "x?", "trail.", "trail ", "a\nb",
        ] {
            assert!(valid_entry_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn creates_inside_root_and_subfolder_never_overwrites() {
        let d = tmp("ok");
        let f = folder(&d);
        let root = d.to_string_lossy().to_string();
        let p = create_entry_local(Some(&f), &root, "a.md", false).unwrap();
        assert!(Path::new(&p).is_file());
        fs::write(&p, "keep").unwrap();
        let err = create_entry_local(Some(&f), &root, "a.md", false).unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert_eq!(fs::read_to_string(&p).unwrap(), "keep");
        let sub = d.join("sub").to_string_lossy().to_string();
        let nd = create_entry_local(Some(&f), &sub, "inner", true).unwrap();
        assert!(Path::new(&nd).is_dir());
        assert!(create_entry_local(Some(&f), &sub, "inner", true).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn refuses_outside_the_folder_or_without_one() {
        let d = tmp("out");
        let f = FolderId::Local {
            path: d.join("sub").to_string_lossy().to_string(),
        };
        let root = d.to_string_lossy().to_string();
        assert!(create_entry_local(Some(&f), &root, "x.md", false).is_err());
        assert!(create_entry_local(None, &root, "x.md", false).is_err());
        assert!(!d.join("x.md").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn file_uri_percent_encodes() {
        assert_eq!(
            file_uri("/home/u/a b/ü#.md"),
            "file:///home/u/a%20b/%C3%BC%23.md"
        );
    }

    #[test]
    fn preview_image_containment_respects_folder_and_opened_dirs() {
        let dir =
            std::env::temp_dir().join(format!("sparkdown_test_contain_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let inside = dir.join("docs");
        let outside = dir.join("other");
        fs::create_dir_all(&inside).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let img_in = inside.join("x.png");
        let img_out = outside.join("y.png");
        fs::write(&img_in, b"\x89PNG").unwrap();
        fs::write(&img_out, b"\x89PNG").unwrap();

        let folder = crate::windows::local_folder_id(inside.to_str().unwrap()).unwrap();
        let canonical_in = check_preview_image(img_in.to_str().unwrap()).unwrap();
        let canonical_out = check_preview_image(img_out.to_str().unwrap()).unwrap();

        let in_folder = folder.contains_local(&canonical_in.to_string_lossy());
        let out_folder = folder.contains_local(&canonical_out.to_string_lossy());

        let _ = fs::remove_dir_all(&dir);
        assert!(in_folder);
        assert!(!out_folder);
    }

    #[cfg(unix)]
    #[test]
    fn preview_image_containment_rejects_symlink_to_outside_folder() {
        let dir =
            std::env::temp_dir().join(format!("sparkdown_test_symlink_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let inside = dir.join("docs");
        let outside = dir.join("other");
        fs::create_dir_all(&inside).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let outside_img = outside.join("photo.png");
        let link = inside.join("img.png");
        fs::write(&outside_img, b"\x89PNG").unwrap();
        std::os::unix::fs::symlink(&outside_img, &link).unwrap();

        let folder = crate::windows::local_folder_id(inside.to_str().unwrap()).unwrap();
        let canonical = check_preview_image(link.to_str().unwrap()).unwrap();
        let contained = folder.contains_local(&canonical.to_string_lossy());

        let _ = fs::remove_dir_all(&dir);
        assert!(
            !contained,
            "symlink to path outside folder should be rejected"
        );
    }

    #[test]
    fn list_directory_impl_accepts_non_root_paths() {
        // list_directory_impl does not check for root/home - that's done in the
        // async wrapper. This test just ensures the impl doesn't fail on its own.
        let temp = std::env::temp_dir();
        let result = list_directory_impl(temp.to_str().unwrap(), false);
        assert!(result.is_ok());
    }

    #[test]
    fn is_too_shallow_for_asset_grant_refuses_roots_and_user_home() {
        assert!(is_too_shallow_for_asset_grant(Path::new("/"), None));
        assert!(is_too_shallow_for_asset_grant(Path::new("/Users"), None));
        assert!(is_too_shallow_for_asset_grant(Path::new("/home"), None));
        assert!(!is_too_shallow_for_asset_grant(
            Path::new("/Users/alice/code"),
            None
        ));
        assert!(!is_too_shallow_for_asset_grant(
            Path::new("/home/alice/code"),
            None
        ));
        assert!(is_too_shallow_for_asset_grant(
            Path::new("relative/path"),
            None
        ));

        // Test home directory check with a passed-in home (no environment mutation)
        let temp_dir = tempfile::tempdir().unwrap();
        let fake_home = temp_dir.path().join("fakehome");
        fs::create_dir(&fake_home).unwrap();
        let fake_home_canon = fs::canonicalize(&fake_home).unwrap();

        assert!(is_too_shallow_for_asset_grant(
            &fake_home_canon,
            Some(&fake_home_canon)
        ));
        assert!(!is_too_shallow_for_asset_grant(
            &fake_home_canon.join("subfolder"),
            Some(&fake_home_canon)
        ));
    }

    #[test]
    fn preview_image_allowed_respects_window_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let proj_dir = tmp.path().join("proj");
        let inside_img = proj_dir.join("img.png");
        let outside_img = tmp.path().join("other.png");

        fs::create_dir(&proj_dir).unwrap();
        fs::write(&inside_img, b"\x89PNG").unwrap();
        fs::write(&outside_img, b"\x89PNG").unwrap();

        let folder = crate::windows::local_folder_id(proj_dir.to_str().unwrap()).unwrap();
        let inside_canon = fs::canonicalize(&inside_img).unwrap();
        let outside_canon = fs::canonicalize(&outside_img).unwrap();
        let opened_dirs = HashSet::new();

        // Image inside folder allowed
        assert!(preview_image_allowed(
            &inside_canon,
            Some(&folder),
            &opened_dirs,
            None,
            None
        ));
        // Image outside folder denied
        assert!(!preview_image_allowed(
            &outside_canon,
            Some(&folder),
            &opened_dirs,
            None,
            None
        ));
    }

    #[test]
    fn preview_image_allowed_respects_opened_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let docs_dir = tmp.path().join("docs");
        let img_in = docs_dir.join("x.png");
        let img_out = tmp.path().join("y.png");

        fs::create_dir(&docs_dir).unwrap();
        fs::write(&img_in, b"\x89PNG").unwrap();
        fs::write(&img_out, b"\x89PNG").unwrap();

        let docs_canon = fs::canonicalize(&docs_dir).unwrap();
        let mut opened_dirs = HashSet::new();
        opened_dirs.insert(docs_canon.to_string_lossy().to_string());

        let img_in_canon = fs::canonicalize(&img_in).unwrap();
        let img_out_canon = fs::canonicalize(&img_out).unwrap();

        // Image in opened dir allowed (same-directory match)
        assert!(preview_image_allowed(
            &img_in_canon,
            None,
            &opened_dirs,
            None,
            None
        ));
        // Image outside denied
        assert!(!preview_image_allowed(
            &img_out_canon,
            None,
            &opened_dirs,
            None,
            None
        ));
    }

    #[test]
    fn preview_image_allowed_respects_base_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let docs_dir = tmp.path().join("docs");
        let sibling_img = docs_dir.join("image.png");
        let outside_img = tmp.path().join("other.png");

        fs::create_dir(&docs_dir).unwrap();
        fs::write(&sibling_img, b"\x89PNG").unwrap();
        fs::write(&outside_img, b"\x89PNG").unwrap();

        let docs_canon = fs::canonicalize(&docs_dir).unwrap();
        let sibling_canon = fs::canonicalize(&sibling_img).unwrap();
        let outside_canon = fs::canonicalize(&outside_img).unwrap();
        let opened_dirs = HashSet::new();

        // Sibling image allowed via base_dir
        assert!(preview_image_allowed(
            &sibling_canon,
            None,
            &opened_dirs,
            Some(&docs_canon),
            None
        ));
        // Image outside denied
        assert!(!preview_image_allowed(
            &outside_canon,
            None,
            &opened_dirs,
            Some(&docs_canon),
            None
        ));
        // Image in a folder below the base directory denied
        let nested_img = docs_dir.join("sub").join("nested.png");
        fs::create_dir(docs_dir.join("sub")).unwrap();
        fs::write(&nested_img, b"\x89PNG").unwrap();
        let nested_canon = fs::canonicalize(&nested_img).unwrap();
        assert!(!preview_image_allowed(
            &nested_canon,
            None,
            &opened_dirs,
            Some(&docs_canon),
            None
        ));
    }

    #[test]
    fn preview_image_allowed_rejects_symlink_outside() {
        let tmp = tempfile::tempdir().unwrap();
        let proj_dir = tmp.path().join("proj");
        let outside_img = tmp.path().join("photo.png");

        fs::create_dir(&proj_dir).unwrap();
        fs::write(&outside_img, b"\x89PNG").unwrap();

        let link = proj_dir.join("link.png");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_img, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&outside_img, &link).unwrap();

        // Canonicalized link resolves to outside_img outside proj_dir
        let link_canon = fs::canonicalize(&link).unwrap();
        let proj_canon = fs::canonicalize(&proj_dir).unwrap();
        let opened_dirs = HashSet::new();

        // Symlink to outside is denied
        assert!(!preview_image_allowed(
            &link_canon,
            None,
            &opened_dirs,
            Some(&proj_canon),
            None
        ));
    }

    #[test]
    fn preview_image_allowed_opened_dirs_requires_same_directory() {
        // Outside the window folder, an opened directory lets only the
        // images directly in it load.
        let tmp = tempfile::tempdir().unwrap();
        let docs = tmp.path().join("docs");
        let sub = docs.join("sub");
        let same_img = docs.join("ok.png");
        let nested_img = sub.join("nested.png");

        fs::create_dir_all(&sub).unwrap();
        fs::write(&same_img, b"\x89PNG").unwrap();
        fs::write(&nested_img, b"\x89PNG").unwrap();

        let docs_canon = fs::canonicalize(&docs).unwrap();
        let mut opened_dirs = HashSet::new();
        opened_dirs.insert(docs_canon.to_string_lossy().to_string());

        let same_canon = fs::canonicalize(&same_img).unwrap();
        let nested_canon = fs::canonicalize(&nested_img).unwrap();

        assert!(
            preview_image_allowed(&same_canon, None, &opened_dirs, None, None),
            "image in opened dir itself must be allowed"
        );
        assert!(
            !preview_image_allowed(&nested_canon, None, &opened_dirs, None, None),
            "image in a subdirectory of an opened dir must NOT be allowed via opened_dirs"
        );
    }

    #[test]
    fn preview_image_allowed_opened_dirs_rejects_too_shallow_entries() {
        // Opening a file directly in the home directory records it in
        // opened_dirs; it still does not count, as for list_directory.
        let tmp = tempfile::tempdir().unwrap();
        let fake_home = tmp.path().join("fakehome");
        fs::create_dir(&fake_home).unwrap();
        let fake_home_canon = fs::canonicalize(&fake_home).unwrap();

        // An image file placed directly in the (fake) home directory.
        let img = fake_home.join("shot.png");
        fs::write(&img, b"\x89PNG").unwrap();
        let img_canon = fs::canonicalize(&img).unwrap();

        // opened_dirs contains the home directory itself (what read_file
        // records when a user opens ~/TODO.md).
        let mut opened_dirs = HashSet::new();
        opened_dirs.insert(fake_home_canon.to_string_lossy().to_string());

        assert!(
            !preview_image_allowed(&img_canon, None, &opened_dirs, None, Some(&fake_home_canon)),
            "an opened_dirs entry equal to $HOME must not act as a grant root"
        );
    }

    #[test]
    fn preview_image_allowed_opened_dirs_rejects_root() {
        // The filesystem root (or /Users, /home) never counts, even when it
        // is in opened_dirs.
        let tmp = tempfile::tempdir().unwrap();
        let img = tmp.path().join("x.png");
        fs::write(&img, b"\x89PNG").unwrap();
        let img_canon = fs::canonicalize(&img).unwrap();

        let mut opened_dirs = HashSet::new();
        opened_dirs.insert("/".to_string());

        assert!(
            !preview_image_allowed(&img_canon, None, &opened_dirs, None, None),
            "'/' must never be a grant root via opened_dirs"
        );
    }

    #[test]
    fn canonical_dir_rejects_too_shallow() {
        // Root is too shallow
        assert!(canonical_dir("/", None).is_none());

        // Home is too shallow when passed
        let tmp = tempfile::tempdir().unwrap();
        let fake_home = tmp.path().join("home");
        fs::create_dir(&fake_home).unwrap();
        let fake_home_canon = fs::canonicalize(&fake_home).unwrap();

        assert!(
            canonical_dir(&fake_home_canon.to_string_lossy(), Some(&fake_home_canon)).is_none()
        );

        // Subdirectory of home is OK
        let subdir = fake_home.join("proj");
        fs::create_dir(&subdir).unwrap();
        assert!(canonical_dir(&subdir.to_string_lossy(), Some(&fake_home_canon)).is_some());
    }

    #[test]
    fn canonical_dir_requires_absolute_path() {
        assert!(canonical_dir("relative/path", None).is_none());
    }

    fn local(p: &str) -> FolderId {
        FolderId::Local { path: p.into() }
    }

    #[test]
    fn validated_base_dir_rejects_root() {
        let folder_id = Some(local("/home/user/proj"));
        let opened = HashSet::new();
        assert!(validated_base_dir("/", folder_id.as_ref(), &opened, None).is_none());
    }

    #[test]
    fn validated_base_dir_rejects_home() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_home = tmp.path().join("home");
        fs::create_dir(&fake_home).unwrap();
        let fake_home_canon = fs::canonicalize(&fake_home).unwrap();

        let folder_id = Some(local(&fake_home_canon.to_string_lossy()));
        let opened = HashSet::new();
        assert!(validated_base_dir(
            &fake_home_canon.to_string_lossy(),
            folder_id.as_ref(),
            &opened,
            Some(&fake_home_canon)
        )
        .is_none());
    }

    #[test]
    fn validated_base_dir_rejects_outside_folder_and_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        let outside = tmp.path().join("outside");
        fs::create_dir(&proj).unwrap();
        fs::create_dir(&outside).unwrap();

        let proj_canon = fs::canonicalize(&proj).unwrap();
        let folder_id = Some(local(&proj_canon.to_string_lossy()));
        let opened = HashSet::new();

        assert!(
            validated_base_dir(outside.to_str().unwrap(), folder_id.as_ref(), &opened, None)
                .is_none()
        );
    }

    #[test]
    fn validated_base_dir_rejects_symlink_outside() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        let outside = tmp.path().join("outside");
        let link = proj.join("link");
        fs::create_dir(&proj).unwrap();
        fs::create_dir(&outside).unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&outside, &link).unwrap();

        let proj_canon = fs::canonicalize(&proj).unwrap();
        let folder_id = Some(local(&proj_canon.to_string_lossy()));
        let opened = HashSet::new();

        assert!(
            validated_base_dir(link.to_str().unwrap(), folder_id.as_ref(), &opened, None).is_none()
        );
    }

    #[test]
    fn validated_base_dir_rejects_relative_path() {
        let folder_id = Some(local("/home/user/proj"));
        let opened = HashSet::new();
        assert!(validated_base_dir("relative/path", folder_id.as_ref(), &opened, None).is_none());
    }

    #[test]
    fn validated_base_dir_accepts_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        fs::create_dir(&proj).unwrap();

        let proj_canon = fs::canonicalize(&proj).unwrap();
        let folder_id = Some(local(&proj_canon.to_string_lossy()));
        let opened = HashSet::new();

        let result = validated_base_dir(proj.to_str().unwrap(), folder_id.as_ref(), &opened, None);
        assert!(result.is_some());
    }

    #[test]
    fn validated_base_dir_accepts_subfolder() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        let sub = proj.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let proj_canon = fs::canonicalize(&proj).unwrap();
        let folder_id = Some(local(&proj_canon.to_string_lossy()));
        let opened = HashSet::new();

        let result = validated_base_dir(sub.to_str().unwrap(), folder_id.as_ref(), &opened, None);
        assert!(result.is_some());
    }

    #[test]
    fn validated_base_dir_accepts_opened_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        let opened_dir = tmp.path().join("opened");
        fs::create_dir(&proj).unwrap();
        fs::create_dir(&opened_dir).unwrap();

        let proj_canon = fs::canonicalize(&proj).unwrap();
        let folder_id = Some(local(&proj_canon.to_string_lossy()));
        let mut opened = HashSet::new();
        opened.insert(opened_dir.to_string_lossy().to_string());

        let result = validated_base_dir(
            opened_dir.to_str().unwrap(),
            folder_id.as_ref(),
            &opened,
            None,
        );
        assert!(result.is_some());
    }

    #[test]
    fn grant_preview_images_grants_only_validated_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let proj = root.join("proj");
        let other = root.join("other");
        fs::create_dir(&proj).unwrap();
        fs::create_dir(&other).unwrap();
        let inside = proj.join("a.png");
        let outside = other.join("b.png");
        fs::write(&inside, b"\x89PNG").unwrap();
        fs::write(&outside, b"\x89PNG").unwrap();
        let folder = Some(local(&proj.to_string_lossy()));
        let opened = HashSet::new();
        let paths = vec![
            inside.to_string_lossy().to_string(),
            outside.to_string_lossy().to_string(),
        ];

        // A base_dir that is neither inside the folder nor an opened dir must
        // not widen the grant to its own contents.
        let mut granted = Vec::new();
        let flags = grant_preview_images(
            &paths,
            Some(&other.to_string_lossy()),
            folder.as_ref(),
            &opened,
            None,
            |p| {
                granted.push(p.to_path_buf());
                true
            },
        );
        assert_eq!(flags, vec![true, false]);
        assert_eq!(granted, vec![inside.clone()]);

        // A base_dir inside the folder is accepted; images outside stay denied.
        let sub = proj.join("sub");
        fs::create_dir(&sub).unwrap();
        let sub_img = sub.join("c.png");
        fs::write(&sub_img, b"\x89PNG").unwrap();
        let flags = grant_preview_images(
            &[sub_img.to_string_lossy().to_string()],
            Some(&sub.to_string_lossy()),
            folder.as_ref(),
            &opened,
            None,
            |_| true,
        );
        assert_eq!(flags, vec![true]);
    }

    #[test]
    fn grant_preview_images_uses_opened_dirs_and_reports_grant_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let docs = root.join("docs");
        fs::create_dir(&docs).unwrap();
        let img = docs.join("a.png");
        fs::write(&img, b"\x89PNG").unwrap();
        let mut opened = HashSet::new();
        opened.insert(docs.to_string_lossy().to_string());
        let paths = vec![img.to_string_lossy().to_string()];

        assert_eq!(
            grant_preview_images(&paths, None, None, &opened, None, |_| true),
            vec![true]
        );
        assert_eq!(
            grant_preview_images(&paths, None, None, &opened, None, |_| false),
            vec![false]
        );
        assert_eq!(
            grant_preview_images(&paths, None, None, &HashSet::new(), None, |_| true),
            vec![false]
        );
    }

    #[test]
    fn grant_preview_images_ignores_opened_dirs_at_home_or_root_depth() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_home = fs::canonicalize(tmp.path()).unwrap().join("home");
        let pics = fake_home.join("pictures");
        fs::create_dir_all(&pics).unwrap();
        let img = pics.join("private.png");
        fs::write(&img, b"\x89PNG").unwrap();
        let paths = vec![img.to_string_lossy().to_string()];

        // A file opened straight from the home directory recorded it.
        let mut opened = HashSet::new();
        opened.insert(fake_home.to_string_lossy().to_string());
        assert_eq!(
            grant_preview_images(&paths, None, None, &opened, Some(&fake_home), |_| true),
            vec![false]
        );
        // The folder's own images still load: here a deeper opened directory.
        let mut deeper = HashSet::new();
        deeper.insert(pics.to_string_lossy().to_string());
        assert_eq!(
            grant_preview_images(&paths, None, None, &deeper, Some(&fake_home), |_| true),
            vec![true]
        );
    }
}

/// Returns the app version and OS for the Send Feedback URL.
#[tauri::command]
pub fn get_app_info(app: AppHandle) -> (String, String) {
    let version = app.package_info().version.to_string();
    let os = std::env::consts::OS;
    (version, os.to_string())
}
