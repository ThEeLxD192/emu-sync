//! The diagnostic log under pressure and inside the coordinator: a stuck or vanished disk,
//! many threads and clones, and the errors a damaged configuration, a failed launch or a
//! failed automatic update check leave behind, in English whatever the interface shows.

use crate::common::{self, TestHarness};

use emusync_application::UpdateState;
use emusync_desktop_app::{
    AppEvent,
    coordinator::UpdateSourceConfig,
    diagnostic_log::{DiagnosticLog, LogFiles},
};
use emusync_domain::{
    config::{AppConfig, ConfigurationStore, Language},
    library::GameEntry,
};
use emusync_presentation::{
    actions::UiAction,
    model::{AppStatus, GameItem},
};
use std::{
    fs,
    path::Path,
    sync::{Arc, Barrier},
    time::Duration,
};
use tempfile::tempdir;
use tokio::net::TcpListener;

const FLUSH_TIMEOUT: Duration = Duration::from_secs(10);
const LARGE_LOG_BYTES: u64 = 1024 * 1024 * 1024;
const SPANISH_LOG_HINT: &str = "\n\nEl log tiene los detalles: Drive → Abrir log.";

fn flushed_text(log: &DiagnosticLog, files: &LogFiles) -> String {
    assert!(log.flush(FLUSH_TIMEOUT), "the log was not flushed in time");
    fs::read_to_string(&files.current).unwrap()
}

/// The position of the first record that ends with `suffix`.
fn record_position(text: &str, suffix: &str) -> usize {
    text.lines()
        .position(|line| line.ends_with(suffix))
        .unwrap_or_else(|| panic!("no record ends with {suffix:?}:\n{text}"))
}

