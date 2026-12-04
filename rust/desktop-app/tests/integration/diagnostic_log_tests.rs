//! The diagnostic log beside the configuration: what reaches the file, in what order, how
//! it stays bounded, and what must never reach it.

use emusync_data_local::ConfigManager;
use emusync_desktop_app::{
    AppEvent, DesktopCoordinator,
    diagnostic_log::{DiagnosticLog, LogFiles, install_panic_hook},
};
use emusync_domain::{
    config::Language,
    execution::{PathPicker, PickerType},
};
use emusync_presentation::{
    actions::UiAction,
    model::{PathTarget, PickMode},
};
use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    process::Command,
    sync::{Arc, mpsc::channel},
    time::Duration,
};
use tempfile::tempdir;

const FLUSH_TIMEOUT: Duration = Duration::from_secs(10);

fn open_log(directory: &Path, max_bytes: u64) -> (DiagnosticLog, LogFiles) {
    let files = LogFiles::beside(&directory.join("config.json"));
    let log = DiagnosticLog::open(files.clone(), max_bytes).unwrap();
    (log, files)
}

/// `2026-12-04T10:35:30.123Z`: the UTC time every record starts with.
fn starts_with_utc_timestamp(line: &str) -> bool {
    let bytes = line.as_bytes();
    bytes.len() > 24
        && bytes[..24]
            .iter()
            .enumerate()
            .all(|(index, byte)| match index {
                4 | 7 => *byte == b'-',
                10 => *byte == b'T',
                13 | 16 => *byte == b':',
                19 => *byte == b'.',
                23 => *byte == b'Z',
                _ => byte.is_ascii_digit(),
            })
        && bytes[24] == b' '
}

#[test]
fn the_log_lives_beside_the_configuration_it_belongs_to() {
    let files = LogFiles::beside(Path::new("/data/emusync/config.json"));
    assert_eq!(files.current, Path::new("/data/emusync/config.json.log"));
    assert_eq!(
        files.previous,
        Path::new("/data/emusync/config.json.old.log")
    );
}

#[test]
fn on_a_first_run_the_log_creates_the_folder_the_configuration_will_live_in() {
    let directory = tempdir().unwrap();
    let files = LogFiles::beside(&directory.path().join("emusync/nested/config.json"));

    let log = DiagnosticLog::open(files.clone(), 1024 * 1024).unwrap();
    log.info("startup", "first run");
    assert!(log.flush(FLUSH_TIMEOUT));

    let text = fs::read_to_string(&files.current).unwrap();
    assert!(text.ends_with(" INFO  [startup] first run\n"), "{text}");
}

#[cfg(unix)]
#[test]
fn only_the_user_may_read_the_log() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempdir().unwrap();
    let (log, files) = open_log(directory.path(), 200);
    for index in 0..20 {
        log.info("sync", format_args!("record number {index:02}"));
    }
    assert!(log.flush(FLUSH_TIMEOUT));

    for path in [&files.current, &files.previous] {
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", path.display());
    }
}

#[test]
fn records_are_appended_in_order_after_what_the_file_already_held() {
    let directory = tempdir().unwrap();
    let files = LogFiles::beside(&directory.path().join("config.json"));
    fs::write(&files.current, "a record from the previous run\n").unwrap();

    let log = DiagnosticLog::open(files.clone(), 1024 * 1024).unwrap();
    log.info("sync", "synchronizing 'PS2'");
    log.error("check", "checking 'PS2' failed: timed out");
    assert!(log.flush(FLUSH_TIMEOUT));

    let text = fs::read_to_string(&files.current).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert_eq!(lines[0], "a record from the previous run");
    assert!(starts_with_utc_timestamp(lines[1]), "{}", lines[1]);
    assert!(
        lines[1].ends_with(" INFO  [sync] synchronizing 'PS2'"),
        "{}",
        lines[1]
    );
    assert!(starts_with_utc_timestamp(lines[2]), "{}", lines[2]);
    assert!(
        lines[2].ends_with(" ERROR [check] checking 'PS2' failed: timed out"),
        "{}",
        lines[2]
    );
}

