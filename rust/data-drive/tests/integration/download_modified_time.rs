//! The remote modification time that a Drive download gives the published file.

use crate::common;

use emusync_data_drive::{DownloadError, DownloadOptions, DriveDownload};
use reqwest::Url;
use std::{
    fs,
    net::TcpListener,
    path::Path,
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

const NEW_CONTENT: &str = "new-content";

/// Serves `NEW_CONTENT` to `request_count` downloads, one connection each.
fn serve_new_content(request_count: usize) -> (Url, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/files", listener.local_addr().unwrap())).unwrap();
    let server = thread::spawn(move || {
        for _ in 0..request_count {
            let (mut stream, _) = listener.accept().unwrap();
            let (headers, _) = common::read_request(&mut stream);
            assert!(headers.starts_with("GET /files/save-id?alt=media"));
            common::reply_with_headers(&mut stream, "200 OK", "", NEW_CONTENT);
        }
    });
    (url, server)
}

async fn download_with_modified(
    url: &Url,
    destination: &Path,
    modified: i128,
) -> Result<(), DownloadError> {
    DriveDownload::new(common::direct_client(), url.clone())
        .download_with(
            "synthetic",
            "save-id",
            destination,
            &CancellationToken::new(),
            DownloadOptions {
                modified: Some(modified),
                progress_name: "save",
                on_progress: &|_| {},
            },
        )
        .await
}

fn has_staging_files(directory: &Path) -> bool {
    fs::read_dir(directory)
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with(".emusync-download-") || name.ends_with(".part")
        })
}