fn toasts(events: &[AppEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            AppEvent::Toast(message) => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

fn error_statuses(events: &[AppEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            AppEvent::StatusChanged(AppStatus::Error { message }) => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// A writer that cannot write: the log is a FIFO whose reader holds off until released.
// ---------------------------------------------------------------------------------------

/// Bytes in each record that keeps the writer busy: no pipe holds 80 of them (Linux pipes
/// hold 64 KiB by default and 1 MiB at most without privileges).
#[cfg(unix)]
const STUCK_RECORD_BYTES: usize = 16_000;
#[cfg(unix)]
const STUCK_RECORDS: usize = 80;

/// The reading end of a FIFO used as the log file. Until `release`, nothing is read, so
/// the writer thread blocks once the pipe is full.
#[cfg(unix)]
struct HeldReader {
    release: Option<std::sync::mpsc::Sender<()>>,
    text: std::sync::mpsc::Receiver<String>,
}

#[cfg(unix)]
impl HeldReader {
    /// Makes `path` a FIFO and starts its reader, which opens it at once (the log's open
    /// waits for it) and reads only after `release`.
    fn at(path: &Path) -> Self {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (text_tx, text_rx) = std::sync::mpsc::channel();
        let fifo = path.to_owned();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut file = fs::File::open(&fifo).unwrap();
            // A failing test drops the sender: read anyway, so the writer can end.
            let _ = release_rx.recv();
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).unwrap();
            let _ = text_tx.send(String::from_utf8(bytes).unwrap());
        });
        Self {
            release: Some(release_tx),
            text: text_rx,
        }
    }

    fn release(&mut self) {
        self.release.take();
    }

    /// Everything written to the FIFO, once the writer closed it.
    fn text_after_writer_closed(mut self) -> String {
        self.release();
        self.text
            .recv_timeout(Duration::from_secs(60))
            .expect("the writer never closed the log after the last DiagnosticLog was dropped")
    }
}

/// Opens a log whose file is a FIFO nobody reads yet, and fills the pipe so the writer
/// thread is stuck writing.
#[cfg(unix)]
fn stuck_log(directory: &Path) -> (DiagnosticLog, HeldReader) {
    let files = LogFiles::beside(&directory.join("config.json"));
    let reader = HeldReader::at(&files.current);
    let log = DiagnosticLog::open(files, LARGE_LOG_BYTES).unwrap();
    let filler = "x".repeat(STUCK_RECORD_BYTES);
    for index in 0..STUCK_RECORDS {
        log.info("sync", format_args!("stuck {index:03} {filler}"));
    }
    (log, reader)
}

/// The numbers the writer reported in its "records were dropped" records.
#[cfg(unix)]
fn reported_dropped_records(text: &str) -> u64 {
    text.lines()
        .filter_map(|line| line.split_once(" ERROR [log] "))
        .map(|(_, message)| {
            let count = message.split_whitespace().next().unwrap_or_default();
            count.parse::<u64>().unwrap_or_else(|_| {
                panic!("the dropped record does not start with a count: {message}")
            })
        })
        .sum()
}

#[cfg(unix)]
#[test]
fn logging_never_waits_for_a_stuck_disk_and_the_file_later_says_how_many_records_were_dropped() {
    let directory = tempdir().unwrap();
    let (log, mut reader) = stuck_log(directory.path());
    let attempted_small_records = 3000;

    // The writer cannot write; a caller that waited for it would never finish.
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let producer = log.clone();
    std::thread::spawn(move || {
        for index in 0..attempted_small_records {
            producer.error("sync", format_args!("small {index:04}"));
        }
        let _ = finished_tx.send(());
    });
    assert!(
        finished_rx.recv_timeout(Duration::from_secs(60)).is_ok(),
        "logging waited for the stuck writer"
    );

    // With the queue full, a flush gives up at its deadline.
    let started = std::time::Instant::now();
    assert!(!log.flush(Duration::from_millis(200)));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "flush ignored its time limit: {:?}",
        started.elapsed()
    );

    reader.release();
    assert!(log.flush(FLUSH_TIMEOUT), "the writer did not catch up");
    drop(log);
    let text = reader.text_after_writer_closed();

    let stuck_written = text
        .lines()
        .filter(|line| line.contains(" [sync] stuck "))
        .count();
    let small_written: Vec<usize> = text
        .lines()
        .filter_map(|line| line.split_once(" ERROR [sync] small "))
        .map(|(_, number)| number.parse().unwrap())
        .collect();
    // The stuck records fit in the queue before it filled; only small ones were dropped.
    assert_eq!(stuck_written, STUCK_RECORDS);
    assert!(
        small_written.windows(2).all(|pair| pair[0] < pair[1]),
        "the records that were kept changed order"
    );
    let dropped = (attempted_small_records - small_written.len()) as u64;
    assert!(
        dropped > 0,
        "nothing was dropped: the test did not fill the queue"
    );
    assert_eq!(
        reported_dropped_records(&text),
        dropped,
        "the file must say how many records were dropped"
    );
}

#[cfg(unix)]
#[test]
fn a_flush_while_the_writer_is_stuck_gives_up_at_its_deadline_in_every_thread() {
    let directory = tempdir().unwrap();
    let (log, mut reader) = stuck_log(directory.path());
    let flush_timeout = Duration::from_millis(200);

    // The queue has room, so each flush is queued and then waits for an answer.
    let results: Vec<(bool, Duration)> = std::thread::scope(|scope| {
        let flushers: Vec<_> = (0..4)
            .map(|_| {
                let log = log.clone();
                scope.spawn(move || {
                    let started = std::time::Instant::now();
                    (log.flush(flush_timeout), started.elapsed())
                })
            })
            .collect();
        flushers
            .into_iter()
            .map(|flusher| flusher.join().unwrap())
            .collect()
    });
    for (is_flushed, elapsed) in results {
        assert!(!is_flushed, "a flush said the stuck records were written");
        assert!(
            elapsed < Duration::from_secs(5),
            "flush ignored its time limit: {elapsed:?}"
        );
    }

    reader.release();
    log.info("sync", "after the disk came back");
    assert!(log.flush(FLUSH_TIMEOUT));
    drop(log);
    let text = reader.text_after_writer_closed();
    assert_eq!(
        text.lines()
            .filter(|line| line.contains(" [sync] stuck "))
            .count(),
        STUCK_RECORDS
    );
    assert!(text.ends_with(" INFO  [sync] after the disk came back\n"));
}

