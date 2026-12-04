//! The diagnostic log under hostile input: messages built to slip a secret past the
//! redaction or to break a record, and log files at the edges of their size limit or left
//! in an unexpected state by an earlier run.

use emusync_desktop_app::diagnostic_log::{DiagnosticLog, LogFiles};
use std::{collections::BTreeSet, fs, path::Path, time::Duration};
use tempfile::tempdir;

const FLUSH_TIMEOUT: Duration = Duration::from_secs(10);

fn open_log(directory: &Path, max_bytes: u64) -> (DiagnosticLog, LogFiles) {
    let files = LogFiles::beside(&directory.join("config.json"));
    let log = DiagnosticLog::open(files.clone(), max_bytes).unwrap();
    (log, files)
}

/// Logs each message as its own error record and returns the whole file.
fn log_messages(messages: &[&str]) -> String {
    let directory = tempdir().unwrap();
    let (log, files) = open_log(directory.path(), 1024 * 1024);
    for message in messages {
        log.error("hostile", message);
    }
    assert!(log.flush(FLUSH_TIMEOUT));
    fs::read_to_string(&files.current).unwrap()
}

/// Fails listing every secret found in `text` and every expected fragment missing from it.
fn assert_redacted(text: &str, secrets: &[&str], kept: &[&str]) {
    let leaked: Vec<&str> = secrets
        .iter()
        .copied()
        .filter(|secret| text.contains(secret))
        .collect();
    let missing: Vec<&str> = kept
        .iter()
        .copied()
        .filter(|fragment| !text.contains(fragment))
        .collect();
    assert!(
        leaked.is_empty() && missing.is_empty(),
        "leaked: {leaked:?}\nmissing: {missing:?}\nlog:\n{text}"
    );
}

/// `2026-12-04T10:35:30.123Z `: the UTC time every record starts with.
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

fn file_names(directory: &Path) -> BTreeSet<String> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn two_log_files() -> BTreeSet<String> {
    BTreeSet::from([
        "config.json.log".to_owned(),
        "config.json.old.log".to_owned(),
    ])
}

/// The messages of the records in `text`, each checked to be a whole timestamped line.
fn record_messages(text: &str) -> Vec<String> {
    assert!(
        text.is_empty() || text.ends_with('\n'),
        "partial record:\n{text}"
    );
    text.lines()
        .map(|line| {
            assert!(starts_with_utc_timestamp(line), "not a record: {line}");
            let (_, message) = line
                .split_once("] ")
                .unwrap_or_else(|| panic!("no topic: {line}"));
            message.to_owned()
        })
        .collect()
}

// --- Redaction ---

#[test]
fn a_url_glued_to_punctuation_loses_its_query_and_fragment_but_keeps_scheme_host_and_path() {
    let text = log_messages(&[
        "see (https://drive.example/a/b?code=GLUED-PAREN).",
        "url:https://drive.example/c?code=GLUED-COLON,",
        "link <https://drive.example/d#GLUED-ANGLE>",
        "quoted 'https://drive.example/e?code=GLUED-SINGLE'",
        "json {\"location\":\"https://drive.example/f?upload_id=GLUED-DOUBLE\"}",
        "list [https://drive.example/g?code=GLUED-BRACKET]",
    ]);
    assert_redacted(
        &text,
        &[
            "GLUED-PAREN",
            "GLUED-COLON",
            "GLUED-ANGLE",
            "GLUED-SINGLE",
            "GLUED-DOUBLE",
            "GLUED-BRACKET",
        ],
        &[
            "see (https://drive.example/a/b?",
            "url:https://drive.example/c?",
            "link <https://drive.example/d#",
            "quoted 'https://drive.example/e?",
            "{\"location\":\"https://drive.example/f?",
            "list [https://drive.example/g?",
        ],
    );
}

