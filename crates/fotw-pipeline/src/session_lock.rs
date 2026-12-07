//! The lock files that guard a session folder, and where each platform keeps them.
//!
//! Each exclusive owner of part of a session (the capture, one leg's canonical
//! transcription input, its coverage journal, a native transcription worker)
//! holds a whole-file [`File::try_lock`] on a small lock file for as long as it
//! owns that part. The lock file's contents never mean anything.
//!
//! On Unix every lock file lives inside the session folder, as it always has.
//! On Windows a folder cannot be renamed while any file beneath it is open, and
//! retirement renames a session while it still holds that session's locks, so
//! there each lock file sits beside the folder instead:
//!
//! ```text
//! <sessions>/<id>/capture-owner.lock   every platform: says the capture has a capture clock
//! <sessions>/<id>.capture-owner.lock   Windows: the capture lock
//! <sessions>/<id>.system.stt16.lock    Windows: likewise for every other lock name
//! ```
//!
//! A file beside the folder stays on the session's volume, moves with the
//! library, needs no configuration and no hard links, and every scanner of the
//! sessions folder already skips plain files. The `capture-owner.lock` inside
//! the folder is evidence as well as a lock: its presence tells a capture-clock
//! recording from a legacy one. Windows still creates it there, never holds it
//! open, and never treats the file beside the folder as that evidence.
//!
//! # When a Windows lock file is deleted
//!
//! Lock files persist. A name is unlinked only by a process that holds the lock
//! on the file it opened at that name *and* has seen the session folder gone
//! (`symlink_metadata` reports `NotFound`). The unlink is by name, so a
//! releaser or sweeper can remove a newer file at that name that it does not
//! hold: one an acquirer created after the folder went. That is harmless. The
//! folder never comes back, so the newer file's opener sees it gone once it has
//! locked, and is refused too; no lock on that file ever guards anything.
//!
//! - acquire: the folder must exist, then open the name (creating it), lock it,
//!   and look at the folder again. If it has gone, remove the name, unlock, and
//!   report `NotFound`.
//! - release: if the folder has gone, remove the name, then unlock; otherwise
//!   just unlock.
//! - retirement renames the folder while holding its locks, so releasing them
//!   removes their names, and [`remove_leftovers`] then removes any other
//!   unheld lock file left for that folder.
//! - [`sweep_orphans`] does the same at startup for every folder that has gone.
//!
//! A file a dead holder left at a name, with any contents, is simply locked by
//! the next acquirer: the operating system released the dead holder's lock.
//!
//! # Why two processes never both hold one lock
//!
//! Opening with create is atomic, so until a name is first unlinked every
//! acquirer opens the same file. Two holders would need two different files at
//! one name: a waiter still holding the old file after its name was unlinked,
//! and a new file created at the name afterwards. Unlinking needs the folder
//! gone, and a holder sees the folder present after it has locked its file,
//! which is later than that creation, so the folder would have to come back.
//! Session ids are reserved with
//! [`std::fs::create_dir`], which fails if the path exists, from
//! `{ms}-{pid}-{serial}` names (`wal::reserve_session_dir`). A folder only
//! leaves by being renamed to `<id>.retired`, which is then removed, or by
//! being deleted. Nothing renames anything back, and reconstruction works
//! inside a folder that already exists. An id could only recur if the clock
//! repeats a millisecond (set back, or unreadable and read as 0), the process
//! id is reused, and the serial matches, or if a person restores a session
//! folder from a backup while a waiter still holds the old file. Either is
//! outside this protocol.
//!
//! The interleavings that matter:
//!
//! - A waiter opened the name before a holder that saw the folder gone
//!   unlinked it. The waiter then locks the unlinked file, sees the folder
//!   gone, and reports `NotFound` instead of holding it.
//! - An acquirer passed the first folder check just before retirement renamed
//!   the folder. It may create a fresh file at the name; after locking, it sees
//!   the folder gone, removes that file, and reports `NotFound`. If the retirer
//!   still holds the lock it reports `WouldBlock`, as Unix does in that race.
//! - A sweep and an acquirer race on a gone folder. Every acquirer fails once
//!   the folder is gone, so whichever of them unlinks the name, nobody holds a
//!   lock on it afterwards.
//! - Death at any step leaves either nothing, or an unheld file at a name.
//!   While the folder exists the next acquirer locks that file. Once the
//!   folder is gone the retirer's cleanup or the next startup sweep removes it.
//!
//! Nothing depends on an unlinked name disappearing while another handle still
//! has the file open. The Windows tests (on NTFS) show only that such a name
//! no longer reports as existing and that the handle's holder is refused.
//! Filesystems that keep a deleted name until its last handle closes (FAT,
//! exFAT, some network shares) make opening it fail with `PermissionDenied`
//! meanwhile. That can only happen to a name whose folder has gone, so an
//! acquirer that fails to open checks the folder again and reports `NotFound`.
//! This has not been tested on such filesystems.
//!
//! None of this is about surviving power loss: these files carry no data, and a
//! lock is released when the process holding it exits.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::replay::ReplaySource;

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
/// On Windows, `dir` cannot be made absolute or is a filesystem root.
pub fn path(dir: &Path, name: SessionLockName) -> io::Result<PathBuf> {
    #[cfg(not(windows))]
    {
        Ok(dir.join(name.file_name()))
    }
    #[cfg(windows)]
    {
        beside(dir, name)
    }
}

