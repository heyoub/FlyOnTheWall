//! The lock files that guard a session folder, and where each platform keeps them.
//!
//! Each exclusive owner of part of a session (the capture, one leg's canonical
//! transcription input, its coverage journal, a native transcription worker)
//! holds a whole-file [`File::try_lock`] on a small sidecar for as long as it
//! owns that part.
//!
//! On Unix the sidecar lives inside the session folder, as it always has. On
//! Windows a folder cannot be renamed while any file beneath it is open, and
//! retirement renames a session while its leases are held, so there each
//! sidecar sits beside the folder instead:
//!
//! ```text
//! <sessions>/<id>/capture-owner.lock   every platform: marks a capture-clock recording
//! <sessions>/<id>.capture-owner.lock   Windows: the capture lock itself, while held
//! <sessions>/<id>.system.stt16.lock    Windows: likewise for every other lock name
//! ```
//!
//! A sibling file stays on the session's volume, moves with the library, needs
//! no configuration and no hard links, and every scanner of the sessions folder
//! already skips plain files. The capture-owner file inside the folder is
//! evidence as well as a lock: its presence distinguishes a modern capture from
//! a legacy one. Windows still creates it there, but never holds it open.
//!
//! A Windows lock file exists only while it is held. Its holder deletes it on
//! release the way Nix deletes its `<path>.lock` files: write a byte into the
//! file through the still-locked handle, unlink the name, then unlock. An opener
//! that was waiting on the old name and locks it afterwards finds the byte,
//! knows it holds a deleted file, and opens the name again. Without that mark,
//! the waiter and the next opener of the name could each hold the lock. A crash
//! can leave an unheld file behind; the next holder reuses it, or
//! [`sweep_orphans`] removes it once its session folder is gone.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::replay::ReplaySource;

/// Written into a Windows lock file before its name is deleted.
#[cfg(windows)]
const STALE: &[u8] = b"x";

/// How many deleted lock files one acquisition steps past before giving up.
#[cfg(windows)]
const STALE_RETRIES: usize = 8;

/// One lock that guards a session folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionLockName {
    /// Recording and recovery ownership of the capture.
    CaptureOwner,
    /// Sole append ownership of one leg's canonical transcription input.
    Canonical(ReplaySource),
    /// Sole ownership of one leg's coverage journal.
    Coverage(ReplaySource),
    /// A native transcription worker's lease on one leg.
    Native(ReplaySource),
}

impl SessionLockName {
    /// Every lock a session can have.
    pub const ALL: [Self; 7] = [
        Self::CaptureOwner,
        Self::Canonical(ReplaySource::System),
        Self::Canonical(ReplaySource::Mic),
        Self::Coverage(ReplaySource::System),
        Self::Coverage(ReplaySource::Mic),
        Self::Native(ReplaySource::System),
        Self::Native(ReplaySource::Mic),
    ];

    /// The lock's file name inside the session folder.
    #[must_use]
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::CaptureOwner => "capture-owner.lock",
            Self::Canonical(ReplaySource::System) => "system.stt16.lock",
            Self::Canonical(ReplaySource::Mic) => "mic.stt16.lock",
            Self::Coverage(ReplaySource::System) => "system.stt-coverage.jsonl.lock",
            Self::Coverage(ReplaySource::Mic) => "mic.stt-coverage.jsonl.lock",
            Self::Native(ReplaySource::System) => "system.stt-native.lock",
            Self::Native(ReplaySource::Mic) => "mic.stt-native.lock",
        }
    }
}

/// The file that holds `name`'s lock for the session folder `dir`.
///
/// # Errors
///
/// On Windows, `dir` has no final component to name its sibling after.
pub fn path(dir: &Path, name: SessionLockName) -> io::Result<PathBuf> {
    #[cfg(not(windows))]
    {
        Ok(dir.join(name.file_name()))
    }
    #[cfg(windows)]
    {
        let id = dir.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "session folder has no name")
        })?;
        let parent = dir
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut file = id.to_os_string();
        file.push(".");
        file.push(name.file_name());
        Ok(parent.join(file))
    }
}

/// An exclusive lock on part of a session, released on drop.
#[derive(Debug)]
pub struct SessionLock {
    file: File,
    #[cfg(windows)]
    path: PathBuf,
}

impl SessionLock {
    /// The locked handle, for tests that duplicate it the way a spawned child
    /// process can briefly inherit it.
    #[doc(hidden)]
    #[must_use]
    pub const fn file(&self) -> &File {
        &self.file
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        #[cfg(windows)]
        self.delete_held_file();
        // A process spawn may briefly inherit this open file description
        // before exec closes CLOEXEC descriptors. Closing our copy alone can
        // leave flock held by that copy; explicitly release logical ownership.
        let _ = self.file.unlock();
    }
}