#[cfg(unix)]
#[test]
fn records_of_clones_dropped_without_a_flush_all_reach_the_file_and_the_last_drop_closes_it() {
    let directory = tempdir().unwrap();
    let files = LogFiles::beside(&directory.path().join("config.json"));
    let reader = HeldReader::at(&files.current);
    let log = DiagnosticLog::open(files, LARGE_LOG_BYTES).unwrap();
    let threads = 8;
    let records_per_thread = 100;
    let start = Arc::new(Barrier::new(threads));

    let producers: Vec<_> = (0..threads)
        .map(|thread_index| {
            let log = log.clone();
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                for record_index in 0..records_per_thread {
                    log.info(
                        "sync",
                        format_args!("clone {thread_index} record {record_index}"),
                    );
                }
                // The clone is dropped here, without a flush.
            })
        })
        .collect();
    // The original goes first: a clone in another thread is the last one.
    drop(log);
    for producer in producers {
        producer.join().unwrap();
    }

    let text = reader.text_after_writer_closed();
    for thread_index in 0..threads {
        let order: Vec<usize> = text
            .lines()
            .filter_map(|line| {
                line.split_once(&format!(" [sync] clone {thread_index} record "))
                    .map(|(_, number)| number.parse().unwrap())
            })
            .collect();
        assert_eq!(
            order,
            (0..records_per_thread).collect::<Vec<_>>(),
            "clone {thread_index}"
        );
    }
}

#[test]
fn each_flushing_thread_finds_every_record_queued_before_its_flush_in_the_file() {
    let directory = tempdir().unwrap();
    let files = LogFiles::beside(&directory.path().join("config.json"));
    let log = DiagnosticLog::open(files.clone(), LARGE_LOG_BYTES).unwrap();
    let threads = 8;
    let records_per_thread = 50;
    let all_queued = Arc::new(Barrier::new(threads));

    std::thread::scope(|scope| {
        for thread_index in 0..threads {
            let log = log.clone();
            let all_queued = Arc::clone(&all_queued);
            let files = &files;
            scope.spawn(move || {
                for record_index in 0..records_per_thread {
                    log.error(
                        "sync",
                        format_args!("thread {thread_index} record {record_index}"),
                    );
                }
                all_queued.wait();
                assert!(log.flush(FLUSH_TIMEOUT), "thread {thread_index}");
                let text = fs::read_to_string(&files.current).unwrap();
                assert_eq!(
                    text.lines().count(),
                    threads * records_per_thread,
                    "thread {thread_index} flushed before every queued record was written"
                );
            });
        }
    });
}

#[test]
fn a_default_or_disabled_log_has_no_file_writes_nothing_and_is_always_flushed() {
    for log in [DiagnosticLog::default(), DiagnosticLog::disabled()] {
        assert_eq!(log.path(), None);
        log.info("sync", "nobody reads this");
        log.error("sync", "nor this");
        let clone = log.clone();
        drop(log);
        assert!(clone.flush(Duration::ZERO));
    }
}

#[test]
fn a_flush_with_an_unbounded_timeout_waits_for_the_writer_instead_of_failing() {
    let directory = tempdir().unwrap();
    let files = LogFiles::beside(&directory.path().join("config.json"));
    let log = DiagnosticLog::open(files.clone(), LARGE_LOG_BYTES).unwrap();
    log.info("sync", "before an unbounded flush");

    assert!(log.flush(Duration::MAX));
    let text = fs::read_to_string(&files.current).unwrap();
    assert!(
        text.ends_with(" INFO  [sync] before an unbounded flush\n"),
        "{text}"
    );
}

// ---------------------------------------------------------------------------------------
// A folder that disappears under the log.
// ---------------------------------------------------------------------------------------

/// Two records of this size do not fit in a log of `ROTATING_LOG_BYTES`: the second one
/// rotates the file.
#[cfg(unix)]
const ROTATING_LOG_BYTES: u64 = 100;

