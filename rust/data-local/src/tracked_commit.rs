use crate::{HistoryCheckpoint, SyncHistoryStore, UploadEvidence, file_sha256};
use emusync_domain::sync::{Checkpoint, RemoteState};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) fn record_reconciled(
    history: &SyncHistoryStore,
    evidence: UploadEvidence,
    remote: RemoteState,
    local: PathBuf,
    folder: String,
    name: String,
) -> io::Result<()> {
    if file_sha256(&evidence.path)? != evidence.digest
        || remote
            .sha256
            .as_ref()
            .is_some_and(|hash| !hash.eq_ignore_ascii_case(&evidence.digest))
    {
        return Err(io::Error::other(
            "reconciled upload content could not be verified",
        ));
    }
    let key = history.key(&local, &folder, &name)?;
    history.record(&key, history_checkpoint(evidence.digest.clone(), &remote)?)?;
    set_checked_path_mtime(&local, &evidence.digest, remote.modified)
}

pub(crate) fn set_checked_path_mtime(path: &Path, digest: &str, modified: i128) -> io::Result<()> {
    let mut file = fs::File::open(path)?;
    #[cfg(unix)]
    {
        set_checked_file_mtime(&mut file, digest, modified)
    }
    #[cfg(not(unix))]
    {
        if crate::history::reader_sha256(&mut file)? != digest {
            return Err(io::Error::other("save changed during upload"));
        }
        fs::set_times(
            path,
            fs::FileTimes::new().set_modified(system_time_from_unix_nanos(modified)?),
        )
    }
}

#[cfg(unix)]
pub(crate) fn set_checked_file_mtime(
    file: &mut fs::File,
    digest: &str,
    modified: i128,
) -> io::Result<()> {
    if crate::history::reader_sha256(file)? != digest {
        return Err(io::Error::other("save changed during upload"));
    }
    file.set_times(fs::FileTimes::new().set_modified(system_time_from_unix_nanos(modified)?))
}

/// `nanos` since the Unix epoch as a `SystemTime`; an error when the platform cannot
/// represent it.
fn system_time_from_unix_nanos(nanos: i128) -> io::Result<SystemTime> {
    let magnitude = nanos.unsigned_abs();
    let offset = Duration::new(
        u64::try_from(magnitude / 1_000_000_000).map_err(io::Error::other)?,
        u32::try_from(magnitude % 1_000_000_000).map_err(io::Error::other)?,
    );
    if nanos >= 0 {
        UNIX_EPOCH.checked_add(offset)
    } else {
        UNIX_EPOCH.checked_sub(offset)
    }
    .ok_or_else(|| io::Error::other("modified time out of range"))
}

pub(crate) fn as_checkpoint(c: HistoryCheckpoint) -> io::Result<Checkpoint> {
    let modified = OffsetDateTime::parse(&c.remote_modified_time, &Rfc3339)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        .unix_timestamp_nanos();
    Ok(Checkpoint {
        local_sha256: c.local_sha256,
        remote_id: c.remote_id,
        remote_modified: modified,
        remote_sha256: c.remote_sha256,
        remote_version: c.remote_version,
    })
}

pub(crate) fn history_checkpoint(
    digest: String,
    remote: &RemoteState,
) -> io::Result<HistoryCheckpoint> {
    let modified = OffsetDateTime::from_unix_timestamp_nanos(remote.modified)
        .map_err(io::Error::other)?
        .format(&Rfc3339)
        .map_err(io::Error::other)?;
    Ok(HistoryCheckpoint {
        local_sha256: digest,
        remote_id: remote.id.clone(),
        remote_modified_time: modified,
        remote_sha256: remote.sha256.clone(),
        remote_version: remote.version.clone(),
    })
}

pub(crate) fn text_path(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path is not UTF-8"))
}

#[cfg(all(test, unix))]
mod timestamp_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn replacing_path_after_open_does_not_change_other_file_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("save");
        let moved = dir.path().join("moved");
        let other = dir.path().join("other");
        fs::write(&path, b"abc").unwrap();
        fs::write(&other, b"abc").unwrap();
        fs::set_times(
            &other,
            fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(100)),
        )
        .unwrap();
        let digest = file_sha256(&path).unwrap();
        let mut file = fs::File::open(&path).unwrap();
        fs::rename(&path, &moved).unwrap();
        symlink(&other, &path).unwrap();
        set_checked_file_mtime(&mut file, &digest, 200_000_000_000).unwrap();
        assert_eq!(
            fs::metadata(&other).unwrap().modified().unwrap(),
            UNIX_EPOCH + Duration::from_secs(100)
        );
        assert_eq!(
            fs::metadata(&moved).unwrap().modified().unwrap(),
            UNIX_EPOCH + Duration::from_secs(200)
        );
    }

    // On Unix every time the history accepts is representable, so only a direct call
    // reaches these: the check must still refuse rather than set another time.
    #[test]
    fn unrepresentable_modified_time_is_an_error_and_keeps_the_file_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("save");
        fs::write(&path, b"abc").unwrap();
        let original = UNIX_EPOCH + Duration::from_secs(100);
        fs::set_times(&path, fs::FileTimes::new().set_modified(original)).unwrap();
        let digest = file_sha256(&path).unwrap();
        let cases = [
            i128::MAX,
            i128::MIN,
            (i128::from(u64::MAX) + 1) * 1_000_000_000,
            -(i128::from(u64::MAX) + 1) * 1_000_000_000,
            (i128::from(i64::MAX) + 1) * 1_000_000_000,
            -(i128::from(i64::MAX) + 2) * 1_000_000_000,
        ];
        for modified in cases {
            let mut file = fs::File::open(&path).unwrap();
            assert!(
                set_checked_file_mtime(&mut file, &digest, modified).is_err(),
                "remote time {modified} ns was accepted"
            );
            assert_eq!(
                fs::metadata(&path).unwrap().modified().unwrap(),
                original,
                "remote time {modified} ns"
            );
        }
    }

    #[test]
    fn save_rewritten_in_place_after_open_is_rejected_and_keeps_its_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("save");
        fs::write(&path, b"uploaded").unwrap();
        let digest = file_sha256(&path).unwrap();
        let mut file = fs::File::open(&path).unwrap();
        // The emulator writes to the same inode after the handle was opened.
        fs::write(&path, b"edited by the emulator").unwrap();
        let edited = UNIX_EPOCH + Duration::from_secs(150);
        fs::set_times(&path, fs::FileTimes::new().set_modified(edited)).unwrap();

        assert!(set_checked_file_mtime(&mut file, &digest, 200_000_000_000).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"edited by the emulator");
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), edited);
    }
}