#[test]
fn every_url_in_a_message_loses_its_query_fragment_and_credentials() {
    let text = log_messages(&[
        "first https://a.example/one?code=MANY-A then ftp://user:MANY-B@b.example/two#MANY-C \
         and https://c.example/three?x=MANY-D",
        "glued https://d.example/four?code=MANY-E,https://e.example/five?code=MANY-F",
    ]);
    assert_redacted(
        &text,
        &["MANY-A", "MANY-B", "MANY-C", "MANY-D", "MANY-E", "MANY-F"],
        &[
            "first https://a.example/one?",
            "@b.example/two#",
            "and https://c.example/three?",
            "glued https://d.example/four?",
        ],
    );
}

#[test]
fn an_ipv6_url_loses_its_query_fragment_and_credentials_but_keeps_its_host_and_path() {
    let text = log_messages(&[
        "callback http://[2001:db8::1]:8080/callback?code=V6-CODE#V6-FRAGMENT",
        "proxy http://someone:V6-PASSWORD@[::1]:3128/ refused",
        "bare http://[fe80::1]?V6-BARE-QUERY",
    ]);
    assert_redacted(
        &text,
        &["V6-CODE", "V6-FRAGMENT", "V6-PASSWORD", "V6-BARE-QUERY"],
        &[
            "callback http://[2001:db8::1]:8080/callback?",
            "@[::1]:3128/ refused",
            "bare http://[fe80::1]?",
        ],
    );
}

#[test]
fn a_url_with_an_uppercase_scheme_is_redacted_like_any_other() {
    let text = log_messages(&[
        "HTTPS://WWW.GOOGLEAPIS.COM/Upload?UPLOAD_ID=UPPER-QUERY#UPPER-FRAGMENT",
        "proxy Http://someone:UPPER-PASSWORD@Proxy.Example:3128/",
    ]);
    assert_redacted(
        &text,
        &["UPPER-QUERY", "UPPER-FRAGMENT", "UPPER-PASSWORD"],
        &["HTTPS://WWW.GOOGLEAPIS.COM/Upload?", "@Proxy.Example:3128/"],
    );
}

/// The `Debug` form of `url::Url` shows the query, fragment and password raw: `&` and `,`
/// are not percent-encoded there, so the whole quoted value must go, not just its first
/// part.
#[test]
fn a_url_debug_form_loses_its_whole_password_query_and_fragment() {
    let url = reqwest::Url::parse(
        "https://someone:PASSHEAD&DEBUG-PASS-TAIL@www.googleapis.com/upload\
         ?state=x&code=DEBUG-AUTH-CODE#start,DEBUG-FRAGMENT-TAIL",
    )
    .unwrap();
    // The URL keeps these characters raw, so its `Debug` form carries them as they are.
    assert_eq!(url.password(), Some("PASSHEAD&DEBUG-PASS-TAIL"));
    assert_eq!(url.query(), Some("state=x&code=DEBUG-AUTH-CODE"));
    assert_eq!(url.fragment(), Some("start,DEBUG-FRAGMENT-TAIL"));

    let text = log_messages(&[&format!("request failed for {url:?}")]);
    assert_redacted(
        &text,
        &[
            "PASSHEAD",
            "DEBUG-PASS-TAIL",
            "DEBUG-AUTH-CODE",
            "DEBUG-FRAGMENT-TAIL",
        ],
        &[
            "request failed for Url { scheme: \"https\"",
            "host: Some(Domain(\"www.googleapis.com\"))",
            "path: \"/upload\"",
        ],
    );
}

#[test]
fn token_values_next_to_multibyte_text_are_redacted_and_the_text_around_them_is_kept() {
    let text = log_messages(&[
        "contraseña access_token=SECRETO-Ñ€ ¿qué pasó?",
        r#"{"id_token":"ÉSECRET-ID€","name":"José"}"#,
        "cabecera Bearer Ñ-BEARER-SECRET€ fin",
        "€upload_id=UPLOAD-€-SECRET ñ",
        "«client_secret: CLIENT-ÑANDÚ» code_verifier = VERIFIER-日本 ok",
    ]);
    assert_redacted(
        &text,
        &[
            "SECRETO-Ñ",
            "SECRET-ID",
            "BEARER-SECRET",
            "UPLOAD-€-SECRET",
            "CLIENT-ÑANDÚ",
            "VERIFIER-日本",
        ],
        &[
            "contraseña access_token=",
            " ¿qué pasó?",
            r#""name":"José"}"#,
            "cabecera Bearer ",
            " fin",
            "€upload_id=",
            " ñ",
            "«client_secret: ",
            " ok",
        ],
    );
}