#[test]
fn a_full_log_becomes_the_previous_one_and_no_third_file_appears() {
    let directory = tempdir().unwrap();
    let max_bytes = 400;
    let (log, files) = open_log(directory.path(), max_bytes);

    for index in 0..40 {
        log.info("sync", format_args!("record number {index:02}"));
    }
    assert!(log.flush(FLUSH_TIMEOUT));

    let names: BTreeSet<String> = fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "config.json.log".to_owned(),
            "config.json.old.log".to_owned()
        ])
    );
    let current = fs::read_to_string(&files.current).unwrap();
    let previous = fs::read_to_string(&files.previous).unwrap();
    for (name, text) in [("current", &current), ("previous", &previous)] {
        assert!(
            text.len() as u64 <= max_bytes,
            "{name}: {} bytes",
            text.len()
        );
        assert!(text.ends_with('\n'), "{name} ends in a partial record");
        for line in text.lines() {
            assert!(starts_with_utc_timestamp(line), "{name}: {line}");
        }
    }
    assert!(current.contains("record number 39"), "{current}");
    assert!(!current.contains("record number 00"));
    assert!(!previous.contains("record number 00"), "{previous}");
    // The previous file ends right where the current one starts.
    let last_previous = previous.lines().last().unwrap();
    let first_current = current.lines().next().unwrap();
    let number = |line: &str| -> u32 { line[line.len() - 2..].parse().unwrap() };
    assert_eq!(number(last_previous) + 1, number(first_current));
}

#[test]
fn secrets_and_url_capabilities_never_reach_the_file() {
    let directory = tempdir().unwrap();
    let (log, files) = open_log(directory.path(), 1024 * 1024);

    log.error(
        "sync",
        "Drive upload failed: error sending request for url \
         (https://www.googleapis.com/upload/drive/v3/files?uploadType=resumable&upload_id=SESSION-CAPABILITY)",
    );
    log.error(
        "drive",
        "authorization failed: http://127.0.0.1:41234/callback?code=AUTHORIZATION-CODE&state=x \
         and http://[::1]:8080/callback?code=IPV6-CODE#FRAGMENT-SECRET",
    );
    log.error(
        "drive",
        r#"token response {"access_token": "ya29.ACCESS-TOKEN","refresh_token":"1//REFRESH-TOKEN"}"#,
    );
    log.error(
        "drive",
        "form client_secret=GOCSPX-CLIENT-SECRET&code_verifier=PKCE-VERIFIER",
    );
    log.error("drive", "header Authorization: Bearer ya29.BEARER-TOKEN");
    log.error(
        "update",
        "proxy http://someone:PROXY-PASSWORD@proxy.example:3128/ refused",
    );
    log.error(
        "sync",
        r#"Url { scheme: "https", username: "", password: Some("DEBUG-PASSWORD"), host: Some(Domain("www.googleapis.com")), path: "/upload", query: Some("upload_id=DEBUG-CAPABILITY"), fragment: Some("DEBUG-FRAGMENT") }"#,
    );
    assert!(log.flush(FLUSH_TIMEOUT));

    let text = fs::read_to_string(&files.current).unwrap();
    for secret in [
        "SESSION-CAPABILITY",
        "AUTHORIZATION-CODE",
        "IPV6-CODE",
        "FRAGMENT-SECRET",
        "ya29.ACCESS-TOKEN",
        "1//REFRESH-TOKEN",
        "GOCSPX-CLIENT-SECRET",
        "PKCE-VERIFIER",
        "ya29.BEARER-TOKEN",
        "PROXY-PASSWORD",
        "DEBUG-PASSWORD",
        "DEBUG-CAPABILITY",
        "DEBUG-FRAGMENT",
    ] {
        assert!(!text.contains(secret), "{secret} reached the log:\n{text}");
    }
    // What says where it failed is kept.
    for kept in [
        "(https://www.googleapis.com/upload/drive/v3/files?",
        "http://127.0.0.1:41234/callback?",
        "http://[::1]:8080/callback?",
        "@proxy.example:3128/ refused",
        r#"host: Some(Domain("www.googleapis.com")), path: "/upload""#,
    ] {
        assert!(text.contains(kept), "{kept} is missing:\n{text}");
    }
}

#[test]
fn a_message_cannot_pass_for_a_record_of_its_own() {
    let directory = tempdir().unwrap();
    let (log, files) = open_log(directory.path(), 1024 * 1024);

    log.error(
        "sync",
        "the server said:\n2026-12-04T10:00:00.000Z INFO  [sync] 'PS2' is synchronized\r\nend",
    );
    assert!(log.flush(FLUSH_TIMEOUT));

    let text = fs::read_to_string(&files.current).unwrap();
    let records: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with("    "))
        .collect();
    assert_eq!(records.len(), 1, "{text}");
    assert!(
        records[0].ends_with("ERROR [sync] the server said:"),
        "{text}"
    );
    assert_eq!(text.lines().count(), 3, "{text}");
}

