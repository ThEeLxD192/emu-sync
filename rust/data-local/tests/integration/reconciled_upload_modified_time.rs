//! The remote modification time that reconciling an upload gives the local save.

use emusync_data_local::{SyncHistoryStore, TrackedFileSync, UploadEvidence, file_sha256};
use emusync_domain::sync::RemoteState;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const UPLOADED_CONTENT: &[u8] = b"uploaded save";
const SAVE_TIME_BEFORE_RECONCILIATION_SECONDS: u64 = 1_600_000_000;

/// A local save whose upload snapshot is kept apart, as a recovery entry keeps it.
struct UploadedSave {
    _directory: tempfile::TempDir,
    save: PathBuf,
    snapshot: PathBuf,
    sync: TrackedFileSync<()>,
}

impl UploadedSave {
    fn new(save_content: &[u8]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let save = directory.path().join("save.dat");
        let snapshot = directory.path().join("snapshot.dat");
        fs::write(&save, save_content).unwrap();
        fs::write(&snapshot, UPLOADED_CONTENT).unwrap();
        fs::set_times(
            &save,
            fs::FileTimes::new().set_modified(
                UNIX_EPOCH + Duration::from_secs(SAVE_TIME_BEFORE_RECONCILIATION_SECONDS),
            ),
        )
        .unwrap();
        let history = SyncHistoryStore::new(&directory.path().join("config.json")).unwrap();
        Self {
            _directory: directory,
            save,
            snapshot,
            sync: TrackedFileSync::new((), Arc::new(history)),
        }
    }

    async fn reconcile(&self, remote_modified: i128) -> io::Result<()> {
        let digest = file_sha256(&self.snapshot).unwrap();
        self.sync
            .record_reconciled_upload(
                UploadEvidence::recovered(self.snapshot.clone(), digest.clone()),
                RemoteState {
                    id: "remote-id".into(),
                    modified: remote_modified,
                    sha256: Some(digest),
                    version: Some("2".into()),
                },
                self.save.to_str().unwrap(),
                "folder",
                "save.dat",
            )
            .await
    }

    fn save_modified_time(&self) -> SystemTime {
        modified_time(&self.save)
    }
}

fn modified_time(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn save_time_before_reconciliation() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(SAVE_TIME_BEFORE_RECONCILIATION_SECONDS)
}

// Multiples of 100 ns, the precision of NTFS, so the expectations hold on every platform.
#[tokio::test]
async fn reconciled_upload_gives_the_save_the_exact_subsecond_remote_time() {
    let uploaded = UploadedSave::new(UPLOADED_CONTENT);

    uploaded.reconcile(1_700_000_000_123_456_700).await.unwrap();

    assert_eq!(
        uploaded.save_modified_time(),
        UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_700)
    );
    assert_eq!(fs::read(&uploaded.save).unwrap(), UPLOADED_CONTENT);
}

#[tokio::test]
async fn reconciled_upload_gives_the_save_a_remote_time_before_the_epoch() {
    let uploaded = UploadedSave::new(UPLOADED_CONTENT);

    uploaded.reconcile(-1_500_000_000).await.unwrap();

    assert_eq!(
        uploaded.save_modified_time(),
        UNIX_EPOCH - Duration::from_millis(1_500)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn reconciled_upload_keeps_nanosecond_boundaries_on_both_sides_of_the_epoch() {
    let cases = [
        (
            1_700_000_000_999_999_999,
            UNIX_EPOCH + Duration::new(1_700_000_000, 999_999_999),
        ),
        (-1, UNIX_EPOCH - Duration::from_nanos(1)),
        (-999_999_999, UNIX_EPOCH - Duration::new(0, 999_999_999)),
        (-1_000_000_001, UNIX_EPOCH - Duration::new(1, 1)),
        (0, UNIX_EPOCH),
    ];
    for (remote_modified, expected) in cases {
        let uploaded = UploadedSave::new(UPLOADED_CONTENT);
        uploaded.reconcile(remote_modified).await.unwrap();
        assert_eq!(
            uploaded.save_modified_time(),
            expected,
            "remote time {remote_modified} ns"
        );
    }
}

#[tokio::test]
async fn reconciled_upload_of_a_save_edited_after_its_snapshot_fails_and_keeps_its_time() {
    let uploaded = UploadedSave::new(b"edited by the emulator during the upload");

    let result = uploaded.reconcile(1_700_000_000_000_000_000).await;

    assert!(result.is_err(), "an edited save was reconciled: {result:?}");
    assert_eq!(
        fs::read(&uploaded.save).unwrap(),
        b"edited by the emulator during the upload"
    );
    assert_eq!(
        uploaded.save_modified_time(),
        save_time_before_reconciliation()
    );
}

#[tokio::test]
async fn reconciled_upload_with_an_unrepresentable_remote_time_fails_and_keeps_the_save_time() {
    let cases = [
        i128::MAX,
        i128::MIN,
        (i128::from(u64::MAX) + 1) * 1_000_000_000,
        -(i128::from(u64::MAX) + 1) * 1_000_000_000,
        (i128::from(i64::MAX) + 1) * 1_000_000_000,
        -(i128::from(i64::MAX) + 2) * 1_000_000_000,
    ];
    for remote_modified in cases {
        let uploaded = UploadedSave::new(UPLOADED_CONTENT);
        let result = uploaded.reconcile(remote_modified).await;
        assert!(
            result.is_err(),
            "remote time {remote_modified} ns was accepted"
        );
        assert_eq!(fs::read(&uploaded.save).unwrap(), UPLOADED_CONTENT);
        assert_eq!(
            uploaded.save_modified_time(),
            save_time_before_reconciliation(),
            "remote time {remote_modified} ns"
        );
    }
}
