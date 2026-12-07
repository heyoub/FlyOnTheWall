//! Durable capture-clock evidence, independent of transcription and native Stop.
use crate::session_lock::{self, SessionLock, SessionLockName};
use crate::wal::TrackFormat;
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

/// One fsynced raw-audio prefix on the original recording clock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureCheckpoint {
    /// File schema, currently one.
    pub schema: u32,
    /// Original directory/manifest identity.
    pub session_id: String,
    /// Original declared recording start; never recovery time.
    pub started_at_ms: u64,
    /// Observed offset, frozen by the first Stop request.
    pub elapsed_ms: u64,
    /// A Stop request froze the clock. This does not prove native Stop/cleanup.
    pub stop_requested: bool,
    /// Durable system PCM16 bytes at this checkpoint.
    pub system_bytes: u64,
    /// Durable microphone PCM16 bytes at this checkpoint.
    pub mic_bytes: u64,
    /// Exact archived system format.
    pub system_format: TrackFormat,
    /// Exact archived microphone format, if present.
    pub mic_format: Option<TrackFormat>,
}
/// A checkpoint plus any retained audio not covered by its clock evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureSnapshot {
    /// The last complete checkpoint.
    pub checkpoint: CaptureCheckpoint,
    /// System bytes beyond the checkpoint; never silently discarded.
    pub system_tail_bytes: u64,
    /// Microphone bytes beyond the checkpoint; never silently discarded.
    pub mic_tail_bytes: u64,
}
impl CaptureSnapshot {
    /// Exact Stop-request clock when retained raw bytes or a verified complete
    /// archive account for exactly the checkpointed audio.
    pub fn frozen_capture_clock(&self) -> Option<(u64, u64)> {
        if !self.checkpoint.stop_requested
            || self.system_tail_bytes != 0
            || self.mic_tail_bytes != 0
        {
            return None;
        }
        Some((
            self.checkpoint.started_at_ms,
            self.checkpoint
                .started_at_ms
                .checked_add(self.checkpoint.elapsed_ms)?,
        ))
    }
}
/// Exclusive recording/recovery ownership. A timeout cannot revoke this lease.
#[derive(Debug)]
pub struct CaptureOwner {
    _lock: SessionLock,
    dir: PathBuf,
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn ordinary(path: &Path) -> io::Result<()> {
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(invalid("capture evidence must be an ordinary file"));
    }
    Ok(())
}
impl CaptureOwner {
    pub(crate) fn create(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            _lock: session_lock::create_marked(dir, SessionLockName::CaptureOwner)?,
            dir: dir.to_owned(),
        })
    }
    /// Acquire an existing writer's lease; never manufacture proof for legacy WALs.
    pub fn recover(dir: &Path) -> io::Result<Self> {
        if !std::fs::symlink_metadata(dir)?.file_type().is_dir() {
            return Err(invalid("capture directory is not an ordinary directory"));
        }
        // The marker inside the folder is the proof, on every platform; the
        // lock itself may be kept elsewhere (see `session_lock`).
        ordinary(&dir.join(SessionLockName::CaptureOwner.file_name()))?;
        let lock = session_lock::try_lock(
            dir,
            SessionLockName::CaptureOwner,
            OpenOptions::new().read(true).write(true),
        )?;
        Ok(Self {
            _lock: lock,
            dir: dir.to_owned(),
        })
    }
    /// Read bounded clock evidence while owning the recording. Retired PCM
    /// requires a complete, verified archive with matching original frame counts.
    pub fn snapshot(&self) -> io::Result<CaptureSnapshot> {
        let path = self.dir.join("capture-clock.json");
        ordinary(&path)?;
        let mut bytes = Vec::new();
        File::open(path)?.take(8193).read_to_end(&mut bytes)?;
        if bytes.len() > 8192 {
            return Err(invalid("capture checkpoint exceeds size bound"));
        }
        let checkpoint: CaptureCheckpoint = serde_json::from_slice(&bytes)?;
        ordinary(&self.dir.join("manifest.json"))?;
        let manifest = crate::wal::read_manifest(&self.dir)?;
        if checkpoint.schema != 1
            || checkpoint.session_id != manifest.id
            || self.dir.file_name().and_then(|s| s.to_str()) != Some(checkpoint.session_id.as_str())
            || checkpoint.started_at_ms != manifest.started_at_ms
            || Some(checkpoint.system_format) != manifest.system_format
            || checkpoint.mic_format != manifest.mic_format
            || checkpoint
                .started_at_ms
                .checked_add(checkpoint.elapsed_ms)
                .is_none()
        {
            return Err(invalid(
                "capture checkpoint does not match original manifest",
            ));
        }
        let tail = |name: &str,
                    opus: &str,
                    count: u64,
                    format: Option<TrackFormat>,
                    encoded: Option<&crate::wal::EncodedTrack>|
         -> io::Result<u64> {
            if let Some(format) = format {
                if format.sample_rate_hz == 0
                    || format.channels == 0
                    || !count.is_multiple_of(u64::from(format.channels) * 2)
                {
                    return Err(invalid("invalid checkpoint PCM format or alignment"));
                }
            } else if count != 0 {
                return Err(invalid("checkpoint audio has no declared format"));
            }
            let path = self.dir.join(name);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_file() => {
                    return metadata
                        .len()
                        .checked_sub(count)
                        .ok_or_else(|| invalid("checkpointed audio has been truncated"));
                }
                Ok(_) => return Err(invalid("capture evidence must be an ordinary file")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let track = encoded.ok_or_else(|| invalid("retired PCM has no completed archive"))?;
            if track.pcm_bytes != count {
                return Err(invalid("archive does not match checkpointed source"));
            }
            crate::wal::verify_encoded_track(&self.dir, opus, track, format)?;
            Ok(0)
        };
        let system_tail_bytes = tail(
            "system.pcm",
            "system.opus",
            checkpoint.system_bytes,
            Some(checkpoint.system_format),
            manifest.encoded.as_ref().map(|e| &e.system),
        )?;
        let mic_tail_bytes = tail(
            "mic.pcm",
            "mic.opus",
            checkpoint.mic_bytes,
            checkpoint.mic_format,
            manifest.encoded.as_ref().map(|e| &e.mic),
        )?;
        Ok(CaptureSnapshot {
            checkpoint,
            system_tail_bytes,
            mic_tail_bytes,
        })
    }
    pub(crate) fn publish(&self, checkpoint: &CaptureCheckpoint) -> io::Result<()> {
        // A stale temporary file from an interrupted publisher is owned by this
        // same exclusive lease; it is never evidence on its own.
        let temp = self.dir.join("capture-clock.json.tmp");
        match std::fs::remove_file(&temp) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&serde_json::to_vec(checkpoint)?)?;
        file.sync_all()?;
        std::fs::rename(temp, self.dir.join("capture-clock.json"))?;
        #[cfg(unix)]
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod marker_tests {
    use super::*;
    use crate::wal::{SessionWal, archive_owner};

    #[test]
    fn a_new_capture_marks_its_folder_and_holds_ownership_until_released() {
        let root = tempfile::tempdir().unwrap();
        let wal = SessionWal::create(root.path(), 16_000, 1).unwrap();
        let dir = wal.dir().to_owned();
        // Every platform reads this marker as "a capture-clock writer made this".
        let marker = std::fs::symlink_metadata(dir.join("capture-owner.lock")).unwrap();
        assert!(marker.file_type().is_file());
        assert_eq!(
            archive_owner(&dir).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(wal);
        assert!(archive_owner(&dir).unwrap().is_some());
        assert!(dir.join("capture-owner.lock").is_file());
    }

    #[test]
    fn a_capture_without_its_marker_is_legacy() {
        let root = tempfile::tempdir().unwrap();
        let dir = SessionWal::create(root.path(), 16_000, 1)
            .unwrap()
            .finalize()
            .unwrap();
        std::fs::remove_file(dir.join("capture-owner.lock")).unwrap();
        assert!(archive_owner(&dir).unwrap().is_none());
        let error = CaptureOwner::recover(&dir).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!dir.join("capture-owner.lock").exists());
    }

    #[cfg(windows)]
    #[test]
    fn a_lock_file_left_beside_the_folder_never_marks_a_capture() {
        let root = tempfile::tempdir().unwrap();
        let dir = SessionWal::create(root.path(), 16_000, 1)
            .unwrap()
            .finalize()
            .unwrap();
        std::fs::remove_file(dir.join("capture-owner.lock")).unwrap();
        // What a process that died holding the capture lock leaves behind.
        let leftover = session_lock::path(&dir, SessionLockName::CaptureOwner).unwrap();
        std::fs::write(&leftover, b"").unwrap();
        assert!(archive_owner(&dir).unwrap().is_none());
        assert!(CaptureOwner::recover(&dir).is_err());
        assert!(leftover.is_file());
    }

    #[cfg(windows)]
    #[test]
    fn windows_never_holds_the_marker_open() {
        let root = tempfile::tempdir().unwrap();
        let dir = SessionWal::create(root.path(), 16_000, 1)
            .unwrap()
            .finalize()
            .unwrap();
        let owner = CaptureOwner::recover(&dir).unwrap();
        // The folder renames while its capture is owned, marker and all.
        let moved = root.path().join("moved");
        std::fs::rename(&dir, &moved).unwrap();
        assert!(moved.join("capture-owner.lock").is_file());
        drop(owner);
        // The released lock took its own file with it.
        let left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(left, [moved]);
    }
}