#[test]
fn markers_at_the_end_of_a_message_or_with_empty_values_are_logged_without_failing() {
    let messages = [
        "access_token",
        "access_token=",
        "\"refresh_token\":",
        "\"refresh_token\": \"",
        "Bearer ",
        "Bearer",
        "https://",
        "://",
        "https://host?",
        "https://host#",
        "https://user@",
        "query: Some(\"",
        "password: Some(\"",
        "client_secret=&code_verifier=PKCE-AFTER-EMPTY",
        "access_token=\"\",refresh_token=\"REFRESH-AFTER-EMPTY\"",
        "id_token=;upload_id=UPLOAD-AFTER-EMPTY",
        "ñ://ñ?ñ",
        "€https://€?€",
        "Bearer €",
    ];
    let text = log_messages(&messages);

    let logged = record_messages(&text);
    assert_eq!(logged.len(), messages.len(), "{text}");
    assert_redacted(
        &text,
        &[
            "PKCE-AFTER-EMPTY",
            "REFRESH-AFTER-EMPTY",
            "UPLOAD-AFTER-EMPTY",
        ],
        &[],
    );
    // A marker with nothing after it is left as it was.
    for (message, logged) in messages.iter().zip(&logged).take(8) {
        assert_eq!(logged, message);
    }
}

/// A response body printed with `{:?}` arrives as escaped JSON: `{\"access_token\":\"…\"}`.
#[test]
fn a_token_inside_escaped_json_loses_its_value() {
    let body = r#"{"access_token":"ESCAPED-ACCESS","refresh_token":"ESCAPED-REFRESH"}"#;
    let text = log_messages(&[&format!("unexpected token response {body:?}")]);
    assert_redacted(
        &text,
        &["ESCAPED-ACCESS", "ESCAPED-REFRESH"],
        &["unexpected token response "],
    );
}

// --- Length ---

#[test]
fn a_long_message_is_cut_without_splitting_a_character() {
    // Characters of three and four bytes after zero to three ASCII bytes: whatever the
    // limit, some message has it fall inside a character.
    let mut messages = Vec::new();
    for character in ['€', '😀'] {
        for ascii_prefix_len in 0..4 {
            let mut message = "a".repeat(ascii_prefix_len);
            message.extend(std::iter::repeat_n(character, 40_000));
            messages.push((ascii_prefix_len, character, message));
        }
    }
    let directory = tempdir().unwrap();
    let (log, files) = open_log(directory.path(), 64 * 1024 * 1024);
    for (_, _, message) in &messages {
        log.error("long", message);
    }
    assert!(log.flush(FLUSH_TIMEOUT));

    let bytes = fs::read(&files.current).unwrap();
    let text = String::from_utf8(bytes).expect("the log is valid UTF-8");
    let logged = record_messages(&text);
    assert_eq!(logged.len(), messages.len());
    for ((ascii_prefix_len, character, message), logged) in messages.iter().zip(&logged) {
        assert!(
            logged.len() < message.len(),
            "{ascii_prefix_len} {character}"
        );
        let (kept, _) = logged
            .split_once(" … (")
            .unwrap_or_else(|| panic!("no cut marker: {ascii_prefix_len} {character}"));
        let after_prefix = kept.strip_prefix(&"a".repeat(*ascii_prefix_len)).unwrap();
        assert!(
            !after_prefix.is_empty() && after_prefix.chars().all(|c| c == *character),
            "{ascii_prefix_len} {character}: the kept part is not whole characters"
        );
    }
}

// --- Rotation ---

