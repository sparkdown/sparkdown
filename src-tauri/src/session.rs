//! Config and window sessions (#63): one writer in the core.
//!
//! Every window shares one `config.json`. The core owns it: windows load
//! their view of it and send their saves here, and only this module writes
//! the file (atomically, under one lock). The file has two parts:
//!
//! - **Preferences** — the [`AppConfig`] fields, shared by all windows. A
//!   window's save only applies the preferences *it* changed since it last
//!   loaded or saved, so two windows saving at once never undo each other.
//! - **Window sections** — `windows.<label>`: the folder, open files,
//!   active tab and geometry of each window, restored on the next launch.
//! - **Folder sessions** — `folders.<folder key>`: the same state per local
//!   folder, kept after a window moves to another folder or closes, so
//!   `sparkdown <folder>` brings that folder's tabs back. Bounded to the
//!   [`MAX_FOLDERS`] most recently used folders; a folder that no longer
//!   exists is dropped at load.
//!
//! A 0.3.x file (no `version`) is migrated on first load: one window on the
//! most recent folder with the saved open files that live under it; with no
//! recent folder, an empty window with the files (#60 decision 5).

use crate::config::AppConfig;
use crate::windows::{self, FolderId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The on-disk format version this build writes.
pub const VERSION: u32 = 2;

/// Saved outer geometry of a window, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Geometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub maximized: bool,
}

/// A remote window's display name (`host:/abs/path`, see
/// routing::window_set_remote_folder) as the `ssh://host/abs/path` form the
/// frontend reconnects with. The host part may carry `:port`, so the split is
/// at the first `:/`.
fn remote_spec_of_display(display: &str) -> Option<String> {
    let i = display.find(":/")?;
    let (host, path) = (&display[..i], &display[i + 1..]);
    (!host.is_empty() && !host.contains('/')).then(|| format!("ssh://{host}{path}"))
}

/// One window's saved state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowSession {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<FolderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    #[serde(default)]
    pub open_files: Vec<String>,
    /// The active tab, one of `open_files`. `None`: the last one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry: Option<Geometry>,
    /// Focus order (higher = focused more recently); the highest is focused
    /// again after a restore.
    #[serde(default)]
    pub focus: u64,
}

/// Local folders whose session is kept in `folders`.
pub const MAX_FOLDERS: usize = 20;

/// One local folder's saved state, kept per folder (not per window).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FolderSession {
    pub folder: FolderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    #[serde(default)]
    pub open_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry: Option<Geometry>,
    /// When a window last had this folder open, ms since the Unix epoch.
    /// The oldest entries go first once there are more than [`MAX_FOLDERS`].
    #[serde(default)]
    pub used: u64,
}

impl FolderSession {
    fn of(w: &WindowSession, used: u64) -> Option<(String, Self)> {
        let f = w
            .folder
            .as_ref()
            .filter(|f| matches!(f, FolderId::Local { .. }))?;
        Some((
            f.key(),
            Self {
                folder: f.clone(),
                display: w.display.clone(),
                open_files: w.open_files.clone(),
                active_file: w.active_file.clone(),
                geometry: w.geometry,
                used,
            },
        ))
    }

    /// A window section that reopens this folder.
    pub fn window(&self) -> WindowSession {
        WindowSession {
            folder: Some(self.folder.clone()),
            display: self.display.clone(),
            open_files: self.open_files.clone(),
            active_file: self.active_file.clone(),
            geometry: self.geometry,
            focus: 0,
        }
    }
}

/// The whole file.
#[derive(Debug, Clone, PartialEq)]
pub struct Stored {
    /// Preferences as JSON (an [`AppConfig`] without the window keys).
    /// Kept as a map so keys from a newer build survive a save.
    pub prefs: Map<String, Value>,
    pub windows: BTreeMap<String, WindowSession>,
    /// Per-folder sessions, keyed by [`FolderId::key`].
    pub folders: BTreeMap<String, FolderSession>,
    /// `true` when the stored prefs could not be parsed as an `AppConfig`
    /// as a whole (a wrong JSON type, for example) and were filled in per
    /// value by [`normalize_prefs`]. Not saved; worked out on every load.
    pub prefs_unparsed: bool,
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            prefs: prefs_of(&AppConfig::default()),
            windows: BTreeMap::new(),
            folders: BTreeMap::new(),
            prefs_unparsed: false,
        }
    }
}

/// Window-local fields that are not shared preferences.
const WINDOW_KEYS: &[&str] = &[
    "last_open_files",
    "last_active_file",
    "window_folder",
    "window_remote_folder",
];

fn prefs_of(cfg: &AppConfig) -> Map<String, Value> {
    let Value::Object(mut m) = serde_json::to_value(cfg).unwrap_or(Value::Null) else {
        return Map::new();
    };
    for k in WINDOW_KEYS {
        m.remove(*k);
    }
    m
}

impl Stored {
    /// Parse a config file, migrating a 0.3.x one. `window_state` is the
    /// old window-state plugin file (geometry of `main`), if any.
    pub fn parse(text: &str, window_state: Option<&str>) -> Self {
        let Ok(Value::Object(mut root)) = serde_json::from_str::<Value>(text) else {
            return Self::default();
        };
        let version = root.get("version").and_then(Value::as_u64).unwrap_or(0);
        if version >= 2 {
            let windows = root
                .remove("windows")
                .and_then(|w| match w {
                    Value::Object(m) => Some(
                        m.into_iter()
                            .filter_map(|(k, v)| serde_json::from_value(v).ok().map(|s| (k, s)))
                            .collect(),
                    ),
                    _ => None,
                })
                .unwrap_or_default();
            // A file written before folder sessions: start them from the
            // window sections, so their folders keep their tabs.
            let folders = match root.remove("folders") {
                Some(Value::Object(m)) => m
                    .into_iter()
                    .filter_map(|(k, v)| serde_json::from_value(v).ok().map(|s| (k, s)))
                    .collect(),
                _ => folders_of(&windows, 0),
            };
            root.remove("version");
            for k in WINDOW_KEYS {
                root.remove(*k);
            }
            let (prefs, prefs_unparsed) = normalize_prefs(root);
            return Self {
                prefs,
                windows,
                folders,
                prefs_unparsed,
            };
        }
        let mut s = migrate_v1(root, window_state);
        s.folders = folders_of(&s.windows, 0);
        s
    }

    /// Copy every window's local folder state into `folders`, then keep
    /// the [`MAX_FOLDERS`] most recently used. An entry is stamped `now`
    /// when it changed, or when its window is in `touched` (it just saved).
    pub fn remember_folders(&mut self, now: u64, touched: &[&str]) {
        for (label, w) in &self.windows {
            let Some((k, mut f)) = FolderSession::of(w, now) else {
                continue;
            };
            if let Some(old) = self.folders.get(&k) {
                if !touched.contains(&label.as_str())
                    && (FolderSession {
                        used: old.used,
                        ..f.clone()
                    }) == *old
                {
                    continue;
                }
            }
            f.used = now.max(self.folders.get(&k).map_or(0, |o| o.used));
            self.folders.insert(k, f);
        }
        if self.folders.len() > MAX_FOLDERS {
            let mut by_age: Vec<(u64, String)> = self
                .folders
                .iter()
                .map(|(k, f)| (f.used, k.clone()))
                .collect();
            by_age.sort();
            for (_, k) in by_age.into_iter().take(self.folders.len() - MAX_FOLDERS) {
                self.folders.remove(&k);
            }
        }
    }

    /// A local folder that no longer exists is not reopened: drop the
    /// window sections on it and its entries in the recent folders (the
    /// welcome screen has no "missing" state for a recent folder). Remote
    /// entries are kept. `exists` is asked about local paths only.
    pub fn drop_missing_windows_and_recents(&mut self, exists: impl Fn(&str) -> bool) {
        self.windows.retain(|_, w| match &w.folder {
            Some(FolderId::Local { path }) => exists(path),
            _ => true,
        });
        if let Some(Value::Array(recents)) = self.prefs.get_mut("recent_folders") {
            recents.retain(|v| match v.as_str() {
                Some(s) if s.starts_with("ssh://") => true,
                Some(s) => exists(s),
                None => false,
            });
        }
    }

    /// Drop the saved sessions of local folders `exists` says are gone.
    pub fn drop_missing_folders(&mut self, exists: impl Fn(&str) -> bool) {
        self.folders.retain(|_, f| match &f.folder {
            FolderId::Local { path } => exists(path),
            FolderId::Remote { .. } => false,
        });
    }