#[test]
fn records_from_many_threads_all_arrive_each_thread_in_its_order() {
    let directory = tempdir().unwrap();
    let (log, files) = open_log(directory.path(), 1024 * 1024);
    let threads = 8;
    let records_per_thread = 100;

    std::thread::scope(|scope| {
        for thread_index in 0..threads {
            let log = log.clone();
            scope.spawn(move || {
                for record_index in 0..records_per_thread {
                    log.info(
                        "sync",
                        format_args!("thread {thread_index} record {record_index}"),
                    );
                }
            });
        }
    });
    assert!(log.flush(FLUSH_TIMEOUT));

    let text = fs::read_to_string(&files.current).unwrap();
    assert_eq!(text.lines().count(), threads * records_per_thread, "{text}");
    for thread_index in 0..threads {
        let order: Vec<usize> = text
            .lines()
            .filter_map(|line| {
                line.split_once(&format!("thread {thread_index} record "))
                    .map(|(_, number)| number.parse().unwrap())
            })
            .collect();
        assert_eq!(order, (0..records_per_thread).collect::<Vec<_>>());
    }
}

/// Tells the child test where its log goes.
const PANIC_CHILD_DIRECTORY_VARIABLE: &str = "EMUSYNC_DIAGNOSTIC_LOG_PANIC_CHILD";
/// What the child prints right before ending its process, to prove it ran.
const PANIC_CHILD_RAN: &str = "panic child ran to the end";

#[test]
fn a_panic_is_in_the_file_with_its_thread_place_and_message() {
    let directory = tempdir().unwrap();
    let module = module_path!().split_once("::").unwrap().1;
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::panicking_child"),
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PANIC_CHILD_DIRECTORY_VARIABLE, directory.path())
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.contains(PANIC_CHILD_RAN),
        "the child did not run:\n{stdout}"
    );
    let text = fs::read_to_string(directory.path().join("config.json.log")).unwrap();
    let panic_record = text
        .lines()
        .find(|line| line.contains(" ERROR [panic] "))
        .unwrap_or_else(|| panic!("no panic record:\n{text}"));
    assert!(
        panic_record.contains("panicked at ")
            && panic_record.contains("diagnostic_log_tests.rs:")
            && panic_record.ends_with(": deliberate panic for the log"),
        "{panic_record}"
    );
    // The previous hook still reported it as before.
    assert!(stderr.contains("deliberate panic for the log"), "{stderr}");
}

/// Installs the hook, panics, and ends the process at once, as a panic on the main thread
/// would. The writer is fast enough that the record usually arrives even without the
/// hook's flush, so this does not prove the flush; it proves the record and its content.
#[test]
#[ignore = "re-executed as a child process: it installs a process-wide panic hook"]
fn panicking_child() {
    let Some(directory) = std::env::var_os(PANIC_CHILD_DIRECTORY_VARIABLE) else {
        return;
    };
    let (log, _) = open_log(Path::new(&directory), 1024 * 1024);
    install_panic_hook(log);
    let _ = std::panic::catch_unwind(|| panic!("deliberate panic for the log"));
    println!("{PANIC_CHILD_RAN}");
    std::process::exit(0);
}

struct FailingPicker;

impl PathPicker for FailingPicker {
    type Error = std::io::Error;

    fn pick(
        &self,
        _label: &str,
        _initial_path: &str,
        _kind: PickerType,
    ) -> Result<Option<String>, Self::Error> {
        Err(std::io::Error::other("no portal answered"))
    }
}

#[tokio::test]
async fn an_error_is_logged_in_english_and_shown_in_the_interface_language_with_the_log_hint() {
    let directory = tempdir().unwrap();
    let manager = ConfigManager::new(&directory.path().join("config.json")).unwrap();
    let (log, files) = open_log(directory.path(), 1024 * 1024);
    let (tx, rx) = channel();
    let coordinator = DesktopCoordinator::new(
        manager,
        tx,
        Arc::new(|| {}),
        tokio::runtime::Handle::current(),
    )
    .with_path_picker(Arc::new(FailingPicker))
    .with_diagnostic_log(log.clone());
    coordinator.language.set(Language::Spanish);

    coordinator.handle_action(UiAction::PickPath {
        request_id: 3,
        target: PathTarget::CoverPath,
        mode: PickMode::File,
        initial_path: String::new(),
    });
    crate::common::wait_for_active_tasks(&coordinator).await;

    assert_eq!(
        rx.try_recv(),
        Ok(AppEvent::Toast(
            "No se pudo abrir el selector de archivos: no portal answered\n\n\
             El log tiene los detalles: Drive → Abrir log."
                .to_owned()
        ))
    );
    assert!(log.flush(FLUSH_TIMEOUT));
    let text = fs::read_to_string(&files.current).unwrap();
    assert!(
        text.lines().any(|line| line
            .ends_with(" ERROR [file chooser] Could not open file chooser: no portal answered")),
        "{text}"
    );
}