#[cfg(windows)]
impl SessionLock {
    /// Mark, then unlink, the file this handle still locks. Only a holder
    /// deletes, so an unmarked file it holds is the one at its name.
    fn delete_held_file(&mut self) {
        use std::io::Write;
        if self.file.write_all(STALE).is_ok() && std::fs::remove_file(&self.path).is_err() {
            // Still the file at the name: leave it usable for the next holder.
            let _ = self.file.set_len(0);
        }
    }
}

/// Take `name`'s lock on the session folder `dir` without waiting, opening its
/// file with `options`. On Windows the file beside the folder is disposable, so
/// it is created whenever it is absent.
///
/// # Errors
///
/// [`io::ErrorKind::WouldBlock`] while another handle holds the lock,
/// [`io::ErrorKind::NotFound`] when the session folder does not exist, and any
/// other failure to open or lock the file.
pub fn try_lock(
    dir: &Path,
    name: SessionLockName,
    options: &OpenOptions,
) -> io::Result<SessionLock> {
    let path = path(dir, name)?;
    #[cfg(not(windows))]
    {
        let file = options.open(path)?;
        file.try_lock().map_err(io::Error::from)?;
        Ok(SessionLock { file })
    }
    #[cfg(windows)]
    {
        // Truncating on open would erase the mark a waiter relies on.
        let mut options = options.clone();
        options.write(true).create(true).truncate(false);
        for _ in 0..STALE_RETRIES {
            // Inside the folder, a missing session fails the open. Keep that.
            if !std::fs::metadata(dir)?.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "session is not a folder",
                ));
            }
            let file = options.open(&path)?;
            file.try_lock().map_err(io::Error::from)?;
            if file.metadata()?.len() == 0 {
                return Ok(SessionLock { file, path });
            }
            // Its holder deleted it after we opened it. Open the name again.
            let _ = file.unlock();
        }
        Err(io::Error::other("session lock file keeps being deleted"))
    }
}

/// Create the capture's lock together with the in-folder marker that records
/// the capture was made under it. Fails if the marker already exists.
pub(crate) fn create_marked(dir: &Path, name: SessionLockName) -> io::Result<SessionLock> {
    let mut marker = OpenOptions::new();
    marker.read(true).write(true).create_new(true);
    #[cfg(not(windows))]
    {
        // The marker is the lock file.
        try_lock(dir, name, &marker)
    }
    #[cfg(windows)]
    {
        // Lock first, so a recoverer that sees the marker finds it held.
        let mut existing = OpenOptions::new();
        existing.read(true).write(true);
        let lock = try_lock(dir, name, &existing)?;
        drop(marker.open(dir.join(name.file_name()))?);
        Ok(lock)
    }
}

/// Remove lock files that processes which died holding them left beside the
/// folders in `sessions_root`, once their session folder is gone. Unix keeps
/// lock files inside the session folder, so there is nothing to do there.
pub fn sweep_orphans(sessions_root: &Path) {
    #[cfg(not(windows))]
    let _ = sessions_root;
    #[cfg(windows)]
    {
        let Ok(entries) = std::fs::read_dir(sessions_root) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            let file_name = entry.file_name();
            let Some(session) = file_name.to_str().and_then(owning_session) else {
                continue;
            };
            // A live session's holder deletes its own file; leave those alone.
            if !matches!(
                std::fs::symlink_metadata(sessions_root.join(session)),
                Err(error) if error.kind() == io::ErrorKind::NotFound
            ) {
                continue;
            }
            let path = entry.path();
            let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
                continue;
            };
            if file.try_lock().is_err() {
                continue;
            }
            // Delete by name only while holding the unmarked file at the name.
            if file.metadata().is_ok_and(|meta| meta.len() == 0) {
                drop(SessionLock { file, path });
            } else {
                let _ = file.unlock();
            }
        }
    }
}