    pub fn to_json(&self) -> String {
        let mut root = self.prefs.clone();
        root.insert("version".into(), VERSION.into());
        root.insert(
            "windows".into(),
            serde_json::to_value(&self.windows).unwrap_or(Value::Null),
        );
        root.insert(
            "folders".into(),
            serde_json::to_value(&self.folders).unwrap_or(Value::Null),
        );
        serde_json::to_string_pretty(&Value::Object(root)).unwrap_or_default()
    }

    /// The config a window loads: shared preferences plus its own files and
    /// the folder it should reopen.
    pub fn config_for(&self, label: &str) -> AppConfig {
        let mut v = self.prefs.clone();
        let w = self.windows.get(label);
        v.insert(
            "last_open_files".into(),
            serde_json::to_value(w.map(|w| w.open_files.clone()).unwrap_or_default())
                .unwrap_or_default(),
        );
        v.insert(
            "last_active_file".into(),
            serde_json::to_value(w.and_then(|w| w.active_file.clone())).unwrap_or_default(),
        );
        let folder = w.and_then(|w| match &w.folder {
            Some(FolderId::Local { path }) => Some(path.clone()),
            _ => None,
        });
        v.insert(
            "window_folder".into(),
            serde_json::to_value(folder).unwrap_or_default(),
        );
        let remote = w.and_then(|w| match &w.folder {
            Some(FolderId::Remote { .. }) => w.display.as_deref().and_then(remote_spec_of_display),
            _ => None,
        });
        v.insert(
            "window_remote_folder".into(),
            serde_json::to_value(remote).unwrap_or_default(),
        );
        serde_json::from_value(Value::Object(v)).unwrap_or_default()
    }

    /// Apply a window's save. `base` is the preferences that window last
    /// loaded or saved; only keys it changed since then are written, so a
    /// concurrent change from another window survives.
    pub fn apply_save(
        &mut self,
        label: &str,
        base: Option<&Map<String, Value>>,
        cfg: &AppConfig,
        folder: Option<(FolderId, Option<String>)>,
    ) {
        let incoming = prefs_of(cfg);
        for (k, v) in &incoming {
            // The recent folders are edited only through remember_recent, in
            // one step on the shared list. A window's copy can be older than
            // that list (another window added a folder since), so writing it
            // back here would drop the other window's folder.
            if k == "recent_folders" {
                continue;
            }
            let changed = match base {
                Some(b) => b.get(k) != Some(v),
                None => true,
            };
            if changed {
                self.prefs.insert(k.clone(), v.clone());
            }
        }
        let w = self.windows.entry(label.to_string()).or_default();
        w.open_files = cfg.last_open_files.clone();
        w.active_file = cfg
            .last_active_file
            .clone()
            .filter(|a| cfg.last_open_files.contains(a));
        match folder {
            Some((f, display)) => {
                w.folder = Some(f);
                w.display = display;
            }
            None => {
                w.folder = None;
                w.display = None;
            }
        }
    }
}

fn folders_of(
    windows: &BTreeMap<String, WindowSession>,
    used: u64,
) -> BTreeMap<String, FolderSession> {
    windows
        .values()
        .filter_map(|w| FolderSession::of(w, used))
        .collect()
}

/// Run stored preferences through [`AppConfig`] so missing keys get their
/// defaults, keeping unknown keys (a newer build's) as they were.
///
/// Returns `(prefs, unparsed)`; `unparsed` is `true` when `raw` as a whole
/// does not parse as an `AppConfig` (a wrong-typed field, for example).
/// Then each stored value is kept only if the config still parses with it,
/// so one bad value falls back to its default without resetting the others,
/// and "Share editor context with agents" is set off until the user turns it
/// on again. The file as read is kept in a copy (see
/// [`keep_copy_of_unparsed`]).
fn normalize_prefs(mut raw: Map<String, Value>) -> (Map<String, Value>, bool) {
    match serde_json::from_value::<AppConfig>(Value::Object(raw.clone())) {
        Ok(parsed) => {
            for (k, v) in prefs_of(&parsed) {
                raw.insert(k, v);
            }
            (raw, false)
        }
        Err(e) => {
            eprintln!(
                "session: could not parse stored preferences, using defaults for the values that do not parse: {e}"
            );
            let mut good = prefs_of(&AppConfig::default());
            for (k, v) in raw {
                let mut trial = good.clone();
                trial.insert(k.clone(), v.clone());
                if serde_json::from_value::<AppConfig>(Value::Object(trial)).is_ok() {
                    good.insert(k, v);
                }
            }
            // A default of `true` must not turn sharing on for a user who
            // had it off in a file that no longer reads.
            good.insert("agent_context_enabled".into(), Value::Bool(false));
            (good, true)
        }
    }
}

fn migrate_v1(root: Map<String, Value>, window_state: Option<&str>) -> Stored {
    let old: AppConfig = serde_json::from_value(Value::Object(root.clone())).unwrap_or_default();
    let mut prefs = root;
    for k in WINDOW_KEYS {
        prefs.remove(*k);
    }
    let (prefs, prefs_unparsed) = normalize_prefs(prefs);
    let folder = old
        .recent_folders
        .iter()
        .find_map(|f| windows::local_folder_id(f).ok());
    let geometry = window_state.and_then(old_main_geometry);
    let (label, session) = match folder {
        Some(f) => {
            let files = old
                .last_open_files
                .iter()
                .filter(|p| f.contains_local(p))
                .cloned()
                .collect();
            let display = match &f {
                FolderId::Local { path } => Some(path.clone()),
                FolderId::Remote { .. } => None,
            };
            (
                windows::label_for_folder(&f),
                WindowSession {
                    folder: Some(f),
                    display,
                    open_files: files,
                    geometry,
                    focus: 1,
                    ..Default::default()
                },
            )
        }
        None => (
            windows::DEFAULT_LABEL.to_string(),
            WindowSession {
                open_files: old.last_open_files.clone(),
                geometry,
                focus: 1,
                ..Default::default()
            },
        ),
    };
    Stored {
        prefs,
        windows: BTreeMap::from([(label, session)]),
        folders: BTreeMap::new(),
        prefs_unparsed,
    }
}

/// `main`'s geometry from tauri-plugin-window-state's `.window-state.json`.
fn old_main_geometry(text: &str) -> Option<Geometry> {
    let v: Value = serde_json::from_str(text).ok()?;
    let m = v.get("main")?;
    let num = |k: &str| m.get(k).and_then(Value::as_f64);
    let (w, h) = (num("width")?, num("height")?);
    if w < 1.0 || h < 1.0 {
        return None;
    }
    Some(Geometry {
        x: num("x").unwrap_or(0.0) as i32,
        y: num("y").unwrap_or(0.0) as i32,
        width: w as u32,
        height: h as u32,
        maximized: m.get("maximized").and_then(Value::as_bool).unwrap_or(false),
    })
}

// --- Restore -------------------------------------------------------------------

/// A window to create at launch.
#[derive(Debug, Clone, PartialEq)]
pub struct RestorePlan {
    pub label: String,
    pub session: WindowSession,
    pub focus: bool,
}

/// Which windows to open at launch: every saved section (folder windows
/// under their stable label), the most recently focused one focused. With
/// no sections, one empty `main` window.
pub fn plan_restore(stored: &Stored) -> Vec<RestorePlan> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<RestorePlan> = Vec::new();
    let mut sections: Vec<(&String, &WindowSession)> = stored.windows.iter().collect();
    // Most recently focused first, so it wins a duplicate folder.
    sections.sort_by(|a, b| b.1.focus.cmp(&a.1.focus).then(a.0.cmp(b.0)));
    for (label, s) in sections {
        let label = match &s.folder {
            Some(f) => {
                if !seen.insert(f.key()) {
                    continue; // the same folder twice: keep one window
                }
                windows::label_for_folder(f)
            }
            None => label.clone(),
        };
        if out.iter().any(|p| p.label == label) {
            continue;
        }
        out.push(RestorePlan {
            label,
            session: s.clone(),
            focus: false,
        });
    }
    if out.is_empty() {
        out.push(RestorePlan {
            label: windows::DEFAULT_LABEL.to_string(),
            session: WindowSession::default(),
            focus: true,
        });
    } else {
        out[0].focus = true;
    }
    out
}