#[cfg(unix)]
#[test]
fn a_flush_does_not_claim_a_record_reached_the_file_when_its_folder_is_gone() {
    let directory = tempdir().unwrap();
    let folder = directory.path().join("emusync");
    let files = LogFiles::beside(&folder.join("config.json"));
    let log = DiagnosticLog::open(files.clone(), ROTATING_LOG_BYTES).unwrap();
    log.info("sync", "first record, it fits");
    assert!(log.flush(FLUSH_TIMEOUT));

    fs::remove_dir_all(&folder).unwrap();
    log.error("sync", "second record, it rotates into a missing folder");

    assert!(
        !log.flush(FLUSH_TIMEOUT),
        "flush said the second record is in the file, but no log file exists: {:?}",
        fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>()
    );
}

#[cfg(unix)]
#[test]
fn the_log_starts_again_once_its_missing_folder_is_back() {
    let directory = tempdir().unwrap();
    let folder = directory.path().join("emusync");
    let files = LogFiles::beside(&folder.join("config.json"));
    let log = DiagnosticLog::open(files.clone(), ROTATING_LOG_BYTES).unwrap();
    log.info("sync", "first record, it fits");
    assert!(log.flush(FLUSH_TIMEOUT));
    fs::remove_dir_all(&folder).unwrap();
    log.error("sync", "second record, it rotates into a missing folder");
    let _ = log.flush(FLUSH_TIMEOUT);

    fs::create_dir(&folder).unwrap();
    log.error("sync", "third record, the folder is back");
    assert!(log.flush(FLUSH_TIMEOUT));

    let text = fs::read_to_string(&files.current).unwrap();
    assert!(
        text.ends_with(" ERROR [sync] third record, the folder is back\n"),
        "{text}"
    );
    assert!(!text.contains("first record"), "{text}");
}

// ---------------------------------------------------------------------------------------
// The coordinator with a log: damaged configurations, a failed launch, update checks.
// ---------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum ConfigDamage {
    /// The file holds something that is not JSON.
    NotJson,
    /// A folder stands where the file should be, so it cannot be read.
    Folder,
}

const CONFIG_DAMAGES: [ConfigDamage; 2] = [ConfigDamage::NotJson, ConfigDamage::Folder];

fn damage_config(config: &Path, damage: ConfigDamage) {
    match damage {
        ConfigDamage::NotJson => fs::write(config, "{ this is not json").unwrap(),
        ConfigDamage::Folder => fs::create_dir(config).unwrap(),
    }
}

/// A Spanish coordinator with a log beside its configuration and no update source.
fn spanish_harness_with_log() -> (TestHarness, DiagnosticLog, LogFiles) {
    let mut harness = TestHarness::new();
    let files = LogFiles::beside(harness.manager.path());
    let log = DiagnosticLog::open(files.clone(), LARGE_LOG_BYTES).unwrap();
    harness.coordinator = harness
        .coordinator
        .clone()
        .with_update_source(UpdateSourceConfig::Disabled)
        .with_diagnostic_log(log.clone());
    harness.coordinator.language.set(Language::Spanish);
    (harness, log, files)
}

/// The error inside a Spanish "could not load the configuration" toast.
fn detail_of_spanish_config_toast(toast: &str) -> &str {
    let detail = toast
        .strip_prefix("No se pudo cargar la configuración: ")
        .and_then(|rest| rest.strip_suffix(SPANISH_LOG_HINT))
        .unwrap_or_else(|| {
            panic!("not a Spanish configuration error with the log hint: {toast:?}")
        });
    assert!(!detail.is_empty());
    detail
}

#[tokio::test]
async fn a_damaged_configuration_at_startup_is_logged_in_english_and_shown_in_spanish() {
    for damage in CONFIG_DAMAGES {
        let (harness, log, files) = spanish_harness_with_log();
        damage_config(harness.manager.path(), damage);

        harness.coordinator.initialize();
        harness.wait_for_active_tasks().await;

        let events: Vec<_> = harness.event_rx.try_iter().collect();
        let shown = toasts(&events);
        assert_eq!(shown.len(), 1, "{damage:?}: {events:?}");
        let detail = detail_of_spanish_config_toast(shown[0]);
        let text = flushed_text(&log, &files);
        record_position(
            &text,
            &format!(" ERROR [config] Failed to load config: {detail}"),
        );
        assert!(
            !text.contains("No se pudo"),
            "{damage:?}: Spanish in the log:\n{text}"
        );
    }
}