/// The session a lock file beside its folder belongs to.
#[cfg(windows)]
fn owning_session(file_name: &str) -> Option<&str> {
    SessionLockName::ALL
        .iter()
        .find_map(|name| file_name.strip_suffix(name.file_name())?.strip_suffix('.'))
        .filter(|session| !session.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use crate::replay::ReplaySource::{Mic, System};
    #[cfg(windows)]
    use SessionLockName::{CaptureOwner, Coverage, Native};

    fn read_write() -> OpenOptions {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        options
    }

    fn session(root: &Path, id: &str) -> PathBuf {
        let dir = root.join(id);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("system.pcm"), [0; 64]).unwrap();
        dir
    }

    #[test]
    fn a_held_session_lock_refuses_a_second_holder_until_released() {
        let root = tempfile::tempdir().unwrap();
        let dir = session(root.path(), "s");
        for name in SessionLockName::ALL {
            let held = try_lock(&dir, name, &read_write()).unwrap();
            let second = try_lock(&dir, name, &read_write()).unwrap_err();
            assert_eq!(second.kind(), io::ErrorKind::WouldBlock, "{name:?}");
            drop(held);
            drop(try_lock(&dir, name, &read_write()).unwrap());
        }
    }

    #[test]
    fn no_lock_is_taken_or_created_for_a_missing_session() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("gone");
        for name in SessionLockName::ALL {
            let error = try_lock(&dir, name, &read_write()).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound, "{name:?}");
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_keeps_every_lock_file_inside_the_session_folder() {
        let root = tempfile::tempdir().unwrap();
        let dir = session(root.path(), "s");
        for name in SessionLockName::ALL {
            assert_eq!(path(&dir, name).unwrap(), dir.join(name.file_name()));
            drop(try_lock(&dir, name, &read_write()).unwrap());
            // Released lock files stay where they always were.
            assert!(dir.join(name.file_name()).is_file(), "{name:?}");
        }
        sweep_orphans(root.path());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn windows_keeps_every_lock_file_beside_the_session_folder() {
        let dir = Path::new(r"C:\library\sessions\s");
        assert_eq!(
            path(dir, CaptureOwner).unwrap(),
            Path::new(r"C:\library\sessions\s.capture-owner.lock")
        );
        for name in SessionLockName::ALL {
            let lock = path(dir, name).unwrap();
            assert!(!lock.starts_with(dir), "{name:?}");
            assert_eq!(lock.parent(), dir.parent());
            let file_name = lock.file_name().unwrap().to_str().unwrap();
            assert_eq!(owning_session(file_name), Some("s"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_session_folder_renames_while_every_lock_on_it_is_held() {
        let root = tempfile::tempdir().unwrap();
        let dir = session(root.path(), "s");
        let held: Vec<_> = SessionLockName::ALL
            .into_iter()
            .map(|name| try_lock(&dir, name, &read_write()).unwrap())
            .collect();
        let retired = root.path().join("s.retired");
        std::fs::rename(&dir, &retired).unwrap();
        drop(held);
        // Each lock deleted its own file on release.
        let left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(left, [retired]);
    }

    #[cfg(windows)]
    #[test]
    fn a_released_lock_file_is_marked_for_anyone_still_waiting_on_it() {
        use std::fs::TryLockError;
        let root = tempfile::tempdir().unwrap();
        let dir = session(root.path(), "s");
        let lock_path = path(&dir, Native(Mic)).unwrap();
        let held = try_lock(&dir, Native(Mic), &read_write()).unwrap();
        // An opener that reached the name before the release.
        let waiting = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        assert!(matches!(waiting.try_lock(), Err(TryLockError::WouldBlock)));
        drop(held);
        assert!(!lock_path.exists());
        // The next holder gets a fresh file at the name, while the waiter can
        // still lock the deleted one. Only the mark tells the waiter it lost.
        let next = try_lock(&dir, Native(Mic), &read_write()).unwrap();
        waiting.try_lock().unwrap();
        assert_ne!(waiting.metadata().unwrap().len(), 0);
        assert_eq!(next.file().metadata().unwrap().len(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn a_marked_lock_file_is_never_accepted_as_the_lock() {
        let root = tempfile::tempdir().unwrap();
        let dir = session(root.path(), "s");
        let lock_path = path(&dir, Coverage(Mic)).unwrap();
        std::fs::write(&lock_path, STALE).unwrap();
        assert!(try_lock(&dir, Coverage(Mic), &read_write()).is_err());
        std::fs::remove_file(lock_path).unwrap();
        assert!(try_lock(&dir, Coverage(Mic), &read_write()).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn the_sweep_removes_only_unheld_lock_files_of_vanished_sessions() {
        let root = tempfile::tempdir().unwrap();
        let live = session(root.path(), "live");
        let gone = root.path().join("gone");
        let busy = root.path().join("busy");
        // What processes that died holding their locks leave behind.
        let leftovers = [
            path(&live, CaptureOwner).unwrap(),
            path(&gone, CaptureOwner).unwrap(),
            path(&gone, Coverage(System)).unwrap(),
            path(&busy, Native(System)).unwrap(),
        ];
        for leftover in &leftovers {
            std::fs::write(leftover, b"").unwrap();
        }
        // A process still holding a lock on a session that is already gone.
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&leftovers[3])
            .unwrap();
        holder.try_lock().unwrap();
        let unrelated = [
            root.path().join("notes.lock"),
            root.path().join("gone.unknown.lock"),
            root.path().join(".capture-owner.lock"),
        ];
        for file in &unrelated {
            std::fs::write(file, b"").unwrap();
        }

        sweep_orphans(root.path());

        assert!(leftovers[0].is_file(), "a live session keeps its lock file");
        assert!(!leftovers[1].exists());
        assert!(!leftovers[2].exists());
        assert!(leftovers[3].is_file(), "a held lock file is its holder's");
        for file in &unrelated {
            assert!(file.is_file(), "{}", file.display());
        }
        drop(holder);
    }
}