#[test]
fn a_record_larger_than_the_limit_is_written_whole_and_moved_whole() {
    let directory = tempdir().unwrap();
    let (log, files) = open_log(directory.path(), 64);
    let big_message = format!("big record {}", "x".repeat(500));

    log.info("rotation", &big_message);
    log.info("rotation", "after the big one");
    assert!(log.flush(FLUSH_TIMEOUT));

    assert_eq!(file_names(directory.path()), two_log_files());
    assert_eq!(
        record_messages(&fs::read_to_string(&files.previous).unwrap()),
        [big_message]
    );
    assert_eq!(
        record_messages(&fs::read_to_string(&files.current).unwrap()),
        ["after the big one"]
    );
}

#[test]
fn with_a_limit_of_zero_or_one_byte_each_file_holds_one_whole_record() {
    for max_bytes in [0, 1] {
        let directory = tempdir().unwrap();
        let (log, files) = open_log(directory.path(), max_bytes);
        for index in 0..5 {
            log.info("rotation", format_args!("record number {index}"));
        }
        assert!(log.flush(FLUSH_TIMEOUT));

        assert_eq!(file_names(directory.path()), two_log_files(), "{max_bytes}");
        assert_eq!(
            record_messages(&fs::read_to_string(&files.previous).unwrap()),
            ["record number 3"],
            "{max_bytes}"
        );
        assert_eq!(
            record_messages(&fs::read_to_string(&files.current).unwrap()),
            ["record number 4"],
            "{max_bytes}"
        );
    }
}

/// The length of one record with `message`, read from a real log.
fn measured_record_len(message: &str) -> u64 {
    let directory = tempdir().unwrap();
    let (log, files) = open_log(directory.path(), 1024 * 1024);
    log.info("rotation", message);
    assert!(log.flush(FLUSH_TIMEOUT));
    fs::metadata(&files.current).unwrap().len()
}

#[test]
fn a_log_exactly_at_its_limit_keeps_its_records_and_only_going_past_it_rotates() {
    let record_len = measured_record_len("record 0");

    // Two records fill the limit exactly: the third one is the first past it.
    let directory = tempdir().unwrap();
    let (log, files) = open_log(directory.path(), 2 * record_len);
    for index in 1..=3 {
        log.info("rotation", format_args!("record {index}"));
    }
    assert!(log.flush(FLUSH_TIMEOUT));
    assert_eq!(
        record_messages(&fs::read_to_string(&files.previous).unwrap()),
        ["record 1", "record 2"]
    );
    assert_eq!(
        record_messages(&fs::read_to_string(&files.current).unwrap()),
        ["record 3"]
    );

    // One byte less and the second record already goes past it.
    let directory = tempdir().unwrap();
    let (log, files) = open_log(directory.path(), 2 * record_len - 1);
    for index in 1..=3 {
        log.info("rotation", format_args!("record {index}"));
    }
    assert!(log.flush(FLUSH_TIMEOUT));
    assert_eq!(
        record_messages(&fs::read_to_string(&files.previous).unwrap()),
        ["record 2"]
    );
    assert_eq!(
        record_messages(&fs::read_to_string(&files.current).unwrap()),
        ["record 3"]
    );
}

#[test]
fn a_file_already_past_the_limit_is_moved_aside_intact_before_the_first_new_record() {
    let directory = tempdir().unwrap();
    let files = LogFiles::beside(&directory.path().join("config.json"));
    let previous_run: String = (0..50)
        .map(|index| format!("2026-12-03T09:00:00.000Z INFO  [sync] previous run {index:02}\n"))
        .collect();
    assert!(previous_run.len() > 512);
    fs::write(&files.current, &previous_run).unwrap();

    let log = DiagnosticLog::open(files.clone(), 512).unwrap();
    log.info("startup", "new run");
    assert!(log.flush(FLUSH_TIMEOUT));

    assert_eq!(file_names(directory.path()), two_log_files());
    assert_eq!(fs::read_to_string(&files.previous).unwrap(), previous_run);
    assert_eq!(
        record_messages(&fs::read_to_string(&files.current).unwrap()),
        ["new run"]
    );
}