#[tokio::test]
async fn a_sync_over_a_damaged_configuration_logs_which_entry_it_tried_and_why_it_failed() {
    for damage in CONFIG_DAMAGES {
        let (harness, log, files) = spanish_harness_with_log();
        damage_config(harness.manager.path(), damage);

        harness
            .coordinator
            .handle_action(UiAction::SyncEntry(common::test_native_entry("Game")));
        harness.wait_for_active_tasks().await;

        let events: Vec<_> = harness.event_rx.try_iter().collect();
        let shown = toasts(&events);
        assert_eq!(shown.len(), 1, "{damage:?}: {events:?}");
        let detail = detail_of_spanish_config_toast(shown[0]);
        let text = flushed_text(&log, &files);
        let started = record_position(&text, " INFO  [sync] synchronizing 'Game'");
        let failed = record_position(
            &text,
            &format!(" ERROR [sync] Failed to load config: {detail}"),
        );
        assert!(started < failed, "{damage:?}:\n{text}");
        assert!(
            !text.contains("No se pudo"),
            "{damage:?}: Spanish in the log:\n{text}"
        );
    }
}

#[tokio::test]
async fn a_launch_over_a_damaged_configuration_logs_which_game_it_tried_and_why_it_failed() {
    for damage in CONFIG_DAMAGES {
        let (harness, log, files) = spanish_harness_with_log();
        damage_config(harness.manager.path(), damage);
        let entry = common::test_native_entry("Game");

        harness
            .coordinator
            .handle_action(UiAction::LaunchGame(GameItem::new("Game", entry, None)));
        harness.wait_for_active_tasks().await;

        let events: Vec<_> = harness.event_rx.try_iter().collect();
        let shown = error_statuses(&events);
        assert_eq!(shown.len(), 1, "{damage:?}: {events:?}");
        // The error dialog has no log hint; the message is the Spanish text alone.
        let detail = shown[0]
            .strip_prefix("No se pudo cargar la configuración: ")
            .unwrap_or_else(|| panic!("{damage:?}: not Spanish: {:?}", shown[0]));
        let text = flushed_text(&log, &files);
        let started = record_position(&text, " INFO  [game] launching 'Game' from 'Game'");
        let failed = record_position(
            &text,
            &format!(" ERROR [game] Failed to load configuration: {detail}"),
        );
        assert!(started < failed, "{damage:?}:\n{text}");
        assert!(
            !text.contains("No se pudo"),
            "{damage:?}: Spanish in the log:\n{text}"
        );
    }
}

#[tokio::test]
async fn a_language_that_cannot_be_saved_is_logged_and_the_toast_points_to_the_log() {
    for damage in CONFIG_DAMAGES {
        let (harness, log, files) = spanish_harness_with_log();
        damage_config(harness.manager.path(), damage);

        harness
            .coordinator
            .handle_action(UiAction::SetLanguage(Language::Spanish));
        harness.wait_for_active_tasks().await;

        let events: Vec<_> = harness.event_rx.try_iter().collect();
        assert_eq!(
            toasts(&events),
            vec![format!("No se pudo guardar el idioma.{SPANISH_LOG_HINT}").as_str()],
            "{damage:?}"
        );
        let text = flushed_text(&log, &files);
        assert!(
            text.lines()
                .any(|line| line.contains(" ERROR [settings] could not save the language: ")),
            "{damage:?}:\n{text}"
        );
    }
}

#[tokio::test]
async fn a_game_that_exits_with_an_error_code_is_logged_in_english_after_its_launch() {
    let (harness, log, files) = spanish_harness_with_log();
    let mut entry = common::test_native_entry("Game");
    if let GameEntry::Native(native) = &mut entry {
        (native.common.executable_path, native.common.arguments) = common::shell_exit(1);
    }
    harness
        .manager
        .update(|_| AppConfig {
            language: Default::default(),
            credentials: None,
            entries: vec![entry.clone()],
        })
        .unwrap();

    harness
        .coordinator
        .handle_action(UiAction::LaunchGame(GameItem::new("Game", entry, None)));
    harness.wait_for_active_tasks().await;

    let events: Vec<_> = harness.event_rx.try_iter().collect();
    assert_eq!(
        error_statuses(&events),
        vec!["Game no se inició o terminó con el código de error 1."],
        "{events:?}"
    );
    let text = flushed_text(&log, &files);
    let started = record_position(&text, " INFO  [game] launching 'Game' from 'Game'");
    let failed = record_position(
        &text,
        " ERROR [game] Game did not start or exited with error code 1.",
    );
    assert!(started < failed, "{text}");
}