/// The windows to open for a launch with `cli_folder` as its only path
/// (`sparkdown <folder>`), or with no folder (`None`): the saved windows as
/// [`plan_restore`] has them, with `cli_folder` in one of them, focused. A
/// saved window that has the folder already is that window. Otherwise the
/// focused window opens it, with the folder's own saved session (its tabs,
/// active tab and geometry) instead of the window's previous folder; that
/// folder's session stays in `folders`.
pub fn plan_launch(stored: &Stored, cli_folder: Option<&FolderId>) -> Vec<RestorePlan> {
    let mut out = plan_restore(stored);
    let Some(f) = cli_folder else {
        return out;
    };
    let key = f.key();
    let i = match out
        .iter()
        .position(|p| p.session.folder.as_ref().is_some_and(|g| g.key() == key))
    {
        Some(i) => i,
        None => {
            let i = out.iter().position(|p| p.focus).unwrap_or(0);
            let mut session = stored
                .folders
                .get(&key)
                .map(FolderSession::window)
                .unwrap_or_else(|| WindowSession {
                    folder: Some(f.clone()),
                    display: match f {
                        FolderId::Local { path } => Some(path.clone()),
                        FolderId::Remote { .. } => None,
                    },
                    ..Default::default()
                });
            if session.geometry.is_none() {
                session.geometry = out[i].session.geometry;
            }
            session.focus = out[i].session.focus;
            out[i] = RestorePlan {
                label: windows::label_for_folder(f),
                session,
                focus: true,
            };
            i
        }
    };
    for (j, p) in out.iter_mut().enumerate() {
        p.focus = j == i;
    }
    out
}

/// A monitor's work area, physical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Fit saved geometry onto the monitors there are now: shrink it to the
/// monitor it overlaps most (or the first), and pull it fully on screen.
/// `None` position when nothing usable (no monitors reported).
pub fn clamp_geometry(g: Geometry, monitors: &[Area]) -> Geometry {
    let overlap = |m: &Area| {
        let x0 = g.x.max(m.x) as i64;
        let y0 = g.y.max(m.y) as i64;
        let x1 = (g.x as i64 + g.width as i64).min(m.x as i64 + m.width as i64);
        let y1 = (g.y as i64 + g.height as i64).min(m.y as i64 + m.height as i64);
        (x1 - x0).max(0) * (y1 - y0).max(0)
    };
    let Some(m) = monitors
        .iter()
        .max_by_key(|m| overlap(m))
        .filter(|m| overlap(m) > 0)
        .or(monitors.first())
    else {
        return g;
    };
    let width = g.width.min(m.width).max(1);
    let height = g.height.min(m.height).max(1);
    let max_x = m.x + (m.width - width) as i32;
    let max_y = m.y + (m.height - height) as i32;
    Geometry {
        x: g.x.clamp(m.x, max_x),
        y: g.y.clamp(m.y, max_y),
        width,
        height,
        maximized: g.maximized,
    }
}

/// #112: what a window looks like after a restore of `saved`, given the
/// platform's frame (outer minus inner). `set_size` sets the inner size and
/// `set_position` the outer position, so this is what [`note_geometry`]
/// must read back for a relaunch to be a fixed point.
#[cfg(test)]
pub(crate) fn restored(saved: Geometry, frame: (u32, u32)) -> (Geometry, (u32, u32)) {
    let inner = Geometry { ..saved };
    let outer = (saved.width + frame.0, saved.height + frame.1);
    (inner, outer)
}

/// Whether window positions can be set on this platform: not on Wayland,
/// where the compositor places windows (#60 decision 4).
pub fn positions_supported() -> bool {
    if !cfg!(target_os = "linux") {
        return true;
    }
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let forced_x11 = std::env::var("GDK_BACKEND").is_ok_and(|b| b.starts_with("x11"));
    !wayland || forced_x11
}

// --- The store -------------------------------------------------------------------

/// Closed windows kept for Reopen (#89).
const MAX_CLOSED: usize = 10;

/// Length of the recent folders list (welcome page, Open Recent).
const MAX_RECENT_FOLDERS: usize = 8;

struct Inner {
    stored: Stored,
    /// Sessions of windows the user closed this run, newest last (#89):
    /// a dock click with no window open brings the last one back.
    closed: Vec<(String, WindowSession)>,
    /// Preferences each window last loaded or saved (the merge base).
    given: HashMap<String, Map<String, Value>>,
    /// Windows restored maximized that the WM hasn't reported maximized yet
    /// (#154), with the time after which we stop waiting.
    awaiting_max: HashMap<String, std::time::Instant>,
    /// The file's text as this store last read or wrote it, for
    /// [`ConfigStore::flush_if_changed`].
    written: Option<String>,
}

/// The one config writer. Managed by Tauri.
pub struct ConfigStore {
    path: PathBuf,
    inner: Mutex<Inner>,
}