fn modified_time(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn set_modified_time(path: &Path, modified: SystemTime) {
    fs::set_times(path, fs::FileTimes::new().set_modified(modified)).unwrap();
}

// A multiple of 100 ns, the precision of NTFS, so the expectation holds on every platform.
#[tokio::test]
async fn download_gives_the_published_file_the_exact_subsecond_remote_time() {
    let (url, server) = serve_new_content(1);
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("save.dat");
    fs::write(&destination, b"old").unwrap();

    download_with_modified(&url, &destination, 1_700_000_000_123_456_700)
        .await
        .unwrap();

    assert_eq!(fs::read(&destination).unwrap(), NEW_CONTENT.as_bytes());
    assert_eq!(
        modified_time(&destination),
        UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_700)
    );
    assert!(!has_staging_files(dir.path()));
    server.join().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn download_keeps_nanosecond_boundaries_on_both_sides_of_the_epoch() {
    let cases = [
        (
            1_700_000_000_999_999_999,
            UNIX_EPOCH + Duration::new(1_700_000_000, 999_999_999),
        ),
        (-1, UNIX_EPOCH - Duration::from_nanos(1)),
        (-999_999_999, UNIX_EPOCH - Duration::new(0, 999_999_999)),
        (-1_000_000_000, UNIX_EPOCH - Duration::from_secs(1)),
        (-1_000_000_001, UNIX_EPOCH - Duration::new(1, 1)),
        (0, UNIX_EPOCH),
    ];
    let (url, server) = serve_new_content(cases.len());
    let dir = tempfile::tempdir().unwrap();

    for (index, (modified, expected)) in cases.into_iter().enumerate() {
        let destination = dir.path().join(format!("save-{index}.dat"));
        download_with_modified(&url, &destination, modified)
            .await
            .unwrap();
        assert_eq!(
            modified_time(&destination),
            expected,
            "remote time {modified} ns"
        );
        assert_eq!(fs::read(&destination).unwrap(), NEW_CONTENT.as_bytes());
    }
    assert!(!has_staging_files(dir.path()));
    server.join().unwrap();
}

#[tokio::test]
async fn download_with_an_unrepresentable_remote_time_still_publishes_the_content() {
    let cases = [
        i128::MAX,
        i128::MIN,
        // Seconds beyond u64.
        (i128::from(u64::MAX) + 1) * 1_000_000_000,
        -(i128::from(u64::MAX) + 1) * 1_000_000_000,
        // Seconds that fit in u64 but not in the i64 seconds of any platform clock.
        (i128::from(i64::MAX) + 1) * 1_000_000_000,
        -(i128::from(i64::MAX) + 2) * 1_000_000_000,
    ];
    let (url, server) = serve_new_content(cases.len());
    let dir = tempfile::tempdir().unwrap();
    // Filesystem clocks are coarser than `SystemTime::now`; the slack covers it.
    let started = SystemTime::now() - Duration::from_secs(5);

    for (index, modified) in cases.into_iter().enumerate() {
        let destination = dir.path().join(format!("save-{index}.dat"));
        fs::write(&destination, b"old").unwrap();
        let result = download_with_modified(&url, &destination, modified).await;
        assert!(result.is_ok(), "remote time {modified} ns: {result:?}");
        assert_eq!(fs::read(&destination).unwrap(), NEW_CONTENT.as_bytes());
        // No wrapped, saturated or truncated date: the file keeps the time it was written.
        let written_by = SystemTime::now() + Duration::from_secs(5);
        let published = modified_time(&destination);
        assert!(
            published >= started && published <= written_by,
            "remote time {modified} ns gave {published:?}"
        );
    }
    assert!(!has_staging_files(dir.path()));
    server.join().unwrap();
}

#[tokio::test]
async fn download_with_a_remote_time_leaves_the_access_time_alone() {
    let (url, server) = serve_new_content(1);
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("save.dat");
    let started = SystemTime::now() - Duration::from_secs(5);

    download_with_modified(&url, &destination, -1_500_000_000)
        .await
        .unwrap();

    assert_eq!(
        modified_time(&destination),
        UNIX_EPOCH - Duration::from_millis(1_500)
    );
    let accessed = fs::metadata(&destination).unwrap().accessed().unwrap();
    assert!(
        accessed >= started,
        "access time {accessed:?} was changed along with the modification time"
    );
    server.join().unwrap();
}

#[tokio::test]
async fn download_cancelled_after_the_last_byte_publishes_nothing_and_keeps_the_save_time() {
    let (url, server) = serve_new_content(1);
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("save.dat");
    fs::write(&destination, b"original").unwrap();
    let original_modified = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    set_modified_time(&destination, original_modified);
    let cancel = CancellationToken::new();
    let body_length = NEW_CONTENT.len() as u64;

    let result = DriveDownload::new(common::direct_client(), url)
        .download_with(
            "synthetic",
            "save-id",
            &destination,
            &cancel,
            DownloadOptions {
                modified: Some(1_700_000_000_000_000_000),
                progress_name: "save",
                // Every byte is already staged when the user cancels.
                on_progress: &|progress| {
                    if progress.transferred == body_length {
                        cancel.cancel();
                    }
                },
            },
        )
        .await;

    assert!(
        matches!(result, Err(DownloadError::Cancelled)),
        "{result:?}"
    );
    assert_eq!(fs::read(&destination).unwrap(), b"original");
    assert_eq!(modified_time(&destination), original_modified);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    server.join().unwrap();
}

#[tokio::test]
async fn truncated_download_with_a_remote_time_publishes_nothing_and_keeps_the_save_time() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/files", listener.local_addr().unwrap())).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        common::read_request(&mut stream);
        std::io::Write::write_all(
            &mut stream,
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\npartial",
        )
        .unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("save.dat");
    fs::write(&destination, b"original").unwrap();
    let original_modified = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    set_modified_time(&destination, original_modified);

    let result = download_with_modified(&url, &destination, 1_700_000_000_000_000_000).await;

    assert!(
        matches!(result, Err(DownloadError::Transport(_))),
        "{result:?}"
    );
    assert_eq!(fs::read(&destination).unwrap(), b"original");
    assert_eq!(modified_time(&destination), original_modified);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    server.join().unwrap();
}

/// A destination that is a symlink is replaced by the downloaded file; the remote time
/// lands on that file, never on the file the link pointed to.
#[cfg(unix)]
#[tokio::test]
async fn download_over_a_symlink_sets_the_time_on_the_new_file_not_the_link_target() {
    let (url, server) = serve_new_content(1);
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("unrelated.dat");
    fs::write(&outside_file, b"unrelated").unwrap();
    let outside_modified = UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    set_modified_time(&outside_file, outside_modified);
    let destination = dir.path().join("save.dat");
    std::os::unix::fs::symlink(&outside_file, &destination).unwrap();

    download_with_modified(&url, &destination, 1_700_000_000_000_000_000)
        .await
        .unwrap();

    assert_eq!(fs::read(&outside_file).unwrap(), b"unrelated");
    assert_eq!(modified_time(&outside_file), outside_modified);
    assert!(fs::symlink_metadata(&destination).unwrap().is_file());
    assert_eq!(fs::read(&destination).unwrap(), NEW_CONTENT.as_bytes());
    assert_eq!(
        modified_time(&destination),
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    );
    server.join().unwrap();
}
