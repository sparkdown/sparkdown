//! Crash-safe local file writes.
//!
//! `fs::write` truncates the target and then writes it: a crash, full disk
//! or kill in between leaves a truncated file. [`write_atomic`] writes a temp
//! file in the same directory, fsyncs it, and renames it over the target, so
//! the target always holds either the old or the new contents.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Same limit as the kernel's ELOOP check (Linux MAXSYMLINKS).
const MAX_SYMLINK_HOPS: usize = 40;

/// Whether a symlink may be followed, by the rule Linux applies by default
/// when it opens a path itself: a link in a sticky directory
/// that everyone can write to (`/tmp`, `/var/tmp`, `/dev/shm`) is followed
/// only when it belongs to the current user or to the directory's owner.
/// [`resolve_symlinks`] and `canonicalize` read links themselves, so the
/// kernel never applies that rule for them. `PermissionDenied` (the kernel
/// answers EACCES) when the link is not followed.
#[cfg(unix)]
pub(crate) fn check_symlink_owner(link: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let parent = match link.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let Ok(parent_meta) = fs::metadata(parent) else {
        // Nothing to classify; reading the link reports the real error.
        return Ok(());
    };
    let link_meta = fs::symlink_metadata(link)?;
    let euid = crate::context::current_euid();
    if symlink_owner_allowed(parent_meta.mode(), parent_meta.uid(), link_meta.uid(), euid) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{} is a link in a shared folder that belongs to another user, so it wasn't followed",
            link.display()
        ),
    ))
}

/// The decision behind [`check_symlink_owner`], apart so it can be tested
/// without a second user account.
#[cfg(unix)]
fn symlink_owner_allowed(parent_mode: u32, parent_uid: u32, link_uid: u32, euid: u32) -> bool {
    const S_ISVTX: u32 = 0o1000;
    const S_IWOTH: u32 = 0o0002;
    let shared_sticky = parent_mode & S_ISVTX != 0 && parent_mode & S_IWOTH != 0;
    !shared_sticky || link_uid == euid || link_uid == parent_uid
}

/// No sticky directories outside Unix.
#[cfg(not(unix))]
pub(crate) fn check_symlink_owner(_link: &Path) -> io::Result<()> {
    Ok(())
}

/// Every link on the way from `path` to its final target passes
/// [`check_symlink_owner`]. For callers that resolve a path with
/// `canonicalize` before writing to it.
pub(crate) fn check_symlink_chain(path: &Path) -> io::Result<()> {
    resolve_symlinks(path).map(|_| ())
}

/// Follow `path` while it is a symlink, so the rename replaces the link's
/// target and not the link itself. Returns the resolved path and whether
/// any symlink was followed along the way. For a dangling link the resolved
/// path is the (nonexistent) target the link points at; [`write_atomic`]
/// does not create it. Each link must pass [`check_symlink_owner`].
fn resolve_symlinks(path: &Path) -> io::Result<(PathBuf, bool)> {
    let mut current = path.to_path_buf();
    let mut followed = false;
    for _ in 0..MAX_SYMLINK_HOPS {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                check_symlink_owner(&current)?;
                followed = true;
                let link = fs::read_link(&current)?;
                current = if link.is_absolute() {
                    link
                } else {
                    current.parent().map(|p| p.join(&link)).unwrap_or(link)
                };
            }
            _ => return Ok((current, followed)),
        }
    }
    Err(io::Error::other(format!(
        "too many levels of symbolic links: {}",
        path.display()
    )))
}