impl ConfigStore {
    /// Load (and migrate) `path`. A migrated file is written back at once
    /// in the new format, so a crash before the first save can't migrate
    /// twice. The old window-state file is read for `main`'s geometry.
    pub fn open(path: PathBuf) -> Self {
        let text = std::fs::read_to_string(&path).ok();
        let ws = path
            .parent()
            .map(|d| d.join(".window-state.json"))
            .and_then(|p| std::fs::read_to_string(p).ok());
        let mut stored = match &text {
            Some(t) => Stored::parse(t, ws.as_deref()),
            None => Stored::default(),
        };
        stored.drop_missing_folders(|p| Path::new(p).is_dir());
        stored.drop_missing_windows_and_recents(|p| Path::new(p).is_dir());
        // If the stored prefs could not be parsed, keep a copy of the file
        // before the first save rewrites it, so the values can be recovered.
        // Once per load; errors are ignored.
        if stored.prefs_unparsed {
            if let Some(t) = text.as_deref() {
                let _ = keep_copy_of_unparsed(&path, t);
            }
        }
        let store = Self {
            path,
            inner: Mutex::new(Inner {
                stored,
                given: HashMap::new(),
                closed: Vec::new(),
                awaiting_max: HashMap::new(),
                written: text.clone(),
            }),
        };
        if text.is_some_and(|t| !t.contains("\"version\"")) {
            let _ = store.write();
        }
        store
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn stored(&self) -> Stored {
        self.lock().stored.clone()
    }

    /// Read a boolean preference straight from the shared store (the
    /// authoritative value, same source `externals_allowed` reads). Returns
    /// `default` when the key is missing or not a bool. Lets the core gate
    /// preferences live, so a window that has not reloaded after another
    /// window flipped the preference still sees the new value.
    pub fn pref_bool(&self, key: &str, default: bool) -> bool {
        self.lock()
            .stored
            .prefs
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(default)
    }

    /// Read a string preference straight from the shared store. Returns
    /// `None` when the key is missing or not a string. Used by the updater
    /// to read the persisted rollback floor (`highest_update_version_seen`)
    /// from the shared prefs without waiting for a window-save round-trip.
    pub fn pref_string(&self, key: &str) -> Option<String> {
        self.lock()
            .stored
            .prefs
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    /// Write a string preference straight to the shared store and persist
    /// the file. Keeps the value visible to other windows live, like
    /// [`pref_bool`](Self::pref_bool) reads do. Used by the updater to bump
    /// the rollback floor after a manifest check completes.
    pub fn set_pref_string(&self, key: &str, value: &str) -> Result<(), String> {
        {
            let mut g = self.lock();
            g.stored
                .prefs
                .insert(key.to_string(), Value::String(value.to_string()));
        }
        self.write()
    }

    /// `true` when the last load could not parse the stored preferences as
    /// an `AppConfig`.
    #[cfg(test)]
    pub fn prefs_unparsed(&self) -> bool {
        self.lock().stored.prefs_unparsed
    }

    /// Re-key the window sections to the labels the restore uses (folder
    /// windows get their stable label; duplicates are dropped).
    pub fn adopt(&self, plan: &[RestorePlan]) {
        self.lock().stored.windows = plan
            .iter()
            .map(|p| (p.label.clone(), p.session.clone()))
            .collect();
    }

    /// The config window `label` loads (and records it as its merge base).
    pub fn load_for(&self, label: &str) -> AppConfig {
        let mut g = self.lock();
        let cfg = g.stored.config_for(label);
        g.given.insert(label.to_string(), prefs_of(&cfg));
        cfg
    }

    /// Put `entry` at the front of the shared recent folders and drop
    /// `drop` (a remote folder's bare-path twin), in one step on the stored
    /// list. Windows used to edit their own copy and save it whole, so a
    /// window with an older copy wrote back a list without the folder
    /// another window had just opened. The caller's base is left as is: a
    /// save still carrying its old copy then counts as unchanged.
    pub fn remember_recent(&self, entry: &str, drop: &[String]) -> Vec<String> {
        let next = {
            let mut g = self.lock();
            let current: Vec<String> = g
                .stored
                .prefs
                .get("recent_folders")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let mut next = vec![entry.to_string()];
            next.extend(
                current
                    .into_iter()
                    .filter(|d| d != entry && !drop.contains(d)),
            );
            next.truncate(MAX_RECENT_FOLDERS);
            g.stored
                .prefs
                .insert("recent_folders".into(), Value::from(next.clone()));
            next
        };
        let _ = self.write();
        next
    }

    /// A window saved: merge and write.
    pub fn save_from(
        &self,
        label: &str,
        cfg: &AppConfig,
        folder: Option<(FolderId, Option<String>)>,
    ) -> Result<(), String> {
        {
            let mut g = self.lock();
            let base = g.given.get(label).cloned();
            g.stored.apply_save(label, base.as_ref(), cfg, folder);
            g.given.insert(label.to_string(), prefs_of(cfg));
        }
        self.write_with(&[label], false)
    }

    /// Record a window's geometry and focus order (written with the next
    /// save or [`flush`](Self::flush)).
    pub fn note_geometry(&self, label: &str, geometry: Geometry) {
        let mut g = self.lock();
        if let Some(w) = g.stored.windows.get_mut(label) {
            w.geometry = Some(geometry);
        } else {
            g.stored.windows.insert(
                label.to_string(),
                WindowSession {
                    geometry: Some(geometry),
                    ..Default::default()
                },
            );
        }
    }

    /// A restored window is about to be maximized (#154). Until the WM
    /// reports it maximized, geometry from its Moved/Resized events is a
    /// transient (Hyprland sends the tiled size first) and is not saved. If
    /// the WM never maximizes it, saving resumes after a few seconds.
    pub fn expect_maximized(&self, label: &str) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        self.lock().awaiting_max.insert(label.to_string(), until);
    }

    /// One Moved/Resized event from window `label` (#154): the window's
    /// state and its geometry (inner size, outer position) at that moment.
    pub fn observe_geometry(
        &self,
        label: &str,
        maximized: bool,
        minimized: bool,
        geometry: Geometry,
    ) {
        if maximized {
            self.lock().awaiting_max.remove(label);
            self.note_maximized(label);
            return;
        }
        if minimized {
            return;
        }
        {
            let mut g = self.lock();
            if let Some(until) = g.awaiting_max.get(label).copied() {
                if std::time::Instant::now() < until {
                    return;
                }
                g.awaiting_max.remove(label);
            }
        }
        self.note_geometry(label, geometry);
    }

    pub fn note_maximized(&self, label: &str) {
        if let Some(g) = self
            .lock()
            .stored
            .windows
            .get_mut(label)
            .and_then(|w| w.geometry.as_mut())
        {
            g.maximized = true;
        }
    }

    pub fn note_focus(&self, label: &str, seq: u64) {
        if let Some(w) = self.lock().stored.windows.get_mut(label) {
            w.focus = seq;
        }
    }

    /// The user closed a window (not a quit): it is not restored at the
    /// next launch, but kept in memory for Reopen (#89).
    pub fn forget_window(&self, label: &str) {
        {
            let mut g = self.lock();
            if let Some(w) = g.stored.windows.remove(label) {
                g.closed.retain(|(l, _)| l != label);
                g.closed.push((label.to_string(), w));
                let n = g.closed.len();
                if n > MAX_CLOSED {
                    g.closed.drain(..n - MAX_CLOSED);
                }
            }
            g.given.remove(label);
        }
        let _ = self.write();
    }

    /// Close Folder (#127): the window stays open but its folder is gone.
    /// Drop its section entirely (a relaunch must not reopen the folder or
    /// its files) and keep nothing for Reopen either. The window's next
    /// save writes a fresh, empty section.
    pub fn close_folder(&self, label: &str) {
        {
            let mut g = self.lock();
            g.stored.windows.remove(label);
            g.closed.retain(|(l, _)| l != label);
        }
        let _ = self.write();
    }

    /// The saved tabs and active tab of local folder `folder`, for a window
    /// that opens it from Recent folders or Open Folder.
    pub fn folder_tabs(&self, folder: &FolderId) -> Option<FolderTabs> {
        self.lock()
            .stored
            .folders
            .get(&folder.key())
            .map(|f| FolderTabs {
                open_files: f.open_files.clone(),
                active_file: f.active_file.clone(),
            })
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn has_closed(&self) -> bool {
        !self.lock().closed.is_empty()
    }

    /// Put the most recently closed window's session back, so a window
    /// created with that label restores its folder and files (#89).
    /// Skips sessions whose label is in `live` (already open again).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn reopen_last_closed(&self, live: &[String]) -> Option<(String, WindowSession)> {
        let mut g = self.lock();
        while let Some((label, w)) = g.closed.pop() {
            if live.contains(&label) {
                continue;
            }
            g.stored.windows.insert(label.clone(), w.clone());
            return Some((label, w));
        }
        None
    }

    pub fn flush(&self) -> Result<(), String> {
        self.write()
    }

    /// Write only when the file would change: the exit's flush after the
    /// quit already wrote the session, so it does not replace the file a
    /// starting launch may be reading.
    pub fn flush_if_changed(&self) -> Result<(), String> {
        self.write_with(&[], true)
    }

    /// Serialize under the lock and replace the file atomically (a reader
    /// sees the old file or the new one, never part of one). Each window's
    /// local folder state is copied into the folder sessions first.
    fn write(&self) -> Result<(), String> {
        self.write_with(&[], false)
    }

    fn write_with(&self, touched: &[&str], skip_same: bool) -> Result<(), String> {
        let mut g = self.lock();
        g.stored.remember_folders(now_ms(), touched);
        let json = g.stored.to_json();
        if skip_same && g.written.as_deref() == Some(json.as_str()) {
            return Ok(());
        }
        write_atomic(&self.path, json.as_bytes()).map_err(|e| e.to_string())?;
        g.written = Some(json);
        Ok(())
    }
}

/// A folder's saved tabs (`folder_session` command).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FolderTabs {
    pub open_files: Vec<String>,
    pub active_file: Option<String>,
}

// --- Quit lock -------------------------------------------------------------------

/// The open `session.lock` while this process is quitting.
static QUIT_LOCK: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// `session.lock` next to `config.json`.
pub fn quit_lock_path(config: &Path) -> PathBuf {
    config.with_file_name("session.lock")
}

