//! Pre-flight evidence travels with the capture for interrupted-session recovery.

use std::io::{self, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

pub(crate) const OBJECTION: &str = "discard-on-objection";

/// Fence recovery while the recorder still owns the capture.
/// The marker contains no meeting content.
pub(crate) fn mark_objection(dir: &Path) -> io::Result<()> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(OBJECTION))
    {
        Ok(file) => file.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    sync_directory(dir)
}

/// Publish a newly created name. The directory fsync is Unix-only, as in the
/// capture WAL; Windows cannot open a directory this way.
fn sync_directory(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

pub(crate) fn remove_capture(dir: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        result => result?,
    }
    // Windows keeps the capture's lock files beside its folder.
    fotw_pipeline::session_lock::remove_leftovers(dir);
    Ok(())
}

const PREFLIGHT: &str = "disclosure-preflight.json";

/// Load the disclosure language for an existing library without initializing one.
pub fn kit_for_library(root: &Path) -> crate::consent::DisclosureKit {
    let kit = crate::consent::DisclosureKit::default();
    if root.parent().unwrap_or(root).join("db.sqlite3").is_file()
        && let Ok(db) = crate::open_library(root)
        && let Ok(days) = crate::retention::configured_meeting_days(&db)
    {
        return kit.with_meeting_days(days);
    }
    kit
}

/// The consent assertion and local retention choice frozen before capture.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preflight {
    /// When the local operator confirmed consent, if they did.
    pub acknowledged_at_ms: Option<i64>,
    /// Explicit whole-meeting lifetime in days.
    pub meeting_days: Option<u32>,
}

impl Preflight {
    pub(crate) fn apply(&self, meeting: &mut fotw_store::NewMeeting) {
        meeting.disclosure_acknowledged_at_ms = self.acknowledged_at_ms;
        meeting.delete_after_ms = self.meeting_days.map(|days| {
            meeting
                .started_at_ms
                .saturating_add(i64::from(days) * 86_400_000)
        });
    }

    pub(crate) fn write(&self, dir: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(self)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(PREFLIGHT))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        sync_directory(dir)
    }

    pub(crate) fn read(dir: &Path) -> fotw_store::Result<Option<Self>> {
        let path = dir.join(PREFLIGHT);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|error| {
                fotw_store::StoreError::InvalidArgument(format!(
                    "invalid recording pre-flight: {error}"
                ))
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(fotw_store::StoreError::Io {
                context: "reading recording pre-flight",
                path,
                source,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use fotw_pipeline::session_lock::{self, SessionLockName};

    #[test]
    fn discarding_a_capture_leaves_no_lock_file_where_it_was() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let mut wal = fotw_pipeline::wal::SessionWal::create(&sessions, 16_000, 1).unwrap();
        wal.write_system(&[0.25; 1_600]).unwrap();
        wal.write_mic(&[0.5; 1_600]).unwrap();
        let dir = wal.finalize().unwrap();
        let id = dir.file_name().unwrap().to_str().unwrap().to_owned();
        // Every owner the capture had took its lock and let go, so on Windows
        // each left a lock file beside the folder.
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        for name in SessionLockName::ALL {
            drop(session_lock::try_lock(&dir, name, &options).unwrap());
            assert!(
                session_lock::path(&dir, name).unwrap().is_file(),
                "{name:?}"
            );
        }

        super::remove_capture(&dir).unwrap();
        let left: Vec<_> = std::fs::read_dir(&sessions)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with(&id))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }
}