/// Create a fresh temp file next to `name` in `dir`
/// (`.<name>.sparkdown-tmp-<pid>-<n>`), never reusing an existing path.
///
/// On Unix the file is created with mode 0o600, so the staged contents are
/// readable only by the owner until the final `set_permissions`, even
/// between the first write and that call. Callers widen the mode
/// afterwards (to match the existing target, or to 0o666 & ~umask for new
/// files) only once the data has been written.
fn create_temp(dir: &Path, name: &std::ffi::OsStr, mode: u32) -> io::Result<(PathBuf, File)> {
    // The creation mode only applies on Unix.
    #[cfg(not(unix))]
    let _ = mode;
    let pid = std::process::id();
    loop {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut tmp_name = std::ffi::OsString::from(".");
        tmp_name.push(name);
        tmp_name.push(format!(".sparkdown-tmp-{pid}-{n}"));
        let tmp = dir.join(tmp_name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(mode);
        match opts.open(&tmp) {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Atomically replace `path` with `data`.
///
/// - Symlinks are resolved first; the link itself is kept.
/// - A **dangling** symlink is refused rather than creating the file it
///   names, which can be anywhere (outside the open folder too). The error
///   kind is `NotFound`.
/// - An existing file's permissions are copied to the new file. New files
///   get the default mode (0666 minus umask), same as `fs::write`.
/// - The temp file is removed on any error.
/// - When no temp file can be created in the directory (permission denied,
///   e.g. a writable file in a read-only directory), fall back to an
///   in-place write so saves that worked before still work.
///
/// Known limits: ownership is not copied (the new file is owned by the
/// current user) and hard links to the old file are split off.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let (target, followed_symlink) = resolve_symlinks(path)?;
    if followed_symlink && !target.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "{} is a link to a file that doesn't exist, so it wasn't saved",
                path.display()
            ),
        ));
    }
    let dir = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = target
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let existing_perms = fs::metadata(&target).ok().map(|m| m.permissions());

    // For new files, use 0o666 and let the kernel apply umask.
    // For existing files, use 0o600 (owner-only while the data is written) then widen to existing perms.
    #[cfg(unix)]
    let initial_mode = if existing_perms.is_some() {
        0o600
    } else {
        0o666
    };
    #[cfg(not(unix))]
    let initial_mode = 0o600;

    let (tmp, mut file) = match create_temp(&dir, name, initial_mode) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return fs::write(&target, data);
        }
        Err(e) => return Err(e),
    };

    let result = (|| {
        file.write_all(data)?;
        // Only widen the mode after the data is on disk. On Unix the file
        // was created 0o600, so the staged contents are owner-only until
        // here; now we match the target's existing mode.
        if let Some(perms) = existing_perms {
            file.set_permissions(perms)?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &target)?;
        sync_dir(&dir);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Create `dir` and any missing parents for an app-private folder: new
/// folders get mode 0700 on Unix; folders that already exist are left as they
/// are.
pub fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Open `path` for an app-private file (prefs, state, logs): created with
/// mode 0600 on Unix when it is new. Contents are replaced, as `fs::write`
/// does. User documents do not go through here; they keep the user's umask
/// (see [`write_atomic`]).
pub fn create_private_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
}

/// Write an app-private file in one piece: parent folders created here are
/// 0700, the new file is 0600 from its first byte, and the old contents are
/// replaced by a rename so a crash never leaves a partial file.
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    create_private_dir_all(&dir)?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let (tmp, mut file) = create_temp(&dir, name, 0o600)?;
    let result = (|| {
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Best effort: persist the rename itself (the directory entry).
#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sparkdown_fsio_{tag}_{}_{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn temp_leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("sparkdown-tmp"))
            .collect()
    }

    #[test]
    fn replaces_contents_and_leaves_no_temp() {
        let dir = temp_dir("replace");
        let file = dir.join("a.md");
        fs::write(&file, "old contents that are longer than the new ones").unwrap();
        write_atomic(&file, b"new").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"new");
        // New file too.
        let fresh = dir.join("fresh.md");
        write_atomic(&fresh, b"hello").unwrap();
        assert_eq!(fs::read(&fresh).unwrap(), b"hello");
        assert!(temp_leftovers(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn preserves_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perms");
        let file = dir.join("script.sh");
        fs::write(&file, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
        write_atomic(&file, b"#!/bin/sh\necho hi\n").unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o750);
        assert_eq!(fs::read(&file).unwrap(), b"#!/bin/sh\necho hi\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_target_is_updated_not_replaced() {
        let dir = temp_dir("symlink");
        let real = dir.join("real.md");
        fs::write(&real, "old").unwrap();
        let link = dir.join("link.md");
        std::os::unix::fs::symlink("real.md", &link).unwrap();
        write_atomic(&link, b"via link").unwrap();
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&real).unwrap(), b"via link");
        // A dangling link is refused and its target is NOT created.
        let dangling = dir.join("dangling.md");
        let dangling_target = dir.join("missing.md");
        std::os::unix::fs::symlink(&dangling_target, &dangling).unwrap();
        let err = write_atomic(&dangling, b"created").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(!dangling_target.exists());
        assert!(fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(temp_leftovers(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_rename_cleans_up_temp() {
        // Renaming a file over a non-empty directory fails on every platform.
        let dir = temp_dir("fail");
        let target = dir.join("occupied");
        fs::create_dir_all(target.join("child")).unwrap();
        assert!(write_atomic(&target, b"x").is_err());
        assert!(temp_leftovers(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn new_file_matches_umask_default() {
        // A brand-new file ends up with the same mode `fs::write` gives it
        // (0o666 with the umask applied).
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("newperms");
        let file = dir.join("fresh.md");
        let reference = dir.join("reference.md");
        write_atomic(&file, b"hello").unwrap();
        fs::write(&reference, b"hello").unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
        let expected = fs::metadata(&reference).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, expected, "write_atomic should match fs::write mode");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn file_keeps_its_mode_across_saves() {
        // A file with mode 0o600 keeps that mode through repeated saves, and
        // the temporary file written next to it never has a wider mode.
        // A large payload makes the temporary file observable mid-write from
        // another thread.
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering as AO};
        use std::sync::Arc;
        use std::thread;
        use std::time::{Duration, Instant};

        let dir = temp_dir("keepmode");
        let file = dir.join("notes.md");
        fs::write(&file, "old").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

        // Prefix of the temp names create_temp produces.
        let prefix = format!(".notes.md.sparkdown-tmp-{}-", std::process::id());
        let dir_watch = dir.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_w = stop.clone();
        let seen_modes = Arc::new(std::sync::Mutex::new(Vec::<u32>::new()));
        let seen_w = seen_modes.clone();
        let watcher = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !stop_w.load(AO::Relaxed) && Instant::now() < deadline {
                if let Ok(rd) = fs::read_dir(&dir_watch) {
                    for entry in rd.flatten() {
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        if name.starts_with(&prefix) {
                            if let Ok(meta) = entry.metadata() {
                                let m = meta.permissions().mode() & 0o7777;
                                seen_w.lock().unwrap().push(m);
                            }
                        }
                    }
                }
            }
        });

        // A payload large enough to make the write window observable.
        let payload = vec![b'x'; 4 * 1024 * 1024];
        for _ in 0..5 {
            write_atomic(&file, &payload).unwrap();
        }
        stop.store(true, AO::Relaxed);
        watcher.join().unwrap();

        let seen = seen_modes.lock().unwrap().clone();
        for mode in &seen {
            assert_eq!(
                *mode & 0o077,
                0,
                "temporary file had a wider mode than the target: mode={mode:o}"
            );
        }
        // The saved file still has its original mode.
        let final_mode = fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
        assert_eq!(final_mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn private_writes_create_0600_files_in_0700_folders() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private");
        let file = dir.join("a").join("b").join("state.json");
        write_private(&file, b"one").unwrap();
        write_private(&file, b"two").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"two");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);
        assert_eq!(mode(file.parent().unwrap().parent().unwrap()), 0o700);
        assert!(temp_leftovers(file.parent().unwrap()).is_empty());
        // A wider existing file is narrowed by the replace.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&file, b"three").unwrap();
        assert_eq!(mode(&file), 0o600);
        // An existing folder keeps its mode.
        fs::set_permissions(file.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
        write_private(&file, b"four").unwrap();
        assert_eq!(mode(file.parent().unwrap()), 0o755);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn create_private_file_is_0600_when_new() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private-file");
        let file = dir.join("log.txt");
        create_private_file(&file).unwrap().write_all(b"x").unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn user_documents_keep_the_default_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("doc-mode");
        let probe = dir.join("probe");
        fs::write(&probe, "").unwrap();
        let normal = fs::metadata(&probe).unwrap().permissions().mode() & 0o7777;
        let doc = dir.join("notes.md");
        write_atomic(&doc, b"# notes\n").unwrap();
        assert_eq!(
            fs::metadata(&doc).unwrap().permissions().mode() & 0o7777,
            normal
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_owner_rule_matches_the_kernel_rule() {
        // Not sticky, or not writable by everyone: any link is followed.
        assert!(symlink_owner_allowed(0o0777, 0, 2000, 1000));
        assert!(symlink_owner_allowed(0o1755, 0, 2000, 1000));
        // Sticky and writable by everyone: the user's own link, or one of
        // the directory owner's, is followed.
        assert!(symlink_owner_allowed(0o1777, 0, 1000, 1000));
        assert!(symlink_owner_allowed(0o1777, 0, 0, 1000));
        // Another user's link there is not.
        assert!(!symlink_owner_allowed(0o1777, 0, 2000, 1000));
        assert!(!symlink_owner_allowed(0o1777, 1000, 2000, 3000));
    }

    #[cfg(unix)]
    #[test]
    fn own_symlink_in_a_sticky_shared_dir_still_saves() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("sticky-own-link");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o1777)).unwrap();
        let real = dir.join("real.md");
        fs::write(&real, "old").unwrap();
        let link = dir.join("link.md");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        check_symlink_chain(&link).unwrap();
        write_atomic(&link, b"via link").unwrap();
        assert_eq!(fs::read(&real).unwrap(), b"via link");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