/// Where Windows keeps `name`'s lock file for `dir`: beside the folder, named
/// after it.
pub(crate) fn beside(dir: &Path, name: SessionLockName) -> io::Result<PathBuf> {
    // `absolute` never touches the disk. On Windows it resolves `.` and `..`
    // (a verbatim `\\?\` path is returned as given), so they still name a
    // folder. On Unix it keeps `..`, and a path ending in one has no name and
    // is refused below.
    let dir = std::path::absolute(dir)?;
    let (Some(parent), Some(id)) = (dir.parent(), dir.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "session folder has no name",
        ));
    };
    let mut file = id.to_os_string();
    file.push(".");
    file.push(name.file_name());
    Ok(parent.join(file))
}

/// Whether the session folder has gone. Only `NotFound` counts.
fn gone(dir: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(dir),
        Err(error) if error.kind() == io::ErrorKind::NotFound
    )
}

/// An exclusive lock on part of a session, released on drop.
#[derive(Debug)]
pub struct SessionLock {
    file: File,
    /// The absolute session folder, and the lock file beside it.
    #[cfg(windows)]
    dir: PathBuf,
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
        // Unlink only while still holding the lock, and only once the folder
        // has gone (see the module documentation).
        #[cfg(windows)]
        if gone(&self.dir) {
            let _ = std::fs::remove_file(&self.path);
        }
        // A process spawn may briefly inherit this open file description
        // before exec closes CLOEXEC descriptors. Closing our copy alone can
        // leave flock held by that copy; explicitly release logical ownership.
        let _ = self.file.unlock();
    }
}

/// Take `name`'s lock on the session folder `dir` without waiting, opening its
/// file with `options`. On Windows the file beside the folder is created
/// whenever it is absent.
///
/// # Errors
///
/// [`io::ErrorKind::WouldBlock`] while another handle holds the lock,
/// [`io::ErrorKind::NotFound`] when the session folder does not exist or goes
/// away meanwhile, and any other failure to open or lock the file.
pub fn try_lock(
    dir: &Path,
    name: SessionLockName,
    options: &OpenOptions,
) -> io::Result<SessionLock> {
    #[cfg(not(windows))]
    {
        let file = options.open(path(dir, name)?)?;
        file.try_lock().map_err(io::Error::from)?;
        Ok(SessionLock { file })
    }
    #[cfg(windows)]
    {
        let (dir, path, file) = open_beside(dir, name, options)?;
        claim(dir, path, file)
    }
}

/// The first half of a Windows acquisition: open the name while the folder
/// exists.
#[cfg(windows)]
fn open_beside(
    dir: &Path,
    name: SessionLockName,
    options: &OpenOptions,
) -> io::Result<(PathBuf, PathBuf, File)> {
    let dir = std::path::absolute(dir)?;
    // Creating a lock file needs the folder; unlinking one needs it gone.
    if !std::fs::metadata(&dir)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "session is not a folder",
        ));
    }
    let path = beside(&dir, name)?;
    let mut options = options.clone();
    options.write(true).create(true);
    match options.open(&path) {
        Ok(file) => Ok((dir, path, file)),
        // A name is deleted only after its folder has gone, so one that cannot
        // be opened because it is still pending deletion means the folder went
        // away after the check above.
        Err(_) if gone(&dir) => Err(io::ErrorKind::NotFound.into()),
        Err(error) => Err(error),
    }
}

/// The second half: lock what was opened, then make sure the folder is still
/// there. If it has gone, the file may be one whose name was unlinked after we
/// opened it, so the lock is not ours to keep.
#[cfg(windows)]
fn claim(dir: PathBuf, path: PathBuf, file: File) -> io::Result<SessionLock> {
    file.try_lock().map_err(io::Error::from)?;
    let lock = SessionLock { file, dir, path };
    if gone(&lock.dir) {
        // Dropping removes the name, then unlocks.
        drop(lock);
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok(lock)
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
        let lock = try_lock(dir, name, OpenOptions::new().read(true).write(true))?;
        drop(marker.open(dir.join(name.file_name()))?);
        Ok(lock)
    }
}

/// After the session folder `dir` has gone, remove every lock file a Windows
/// process left beside it that nobody holds. Retirement calls this right after
/// releasing its own locks. Unix never creates these files, so on a library
/// that has only been used on Unix there is nothing to remove.
pub fn remove_leftovers(dir: &Path) {
    if !gone(dir) {
        return;
    }
    for name in SessionLockName::ALL {
        if let Ok(path) = beside(dir, name) {
            remove_abandoned(dir, &path);
        }
    }
}