#[test]
fn an_existing_previous_log_is_replaced_and_only_two_files_remain() {
    let directory = tempdir().unwrap();
    let files = LogFiles::beside(&directory.path().join("config.json"));
    {
        let log = DiagnosticLog::open(files.clone(), 1024 * 1024).unwrap();
        log.info("startup", "earlier run");
        assert!(log.flush(FLUSH_TIMEOUT));
    }
    fs::write(&files.previous, "stale previous log\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&files.previous, fs::Permissions::from_mode(0o644)).unwrap();
    }

    // Any new record goes past a limit of one byte.
    let log = DiagnosticLog::open(files.clone(), 1).unwrap();
    log.info("startup", "later run");
    assert!(log.flush(FLUSH_TIMEOUT));

    assert_eq!(file_names(directory.path()), two_log_files());
    let previous = fs::read_to_string(&files.previous).unwrap();
    assert!(!previous.contains("stale previous log"), "{previous}");
    assert_eq!(record_messages(&previous), ["earlier run"]);
    assert_eq!(
        record_messages(&fs::read_to_string(&files.current).unwrap()),
        ["later run"]
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [&files.current, &files.previous] {
            let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", path.display());
        }
    }
}

/// A log left readable by others (restored from a backup or a sync tool) must not stay so
/// once EmuSync writes to it: it holds paths and the names of the user's games.
#[cfg(unix)]
#[test]
fn a_log_found_readable_by_others_ends_up_private() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempdir().unwrap();
    let files = LogFiles::beside(&directory.path().join("config.json"));
    fs::write(&files.current, "a record restored from a backup\n").unwrap();
    fs::set_permissions(&files.current, fs::Permissions::from_mode(0o644)).unwrap();

    // A small limit, so the restored file also becomes the previous log.
    let log = DiagnosticLog::open(files.clone(), 40).unwrap();
    log.info("startup", "first record after the restore");
    assert!(log.flush(FLUSH_TIMEOUT));

    for path in [&files.current, &files.previous] {
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", path.display());
    }
}

#[test]
fn when_the_previous_log_cannot_be_replaced_the_current_one_starts_again_instead_of_growing() {
    let directory = tempdir().unwrap();
    let files = LogFiles::beside(&directory.path().join("config.json"));
    // A folder where the previous log should go: the move fails every time.
    fs::create_dir(&files.previous).unwrap();
    fs::write(files.previous.join("keep.txt"), "not a log").unwrap();
    let max_bytes = 300;

    let log = DiagnosticLog::open(files.clone(), max_bytes).unwrap();
    for index in 0..40 {
        log.info("rotation", format_args!("record number {index:02}"));
    }
    assert!(log.flush(FLUSH_TIMEOUT));

    let current = fs::read_to_string(&files.current).unwrap();
    assert!(current.len() as u64 <= max_bytes, "{} bytes", current.len());
    let logged = record_messages(&current);
    assert_eq!(logged.last().map(String::as_str), Some("record number 39"));
    assert_eq!(
        fs::read_to_string(files.previous.join("keep.txt")).unwrap(),
        "not a log"
    );
    assert_eq!(file_names(directory.path()), two_log_files());
}

/// A run killed in the middle of a write leaves the file without its last newline; the
/// next run's first record must still be a line of its own.
#[test]
fn the_first_record_after_a_cut_off_run_starts_on_its_own_line() {
    let directory = tempdir().unwrap();
    let files = LogFiles::beside(&directory.path().join("config.json"));
    let cut_off = "2026-12-03T09:00:00.000Z ERROR [sync] uploading 'PS2' fail";
    fs::write(&files.current, cut_off).unwrap();

    let log = DiagnosticLog::open(files.clone(), 1024 * 1024).unwrap();
    log.info("startup", "next run");
    assert!(log.flush(FLUSH_TIMEOUT));

    let text = fs::read_to_string(&files.current).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert_eq!(lines[0], cut_off);
    assert!(starts_with_utc_timestamp(lines[1]), "{text}");
    assert!(lines[1].ends_with(" [startup] next run"), "{text}");
}