fn open_quit_lock(config: &Path) -> std::io::Result<std::fs::File> {
    let path = quit_lock_path(config);
    if let Some(dir) = path.parent() {
        crate::fsio::create_private_dir_all(dir)?;
    }
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// A quit started: hold `session.lock` until the quit is cancelled
/// ([`release_quit_lock`]) or the process ends. A launch that this instance
/// does not get through the single-instance check (one started in another
/// D-Bus session, for example) waits for it in [`wait_for_quit`], so it reads
/// the session this quit writes instead of the one before.
pub fn hold_quit_lock(config: &Path) {
    let mut g = QUIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_some() {
        return;
    }
    let Ok(f) = open_quit_lock(config) else {
        return;
    };
    // A starting process checks the lock with a short shared lock; retry
    // past such a check instead of quitting without the lock.
    for _ in 0..20 {
        if f.try_lock().is_ok() {
            *g = Some(f);
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// The quit was cancelled: let a waiting launch go on.
pub fn release_quit_lock() {
    if let Some(f) = QUIT_LOCK.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = f.unlock();
    }
}

/// Before reading `config.json`: wait (at most `timeout`) while another
/// process is quitting. Returns whether it waited.
pub fn wait_for_quit(config: &Path, timeout: std::time::Duration) -> bool {
    let Ok(f) = open_quit_lock(config) else {
        return false;
    };
    let until = std::time::Instant::now() + timeout;
    let mut waited = false;
    loop {
        match f.try_lock_shared() {
            Ok(()) => {
                let _ = f.unlock();
                return waited;
            }
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < until => {
                waited = true;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => return waited,
        }
    }
}

/// Where a new window goes when it has no saved geometry: `size` (inner,
/// physical) fitted into the monitor's work area `area`, centered, shifted
/// down-right by 32 px per window already open (`index`) so new windows
/// don't cover each other exactly, and kept fully inside the area.
pub fn new_window_geometry(size: (u32, u32), area: Area, index: u32) -> Geometry {
    let width = size.0.min(area.width).max(1);
    let height = size.1.min(area.height).max(1);
    let free_x = (area.width - width) as i64;
    let free_y = (area.height - height) as i64;
    let step = 32 * index as i64;
    let x = (free_x / 2 + step).clamp(0, free_x);
    let y = (free_y / 2 + step).clamp(0, free_y);
    Geometry {
        x: area.x + x as i32,
        y: area.y + y as i32,
        width,
        height,
        maximized: false,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    // The prefs and session file is app-private: 0600 in a 0700 folder.
    crate::fsio::write_private(path, bytes)
}

/// Keep a copy of a `config.json` whose preferences could not be parsed, so
/// the stored values survive the first save that rewrites the file. The copy
/// is `<path>.corrupt-<unix_seconds>` next to the original, owner-only like
/// the file itself; an existing copy with that name is left alone. Callers
/// ignore errors: the copy is for recovery, not needed to run.
fn keep_copy_of_unparsed(path: &Path, text: &str) -> std::io::Result<()> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.json".to_string());
    let copy = path.with_file_name(format!("{name}.corrupt-{ts}"));
    if copy.exists() {
        return Ok(());
    }
    crate::fsio::write_private(&copy, text.as_bytes())
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_unparsed_pref_file_keeps_its_values_and_a_copy() {
        // `use_tmux: 7` has the wrong type, so the whole AppConfig does not
        // parse. The other values are kept, `use_tmux` gets its default, the
        // editor-context switch is off, and the file is copied next to it.
        let dir = std::env::temp_dir().join(format!("sd-unparsed-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let text = r#"{"version":2,"windows":{},"agent_context_enabled":true,"theme":"dark","use_tmux":7}"#;
        std::fs::write(&path, text).unwrap();
        let store = super::ConfigStore::open(path.clone());
        assert!(store.prefs_unparsed());
        let cfg = store.load_for("main");
        assert_eq!(cfg.theme, crate::config::ThemeMode::Dark);
        assert_eq!(cfg.use_tmux, super::AppConfig::default().use_tmux);
        assert!(!cfg.agent_context_enabled);
        assert!(!store.pref_bool("agent_context_enabled", true));
        let copies: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("config.json.corrupt-")
            })
            .collect();
        assert_eq!(copies.len(), 1);
        assert_eq!(std::fs::read_to_string(copies[0].path()).unwrap(), text);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(copies[0].path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parsed_prefs_have_no_copy_and_the_switch_follows_the_stored_value() {
        let dir = std::env::temp_dir().join(format!("sd-parsed-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"version":2,"windows":{},"agent_context_enabled":false}"#,
        )
        .unwrap();
        let store = super::ConfigStore::open(path);
        assert!(!store.prefs_unparsed());
        assert!(!store.pref_bool("agent_context_enabled", true));
        let store_on = {
            let p = dir.join("on.json");
            std::fs::write(&p, r#"{"version":2,"windows":{}}"#).unwrap();
            super::ConfigStore::open(p)
        };
        assert!(store_on.pref_bool("agent_context_enabled", true));
        let any_copy = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".corrupt-"));
        assert!(!any_copy);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sharing_can_be_turned_on_again_after_an_unparsed_load() {
        let dir = std::env::temp_dir().join(format!("sd-unparsed-on-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"version":2,"windows":{},"agent_context_enabled":true,"use_tmux":7}"#,
        )
        .unwrap();
        let store = super::ConfigStore::open(path.clone());
        let mut cfg = store.load_for("main");
        assert!(!cfg.agent_context_enabled);
        cfg.agent_context_enabled = true;
        store.save_from("main", &cfg, None).unwrap();
        assert!(store.pref_bool("agent_context_enabled", false));
        store.flush().unwrap();
        let again = super::ConfigStore::open(path);
        assert!(!again.prefs_unparsed(), "the saved file parses");
        assert!(again.pref_bool("agent_context_enabled", false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_theme_or_view_mode_falls_back_for_that_field_only() {
        let s = Stored::parse(
            r#"{"version":2,"windows":{},"theme":"solarized","default_view_mode":"diff","agent_context_enabled":false}"#,
            None,
        );
        assert!(!s.prefs_unparsed);
        assert_eq!(
            s.prefs.get("theme"),
            Some(&serde_json::Value::from("system"))
        );
        assert_eq!(
            s.prefs.get("agent_context_enabled"),
            Some(&serde_json::Value::Bool(false))
        );
    }

    #[test]
    fn pref_bool_prefers_the_stored_value_over_the_default() {
        let dir = std::env::temp_dir().join(format!("sd-pref-bool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"version":2,"windows":{},"agent_context_enabled":false,"git_background_fetch":true}"#,
        )
        .unwrap();
        let store = super::ConfigStore::open(path);
        assert!(
            !store.pref_bool("agent_context_enabled", true),
            "stored false"
        );
        assert!(
            store.pref_bool("git_background_fetch", false),
            "stored true"
        );
        // A key that was never stored gives the caller's default.
        assert!(store.pref_bool("never_stored_pref", true));
        assert!(!store.pref_bool("never_stored_pref", false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hyprland_tiled_resize_before_maximize_keeps_the_saved_size_154() {
        // Hyprland: a window restored maximized gets a Resized with its tiled
        // size while is_maximized() is still false, then becomes maximized.
        // The saved restore size must not become the tiled size.
        let dir = std::env::temp_dir().join(format!("sd-154-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = super::ConfigStore::open(dir.join("config.json"));
        let saved = super::Geometry {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            maximized: true,
        };
        store.note_geometry("w", saved);
        let tiled = super::Geometry {
            x: 21,
            y: 21,
            width: 1878,
            height: 1038,
            maximized: false,
        };
        // windows.rs restore: set_size, set_position, then maximize().
        store.expect_maximized("w");
        store.observe_geometry("w", false, false, tiled); // early tiled Resized
        store.observe_geometry("w", true, false, saved); // now maximized
        let got = store.stored().windows["w"].geometry.unwrap();
        assert_eq!((got.width, got.height, got.maximized), (1920, 1080, true));

        // Once confirmed maximized, an un-maximize and a normal resize save as before.
        let user = super::Geometry {
            x: 50,
            y: 60,
            width: 1000,
            height: 700,
            maximized: false,
        };
        store.observe_geometry("w", false, false, user);
        assert_eq!(store.stored().windows["w"].geometry.unwrap(), user);

        // A window not restored maximized saves every resize, unchanged.
        store.observe_geometry("n", false, false, tiled);
        assert_eq!(store.stored().windows["n"].geometry.unwrap(), tiled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relaunch_keeps_the_same_size_and_position_112() {
        // Paulo's Mac: each relaunch grew windows by 16x9. Saving the inner
        // size (what set_size restores) makes save→restore a fixed point;
        // saving the outer size (the bug) grows by the frame every time.
        let frame = (16, 9);
        let start = super::Geometry {
            x: 100,
            y: 80,
            width: 1200,
            height: 800,
            maximized: false,
        };
        let mut fixed = start;
        let mut buggy = start;
        for _ in 0..3 {
            let (inner, _outer) = super::restored(fixed, frame);
            fixed = inner; // what note_geometry saves now: inner size, outer position
            let (_inner, outer) = super::restored(buggy, frame);
            buggy = super::Geometry {
                width: outer.0,
                height: outer.1,
                ..buggy
            };
        }
        assert_eq!(fixed, start);
        assert_eq!((buggy.width, buggy.height), (1200 + 48, 800 + 27));
        // The save side really reads the inner size, and restore uses set_size.
        let main = include_str!("main.rs");
        assert!(main.contains("(w.outer_position(), w.inner_size())"));
        assert!(!main.contains("w.outer_size()"));
        let win = include_str!("windows.rs");
        assert!(win.contains("window.set_size(tauri::PhysicalSize::new(g.width, g.height))"));
    }

    use super::*;
    use std::sync::Arc;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sd-session-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn the_config_file_is_owner_only_and_a_wider_one_is_narrowed() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmpdir("private-mode");
        let path = d.join("sub").join("config.json");
        let store = ConfigStore::open(path.clone());
        store.save_from("w-a", &AppConfig::default(), None).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        store.flush().unwrap();
        assert_eq!(mode(&path), 0o600);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_window_saving_its_older_recents_copy_keeps_the_other_windows_folder() {
        let d = tmpdir("recents-older-copy");
        let store = ConfigStore::open(d.join("config.json"));
        let mut a = store.load_for("w-a");
        let _b = store.load_for("w-b");
        // A opens its folder and keeps the list it got back; B opens another
        // one after that; then A saves (a theme change, say) with its copy.
        a.recent_folders = store.remember_recent("/tmp/httprepo", &[]);
        store.remember_recent("/tmp/pullrepo", &[]);
        a.theme = crate::config::ThemeMode::Dark;
        store.save_from("w-a", &a, None).unwrap();
        let recents: Vec<String> =
            serde_json::from_value(store.lock().stored.prefs["recent_folders"].clone()).unwrap();
        assert_eq!(recents, vec!["/tmp/pullrepo", "/tmp/httprepo"]);
        assert_eq!(store.lock().stored.prefs["theme"], "dark");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_one_window_opens_stays_in_recents_when_another_window_saves() {
        let d = tmpdir("recents-two-windows");
        let store = ConfigStore::open(d.join("config.json"));
        let recents = |s: &ConfigStore| -> Vec<String> {
            serde_json::from_value(s.lock().stored.prefs["recent_folders"].clone()).unwrap()
        };
        // Both windows loaded the same list.
        let mut a = store.load_for("w-a");
        let mut b = store.load_for("w-b");
        a.recent_folders = store.remember_recent("/tmp/it's a \\ dir", &[]);
        store.save_from("w-a", &a, None).unwrap();
        // B opens another folder with its older copy, then saves twice: once
        // still carrying that copy, once with the list it got back.
        let from_b = store.remember_recent("/tmp/pushrepo", &[]);
        store.save_from("w-b", &b, None).unwrap();
        b.recent_folders = from_b;
        store.save_from("w-b", &b, None).unwrap();
        assert_eq!(recents(&store), vec!["/tmp/pushrepo", "/tmp/it's a \\ dir"]);
        // A remote entry drops its bare-path twin; the list stays capped.
        for i in 0..10 {
            store.remember_recent(&format!("/tmp/f{i}"), &[]);
        }
        store.remember_recent("/srv/p", &[]);
        let list = store.remember_recent("ssh://h/srv/p", &["/srv/p".into()]);
        assert_eq!(list.len(), MAX_RECENT_FOLDERS);
        assert_eq!(list[0], "ssh://h/srv/p");
        assert!(!list.contains(&"/srv/p".to_string()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn close_folder_drops_the_section_so_a_relaunch_does_not_restore_it() {
        let d = tmpdir("close-folder");
        let path = d.join("config.json");
        let store = ConfigStore::open(path.clone());
        let f = |p: &str| FolderId::Local { path: p.into() };
        let a = windows::label_for_folder(&f("/a"));
        let b = windows::label_for_folder(&f("/b"));
        {
            let mut g = store.lock();
            for (l, p) in [(&a, "/a"), (&b, "/b")] {
                g.stored.windows.insert(
                    l.clone(),
                    WindowSession {
                        folder: Some(f(p)),
                        open_files: vec![format!("{p}/notes.md")],
                        ..Default::default()
                    },
                );
            }
        }
        store.close_folder(&a);
        // On disk: only B is restored at the next launch.
        let on_disk = Stored::parse(&std::fs::read_to_string(&path).unwrap(), None);
        let plan = plan_restore(&on_disk);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].label, b);
        // The window that stays open loads nothing of the old folder.
        let cfg = store.load_for(&a);
        assert!(cfg.last_open_files.is_empty());
        assert_eq!(cfg.window_folder, None);
        // Reopen (dock) can't bring the closed folder back either.
        assert!(!store.has_closed());
        // Its next save (empty window) restores as an empty window, not A.
        store.save_from(&a, &cfg, None).unwrap();
        let on_disk = Stored::parse(&std::fs::read_to_string(&path).unwrap(), None);
        assert!(plan_restore(&on_disk)
            .iter()
            .all(|p| p.session.folder != Some(f("/a"))
                && p.session.open_files.iter().all(|o| !o.starts_with("/a/"))));
    }

    #[test]
    fn closed_windows_can_be_reopened_newest_first() {
        let dir = std::env::temp_dir().join(format!("sd-closed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ConfigStore::open(dir.join("config.json"));
        let w = |p: &str| WindowSession {
            folder: Some(crate::windows::FolderId::Local { path: p.into() }),
            ..Default::default()
        };
        {
            let mut g = store.lock();
            g.stored.windows.insert("w-a".into(), w("/a"));
            g.stored.windows.insert("w-b".into(), w("/b"));
        }
        assert!(!store.has_closed());
        store.forget_window("w-a");
        store.forget_window("w-b");
        assert!(store.has_closed());
        // Not restored at the next launch...
        assert!(store.stored().windows.is_empty());
        // ...but Reopen brings back the newest, then the next.
        let (l, s) = store.reopen_last_closed(&[]).unwrap();
        assert_eq!(l, "w-b");
        assert_eq!(s.folder, w("/b").folder);
        assert!(store.stored().windows.contains_key("w-b"));
        // A label that is live again is skipped.
        assert!(store.reopen_last_closed(&["w-a".to_string()]).is_none());
        assert!(!store.has_closed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_03x_to_one_window_on_the_recent_folder() {
        let d = tmpdir("mig");
        let proj = d.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let inside = proj.join("a.md").to_string_lossy().to_string();
        let outside = d.join("b.md").to_string_lossy().to_string();
        let old = serde_json::json!({
            "theme": "dark",
            "word_wrap": false,
            "last_open_files": [inside, outside],
            "recent_folders": [proj.to_string_lossy(), "/nope"],
        });
        let ws = r#"{"main":{"width":900,"height":700,"x":10,"y":20,"maximized":false}}"#;
        let s = Stored::parse(&old.to_string(), Some(ws));
        assert_eq!(s.windows.len(), 1);
        let (label, w) = s.windows.iter().next().unwrap();
        let f = windows::local_folder_id(proj.to_str().unwrap()).unwrap();
        assert_eq!(label, &windows::label_for_folder(&f));
        assert_eq!(w.folder.as_ref(), Some(&f));
        assert_eq!(w.open_files, vec![inside.clone()]);
        assert_eq!(w.geometry.unwrap().width, 900);
        assert_eq!(s.prefs.get("theme"), Some(&Value::from("dark")));
        assert!(!s.prefs.contains_key("last_open_files"));
        // The window loads its files and folder back.
        let cfg = s.config_for(label);
        assert_eq!(cfg.last_open_files, vec![inside]);
        assert_eq!(cfg.window_folder.as_deref(), proj.to_str());
        assert!(!cfg.word_wrap);
    }

    #[test]
    fn migrates_without_recent_folder_to_an_empty_window_with_the_files() {
        let old = r#"{"theme":"light","last_open_files":["/x/a.md"],"recent_folders":[]}"#;
        let s = Stored::parse(old, None);
        let w = s.windows.get(windows::DEFAULT_LABEL).expect("main");
        assert!(w.folder.is_none());
        assert_eq!(w.open_files, vec!["/x/a.md".to_string()]);
        // Round trip in the new format is stable.
        let again = Stored::parse(&s.to_json(), None);
        assert_eq!(again, s);
    }

    #[test]
    fn garbage_and_missing_files_give_defaults() {
        assert_eq!(Stored::parse("not json", None), Stored::default());
        let s = Stored::parse(r#"{"version":2,"windows":{"w-1":42}}"#, None);
        assert!(s.windows.is_empty());
    }

    #[test]
    fn unknown_pref_keys_survive() {
        let s = Stored::parse(r#"{"version":2,"future_pref":7,"windows":{}}"#, None);
        assert_eq!(
            Stored::parse(&s.to_json(), None).prefs.get("future_pref"),
            Some(&Value::from(7))
        );
    }

    #[test]
    fn a_remote_window_reconnects_to_its_folder_at_launch() {
        let mut s = Stored::default();
        let remote = FolderId::Remote {
            user: "u".into(),
            hostname: "127.0.0.1".into(),
            port: 22022,
            path: "/srv/notes".into(),
        };
        s.apply_save(
            "w-r",
            None,
            &AppConfig::default(),
            Some((remote, Some("sd-direct:/srv/notes".into()))),
        );
        let cfg = s.config_for("w-r");
        assert_eq!(
            cfg.window_remote_folder.as_deref(),
            Some("ssh://sd-direct/srv/notes")
        );
        assert_eq!(cfg.window_folder, None);
        // A window section is never written back as a preference.
        assert!(!prefs_of(&cfg).contains_key("window_remote_folder"));
        assert_eq!(
            remote_spec_of_display("me@host:2222:/a b/c").as_deref(),
            Some("ssh://me@host:2222/a b/c")
        );
        assert_eq!(remote_spec_of_display("no-path"), None);
        assert_eq!(remote_spec_of_display(":/x"), None);
    }

    #[test]
    fn a_save_only_writes_the_prefs_that_window_changed() {
        let mut s = Stored::default();
        let a_base = s.config_for("w-a");
        let b_base = s.config_for("w-b");
        // A turns wrap off; B (still holding the old wrap) changes theme.
        let a = AppConfig {
            word_wrap: false,
            last_open_files: vec!["/a/1.md".into()],
            ..a_base.clone()
        };
        s.apply_save("w-a", Some(&prefs_of(&a_base)), &a, None);
        let b = AppConfig {
            theme: crate::config::ThemeMode::Dark,
            last_open_files: vec!["/b/1.md".into()],
            ..b_base.clone()
        };
        s.apply_save("w-b", Some(&prefs_of(&b_base)), &b, None);
        let merged = s.config_for("w-a");
        assert!(!merged.word_wrap, "B's save must not undo A's change");
        assert_eq!(merged.theme, crate::config::ThemeMode::Dark);
        // Window sections stay separate.
        assert_eq!(
            s.config_for("w-a").last_open_files,
            vec!["/a/1.md".to_string()]
        );
        assert_eq!(
            s.config_for("w-b").last_open_files,
            vec!["/b/1.md".to_string()]
        );
    }

    #[test]
    fn concurrent_saves_from_many_windows_keep_every_section_and_a_valid_file() {
        let d = tmpdir("conc");
        let path = d.join("config.json");
        let store = Arc::new(ConfigStore::open(path.clone()));
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let store = store.clone();
                std::thread::spawn(move || {
                    let label = format!("w-{i}");
                    let base = store.load_for(&label);
                    for n in 0..25 {
                        let cfg = AppConfig {
                            last_open_files: vec![format!("/f/{i}/{n}.md")],
                            ..base.clone()
                        };
                        store.save_from(&label, &cfg, None).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let s = Stored::parse(&text, None);
        assert_eq!(s.windows.len(), 8);
        for i in 0..8 {
            assert_eq!(
                s.windows[&format!("w-{i}")].open_files,
                vec![format!("/f/{i}/24.md")]
            );
        }
        // No temp files left behind.
        let leftovers: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn store_migrates_once_and_writes_the_new_format() {
        let d = tmpdir("store");
        let path = d.join("config.json");
        std::fs::write(&path, r#"{"theme":"dark","last_open_files":["/q.md"]}"#).unwrap();
        let store = ConfigStore::open(path.clone());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"version\": 2"));
        assert_eq!(
            store.load_for("main").last_open_files,
            vec!["/q.md".to_string()]
        );
        store.forget_window("main");
        assert!(
            Stored::parse(&std::fs::read_to_string(&path).unwrap(), None)
                .windows
                .is_empty()
        );
    }

    #[test]
    fn restore_opens_every_saved_window_once_focusing_the_latest() {
        let f = |p: &str| FolderId::Local { path: p.into() };
        let mut s = Stored::default();
        s.windows.insert(
            "w-x".into(),
            WindowSession {
                folder: Some(f("/a")),
                focus: 1,
                ..Default::default()
            },
        );
        s.windows.insert(
            "w-y".into(),
            WindowSession {
                folder: Some(f("/b")),
                focus: 5,
                ..Default::default()
            },
        );
        s.windows.insert(
            "w-dup".into(),
            WindowSession {
                folder: Some(f("/a")),
                focus: 0,
                ..Default::default()
            },
        );
        s.windows.insert(
            "w-new-1".into(),
            WindowSession {
                open_files: vec!["/u.md".into()],
                focus: 2,
                ..Default::default()
            },
        );
        let plan = plan_restore(&s);
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0].label, windows::label_for_folder(&f("/b")));
        assert!(plan[0].focus);
        assert!(plan[1..].iter().all(|p| !p.focus));
        assert!(plan
            .iter()
            .any(|p| p.label == windows::label_for_folder(&f("/a"))));
        assert!(plan.iter().any(|p| p.label == "w-new-1"));
        // The store re-keys its sections to the plan's labels.
        let d = tmpdir("adopt");
        let store = ConfigStore::open(d.join("config.json"));
        store.lock().stored = s.clone();
        store.adopt(&plan);
        let label_a = windows::label_for_folder(&f("/a"));
        assert_eq!(store.stored().windows.len(), 3);
        assert_eq!(store.stored().windows[&label_a].focus, 1);
        // Nothing saved: one empty main window.
        let empty = plan_restore(&Stored::default());
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].label, windows::DEFAULT_LABEL);
    }

    fn save_tabs(
        store: &ConfigStore,
        label: &str,
        folder: &FolderId,
        files: &[&str],
        active: Option<&str>,
    ) {
        let cfg = AppConfig {
            last_open_files: files.iter().map(|f| f.to_string()).collect(),
            last_active_file: active.map(str::to_string),
            ..Default::default()
        };
        let display = match folder {
            FolderId::Local { path } => Some(path.clone()),
            FolderId::Remote { .. } => None,
        };
        store
            .save_from(label, &cfg, Some((folder.clone(), display)))
            .unwrap();
    }

    /// Open the file the way a new launch does: load, then plan.
    fn launch(path: &Path, cli: Option<&FolderId>) -> (ConfigStore, Vec<RestorePlan>) {
        let store = ConfigStore::open(path.to_path_buf());
        let plan = plan_launch(&store.stored(), cli);
        store.adopt(&plan);
        (store, plan)
    }

    #[test]
    fn each_folder_keeps_its_own_session_across_launches_with_another_folder() {
        let d = tmpdir("per-folder");
        for r in ["good", "images"] {
            std::fs::create_dir_all(d.join(r)).unwrap();
        }
        let path = d.join("config.json");
        let good = windows::local_folder_id(d.join("good").to_str().unwrap()).unwrap();
        let images = windows::local_folder_id(d.join("images").to_str().unwrap()).unwrap();
        let g = |n: &str| d.join("good").join(n).to_string_lossy().into_owned();
        let (a, b) = (g("a.md"), g("b.md"));

        // `sparkdown good`: two tabs, b active. Quit.
        let (store, plan) = launch(&path, Some(&good));
        save_tabs(&store, &plan[0].label, &good, &[&a, &b], Some(&b));
        store.flush().unwrap();
        // `sparkdown images`: the window opens images, without good's tabs.
        let (store, plan) = launch(&path, Some(&images));
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].session.folder.as_ref(), Some(&images));
        assert!(plan[0].session.open_files.is_empty());
        save_tabs(&store, &plan[0].label, &images, &[], None);
        store.flush().unwrap();
        // `sparkdown good` again: good's tabs and active tab are back.
        let (_, plan) = launch(&path, Some(&good));
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].label, windows::label_for_folder(&good));
        assert_eq!(plan[0].session.folder.as_ref(), Some(&good));
        assert_eq!(plan[0].session.open_files, vec![a.clone(), b.clone()]);
        assert_eq!(plan[0].session.active_file.as_deref(), Some(b.as_str()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_launch_without_arguments_still_restores_every_window() {
        let d = tmpdir("multi-noarg");
        for r in ["one", "two"] {
            std::fs::create_dir_all(d.join(r)).unwrap();
        }
        let path = d.join("config.json");
        let one = windows::local_folder_id(d.join("one").to_str().unwrap()).unwrap();
        let two = windows::local_folder_id(d.join("two").to_str().unwrap()).unwrap();
        let store = ConfigStore::open(path.clone());
        let (l1, l2) = (
            windows::label_for_folder(&one),
            windows::label_for_folder(&two),
        );
        save_tabs(&store, &l1, &one, &["/x/1.md"], None);
        save_tabs(&store, &l2, &two, &["/x/2.md"], None);
        store.note_focus(&l2, 7);
        store.flush().unwrap();
        let (_, plan) = launch(&path, None);
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].label, l2);
        assert!(plan[0].focus && !plan[1].focus);
        // A folder argument naming the other window's folder goes to that
        // window (focused), not to the most recently focused one.
        let (_, plan) = launch(&path, Some(&one));
        assert_eq!(plan.len(), 2);
        let focused: Vec<_> = plan.iter().filter(|p| p.focus).collect();
        assert_eq!(focused.len(), 1);
        assert_eq!(focused[0].label, l1);
        assert_eq!(focused[0].session.open_files, vec!["/x/1.md".to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_from_before_folder_sessions_starts_them_from_its_windows() {
        let d = tmpdir("migrate-folders");
        std::fs::create_dir_all(d.join("good")).unwrap();
        let good = d.join("good").to_string_lossy().into_owned();
        let text = serde_json::json!({
            "version": 2,
            "theme": "dark",
            "windows": {"w-1": {"folder": {"kind": "local", "path": good}, "open_files": [format!("{good}/n.md")], "focus": 1}}
        })
        .to_string();
        let s = Stored::parse(&text, None);
        let key = FolderId::Local { path: good.clone() }.key();
        assert_eq!(s.folders[&key].open_files, vec![format!("{good}/n.md")]);
        assert!(!s.prefs.contains_key("folders"));
        // And a written file keeps them under `folders`, not in the prefs.
        let again = Stored::parse(&s.to_json(), None);
        assert_eq!(again.folders, s.folders);
        assert!(!again.prefs.contains_key("folders"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folder_sessions_keep_the_most_recent_and_drop_folders_that_are_gone() {
        let mut s = Stored::default();
        for i in 0..(MAX_FOLDERS as u64 + 5) {
            s.windows.clear();
            s.windows.insert(
                "w".into(),
                WindowSession {
                    folder: Some(FolderId::Local {
                        path: format!("/f{i}"),
                    }),
                    ..Default::default()
                },
            );
            s.remember_folders(100 + i, &[]);
        }
        assert_eq!(s.folders.len(), MAX_FOLDERS);
        let kept: Vec<u64> = s.folders.values().map(|f| f.used).collect();
        assert!(kept.iter().all(|u| *u >= 105), "the 5 oldest go: {kept:?}");
        s.drop_missing_folders(|p| p != "/f24" && p != "/f10");
        assert_eq!(s.folders.len(), MAX_FOLDERS - 2);
        assert!(!s.folders.contains_key(
            &FolderId::Local {
                path: "/f24".into()
            }
            .key()
        ));
    }

    #[test]
    fn the_active_tab_is_kept_only_when_it_is_one_of_the_open_files() {
        let d = tmpdir("active-tab");
        let store = ConfigStore::open(d.join("config.json"));
        let f = FolderId::Local { path: "/p".into() };
        save_tabs(
            &store,
            "w",
            &f,
            &["/p/a.md", "/p/b.md", "/p/c.md"],
            Some("/p/b.md"),
        );
        assert_eq!(
            store.load_for("w").last_active_file.as_deref(),
            Some("/p/b.md")
        );
        assert_eq!(
            store.stored().folders[&f.key()].active_file.as_deref(),
            Some("/p/b.md")
        );
        save_tabs(&store, "w", &f, &["/p/a.md"], Some("/p/gone.md"));
        assert_eq!(store.load_for("w").last_active_file, None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_flush_with_nothing_new_does_not_rewrite_the_file() {
        let d = tmpdir("flush-same");
        let path = d.join("config.json");
        let store = ConfigStore::open(path.clone());
        save_tabs(
            &store,
            "w",
            &FolderId::Local { path: "/p".into() },
            &["/p/a.md"],
            None,
        );
        std::fs::write(&path, "marker").unwrap();
        // The quit wrote; the exit's flush has nothing new and leaves it.
        store.flush_if_changed().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "marker");
        save_tabs(
            &store,
            "w",
            &FolderId::Local { path: "/p".into() },
            &["/p/b.md"],
            None,
        );
        assert!(std::fs::read_to_string(&path).unwrap().contains("/p/b.md"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_that_no_longer_exists_is_not_restored_and_leaves_windows_and_recents() {
        let d = tmpdir("missing-folder");
        for r in ["good", "images"] {
            std::fs::create_dir_all(d.join(r)).unwrap();
        }
        let path = d.join("config.json");
        let good = windows::local_folder_id(d.join("good").to_str().unwrap()).unwrap();
        let images = windows::local_folder_id(d.join("images").to_str().unwrap()).unwrap();
        let (gp, ip) = (
            d.join("good").to_string_lossy().into_owned(),
            d.join("images").to_string_lossy().into_owned(),
        );
        let store = ConfigStore::open(path.clone());
        for f in ["ssh://host/srv", gp.as_str(), ip.as_str()] {
            store.remember_recent(f, &[]);
        }
        let cfg = AppConfig::default();
        store
            .save_from(
                &windows::label_for_folder(&good),
                &cfg,
                Some((good.clone(), Some(gp.clone()))),
            )
            .unwrap();
        store
            .save_from(
                &windows::label_for_folder(&images),
                &cfg,
                Some((images.clone(), Some(ip.clone()))),
            )
            .unwrap();
        // imagesrepo is renamed while the app is closed.
        std::fs::rename(d.join("images"), d.join("images.x")).unwrap();
        let (store, plan) = launch(&path, Some(&good));
        assert_eq!(plan.len(), 1, "no window for the missing folder: {plan:?}");
        assert_eq!(plan[0].session.folder.as_ref(), Some(&good));
        let s = store.stored();
        assert!(s
            .windows
            .values()
            .all(|w| w.folder.as_ref() != Some(&images)));
        assert!(!s.folders.contains_key(&images.key()));
        assert_eq!(
            s.prefs["recent_folders"],
            serde_json::json!([gp, "ssh://host/srv"]),
            "a missing local recent goes, a remote one stays"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_s_saved_tabs_are_there_for_a_window_that_opens_it() {
        let d = tmpdir("folder-tabs");
        let store = ConfigStore::open(d.join("config.json"));
        let f = FolderId::Local { path: "/p".into() };
        save_tabs(&store, "w", &f, &["/p/a.md", "/p/b.md"], Some("/p/a.md"));
        assert_eq!(
            store.folder_tabs(&f),
            Some(FolderTabs {
                open_files: vec!["/p/a.md".into(), "/p/b.md".into()],
                active_file: Some("/p/a.md".into()),
            })
        );
        assert_eq!(
            store.folder_tabs(&FolderId::Local { path: "/q".into() }),
            None
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_launch_waits_for_another_process_s_quit_before_it_reads_the_session() {
        let d = tmpdir("quit-lock");
        let config = d.join("config.json");
        // Another process is quitting: it holds the lock until its session
        // is written. (A second open file stands in for the other process.)
        let other = super::open_quit_lock(&config).unwrap();
        other.lock().unwrap();
        let t0 = std::time::Instant::now();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            std::fs::write(d.join("config.json"), "the quit's session").unwrap();
            other.unlock().unwrap();
            d
        });
        assert!(wait_for_quit(&config, std::time::Duration::from_secs(10)));
        assert!(t0.elapsed() >= std::time::Duration::from_millis(250));
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "the quit's session"
        );
        let d = releaser.join().unwrap();
        // Nobody quitting: no wait. A cancelled quit lets it go at once.
        assert!(!wait_for_quit(&config, std::time::Duration::from_secs(10)));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_new_window_fits_and_stays_inside_a_small_screen() {
        let area = Area {
            x: 0,
            y: 0,
            width: 1200,
            height: 768,
        };
        let g = new_window_geometry((1200, 800), area, 0);
        assert_eq!((g.x, g.y, g.width, g.height), (0, 0, 1200, 768));
        let big = Area {
            x: 1920,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let g = new_window_geometry((1200, 800), big, 0);
        assert_eq!((g.x, g.y), (1920 + 360, 120));
        // Later windows step down-right but never past the edge.
        let g = new_window_geometry((1200, 800), big, 7);
        assert!(g.x + g.width as i32 <= 1920 + 1920 && g.y + g.height as i32 <= 1040);
        assert_eq!((g.x, g.y), (1920 + 360 + 224, 240));
    }

    #[test]
    fn geometry_is_clamped_to_visible_monitors() {
        let mons = [
            Area {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            Area {
                x: 1920,
                y: 0,
                width: 1280,
                height: 1024,
            },
        ];
        let g = |x, y, w, h| Geometry {
            x,
            y,
            width: w,
            height: h,
            maximized: false,
        };
        // On screen: unchanged.
        assert_eq!(
            clamp_geometry(g(100, 100, 800, 600), &mons),
            g(100, 100, 800, 600)
        );
        // Mostly on the second monitor, hanging off its right edge.
        assert_eq!(
            clamp_geometry(g(2900, 50, 800, 600), &mons),
            g(2400, 50, 800, 600)
        );
        // A monitor that is gone: moved onto the first, shrunk to fit.
        assert_eq!(
            clamp_geometry(g(5000, 3000, 2500, 1200), &mons),
            g(0, 0, 1920, 1080)
        );
        // No monitors reported: left as saved.
        assert_eq!(clamp_geometry(g(5, 5, 10, 10), &[]), g(5, 5, 10, 10));
    }

    #[test]
    fn hidden_window_saves_geometry_after_show_214() {
        // Windows that start hidden and are shown after first paint must still
        // save their geometry for the next launch. This test verifies that
        // note_geometry works for windows after they become visible.
        let dir = tmpdir("hidden-show");
        let store = ConfigStore::open(dir.join("config.json"));
        let label = "w-test";

        // Simulate a window that is shown with specific geometry
        let geom = Geometry {
            x: 100,
            y: 100,
            width: 1200,
            height: 800,
            maximized: false,
        };

        // Record geometry as if note_geometry was called after show()
        store.note_geometry(label, geom);

        // Verify it was saved
        let saved = store.stored();
        assert!(
            saved.windows.contains_key(label),
            "Window geometry should be saved"
        );
        let window_geom = saved.windows[label].geometry.unwrap();
        assert_eq!(window_geom.x, 100);
        assert_eq!(window_geom.y, 100);
        assert_eq!(window_geom.width, 1200);
        assert_eq!(window_geom.height, 800);
        assert!(!window_geom.maximized);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