/// A release server that answers every request with `503 Service Unavailable`.
async fn unavailable_release_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                if common::read_http_request_async(&mut stream).await.is_ok() {
                    let _ =
                        common::write_http_json_async(&mut stream, 503, "Service Unavailable", "")
                            .await;
                }
            });
        }
    });
    base
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_automatic_update_check_says_nothing_but_is_logged_in_english() {
    let base = unavailable_release_server().await;
    // The log must reach the update services whichever is configured first.
    for is_log_first in [true, false] {
        let mut harness = TestHarness::new();
        let files = LogFiles::beside(harness.manager.path());
        let log = DiagnosticLog::open(files.clone(), LARGE_LOG_BYTES).unwrap();
        let source = UpdateSourceConfig::Controlled(base.clone());
        let coordinator = harness.coordinator.clone();
        harness.coordinator = if is_log_first {
            coordinator
                .with_diagnostic_log(log.clone())
                .with_update_source(source)
        } else {
            coordinator
                .with_update_source(source)
                .with_diagnostic_log(log.clone())
        };
        harness.coordinator.language.set(Language::Spanish);

        harness
            .coordinator
            .handle_action(UiAction::CheckForUpdates { manual: false });
        let mut shown = Vec::new();
        harness
            .recv_event_matching(|event| {
                if let AppEvent::Toast(message) = event {
                    shown.push(message.clone());
                }
                matches!(
                    event,
                    AppEvent::UpdateStateChanged(UpdateState::CheckFailed(_), _)
                )
            })
            .await;
        harness.wait_for_active_tasks().await;
        let later_events: Vec<_> = harness.event_rx.try_iter().collect();
        shown.extend(toasts(&later_events).into_iter().map(str::to_owned));
        assert!(shown.is_empty(), "log first: {is_log_first}: {shown:?}");

        let text = flushed_text(&log, &files);
        record_position(
            &text,
            " ERROR [update] Could not check for updates: HTTP error: 503 Service Unavailable",
        );
        assert!(
            !text.contains("No se pudo"),
            "log first: {is_log_first}: Spanish in the log:\n{text}"
        );
    }
}

#[tokio::test]
async fn opening_the_log_when_there_is_none_says_so_without_sending_the_user_to_it() {
    let harness = TestHarness::new();
    harness.coordinator.language.set(Language::Spanish);

    harness.coordinator.handle_action(UiAction::OpenLog);
    harness.wait_for_active_tasks().await;

    let events: Vec<_> = harness.event_rx.try_iter().collect();
    let shown = toasts(&events);
    assert_eq!(shown.len(), 1, "{events:?}");
    assert!(
        shown[0].starts_with("No hay log: no se pudo crear al iniciar EmuSync."),
        "{shown:?}"
    );
    assert!(
        !shown[0].contains("El log tiene los detalles"),
        "the toast says there is no log and then sends the user to it: {:?}",
        shown[0]
    );
}

#[tokio::test]
async fn a_coordinator_without_a_log_shows_its_errors_and_writes_no_log_file() {
    let harness = TestHarness::new();
    damage_config(harness.manager.path(), ConfigDamage::NotJson);
    let coordinator = harness
        .coordinator
        .clone()
        .with_update_source(UpdateSourceConfig::Disabled);

    coordinator.initialize();
    common::wait_for_active_tasks(&coordinator).await;

    let events: Vec<_> = harness.event_rx.try_iter().collect();
    assert_eq!(toasts(&events).len(), 1, "{events:?}");
    let log_files: Vec<_> = fs::read_dir(harness.dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".log"))
        .collect();
    assert!(log_files.is_empty(), "{log_files:?}");
}