/// Remove lock files left beside folders in `sessions_root` whose folder has
/// gone, for example by a process that died between a retirement's rename and
/// its cleanup. Only exact lock-file names count; held files are left to their
/// holder, which removes them on release.
pub fn sweep_orphans(sessions_root: &Path) {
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
        let dir = sessions_root.join(session);
        if gone(&dir) {
            remove_abandoned(&dir, &entry.path());
        }
    }
}

/// Lock `path`, then unlink it only if its folder `dir` has gone.
fn remove_abandoned(dir: &Path, path: &Path) {
    let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
        return;
    };
    if file.try_lock().is_err() {
        return;
    }
    if gone(dir) {
        let _ = std::fs::remove_file(path);
    }
    let _ = file.unlock();
}

/// The session a lock file beside its folder belongs to.
fn owning_session(file_name: &str) -> Option<&str> {
    SessionLockName::ALL
        .iter()
        .find_map(|name| file_name.strip_suffix(name.file_name())?.strip_suffix('.'))
        .filter(|session| !session.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::ReplaySource::{Mic, System};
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

    #[test]
    fn a_lock_file_a_dead_holder_left_is_acquirable_whatever_it_contains() {
        let root = tempfile::tempdir().unwrap();
        let dir = session(root.path(), "s");
        let contents: [&[u8]; 7] = [b"", b"x", b"\0", b"stale lock", &[0xff; 4096], b"x", b"\n"];
        for (name, contents) in SessionLockName::ALL.into_iter().zip(contents) {
            let file = path(&dir, name).unwrap();
            std::fs::write(&file, contents).unwrap();
            drop(try_lock(&dir, name, &read_write()).unwrap());
            // The folder is still there, so the file stays for the next holder.
            assert!(file.is_file(), "{name:?}");
            drop(try_lock(&dir, name, &read_write()).unwrap());
        }
    }

    #[test]
    fn a_session_folder_named_dot_or_dot_dot_still_resolves_its_lock_files() {
        let here = std::env::current_dir().unwrap();
        for dir in [PathBuf::from("."), here.join("child").join("..")] {
            let lock = path(&dir, CaptureOwner).unwrap();
            #[cfg(windows)]
            assert_eq!(
                lock,
                here.parent().unwrap().join(format!(
                    "{}.capture-owner.lock",
                    here.file_name().unwrap().to_str().unwrap()
                ))
            );
            #[cfg(not(windows))]
            assert_eq!(lock, dir.join("capture-owner.lock"));
        }
    }

    #[test]
    fn the_sweep_removes_only_unheld_lock_files_of_vanished_sessions() {
        let root = tempfile::tempdir().unwrap();
        let live = session(root.path(), "live");
        let vanished = root.path().join("vanished");
        let busy = root.path().join("busy");
        // What processes that died holding their locks leave behind.
        let leftovers = [
            beside(&live, CaptureOwner).unwrap(),
            beside(&vanished, CaptureOwner).unwrap(),
            beside(&vanished, Coverage(System)).unwrap(),
            beside(&busy, Native(Mic)).unwrap(),
        ];
        for leftover in &leftovers {
            std::fs::write(leftover, b"left by a dead holder").unwrap();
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
            root.path().join("vanished.unknown.lock"),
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
        std::fs::remove_file(&leftovers[3]).unwrap();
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
        // The folder has gone, so each lock removed its own file on release.
        let left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(left, [retired]);
    }

    #[cfg(windows)]
    #[test]
    fn an_acquirer_whose_folder_vanished_gets_not_found_and_leaves_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        let dir = session(root.path(), "s");
        // It passed the folder check and created the file, then retirement
        // renamed the folder before it locked.
        let (absolute, file_path, file) = open_beside(&dir, Coverage(Mic), &read_write()).unwrap();
        assert!(file_path.is_file());
        std::fs::rename(&dir, root.path().join("s.retired")).unwrap();

        let error = claim(absolute, file_path.clone(), file).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!file_path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn a_waiter_left_holding_an_unlinked_lock_file_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = session(root.path(), "s");
        let held = try_lock(&dir, Native(System), &read_write()).unwrap();
        // It opened the name while the lock was held.
        let (absolute, file_path, waiting) =
            open_beside(&dir, Native(System), &read_write()).unwrap();
        std::fs::rename(&dir, root.path().join("s.retired")).unwrap();
        // The holder sees the folder gone, unlinks the name, then unlocks.
        drop(held);
        assert!(!file_path.exists());

        let error = claim(absolute, file_path.clone(), waiting).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!file_path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn two_acquirers_never_both_hold_a_lock_while_its_folder_exists() {
        let root = tempfile::tempdir().unwrap();
        let dir = session(root.path(), "s");
        let held = try_lock(&dir, Coverage(System), &read_write()).unwrap();
        // It opened the name while the lock was held.
        let (absolute, file_path, waiting) =
            open_beside(&dir, Coverage(System), &read_write()).unwrap();
        drop(held);
        let next = try_lock(&dir, Coverage(System), &read_write()).unwrap();

        // Both opened the one file at the name, so only one can lock it.
        let error = claim(absolute, file_path.clone(), waiting).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(file_path.is_file());
        drop(next);
    }
}
