//! The diagnostic log: errors and the operations around them, kept in a file beside the
//! configuration so a failure can be traced after it happened.
//!
//! A record is put into words and cleaned on the caller's thread and written by one
//! background thread, so logging never waits for the disk. Past `MAX_LOG_BYTES` the file
//! becomes the previous log and a new one begins, so the log never holds more than two
//! files. Records are in English. URL queries and fragments, credentials in URLs and the
//! values of known token fields are replaced before a record is queued: the log must never
//! hold what would let someone act on the user's Drive.

use std::{
    ffi::OsString,
    fmt::{self, Display, Write as _},
    fs::{self, File, OpenOptions},
    io::{self, Write as _},
    panic::PanicHookInfo,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, ThreadId},
    time::{Duration, Instant},
};
use time::OffsetDateTime;

/// Past this size the log becomes the previous log and a new one begins.
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// Records waiting for the writer. A record that finds the queue full is dropped and
/// counted, so a burst of errors cannot make a caller wait or memory grow.
const QUEUE_CAPACITY: usize = 1024;

/// Longest message kept in one record; the rest is cut.
const MAX_MESSAGE_BYTES: usize = 16 * 1024;

/// How long a panic waits for its record to reach the file before unwinding goes on.
const PANIC_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// What replaces a secret in a record.
const REDACTED: &str = "<redacted>";

/// Fields whose value is a credential, in `name=value` or JSON `"name": "value"` form.
const SECRET_FIELDS: [&str; 6] = [
    "access_token",
    "refresh_token",
    "id_token",
    "client_secret",
    "code_verifier",
    "upload_id",
];

/// What a URL's `Debug` form (`url::Url`, inside a `reqwest::Error`) shows its query,
/// fragment and password after.
const URL_DEBUG_FIELDS: [&str; 3] = ["query: Some(\"", "fragment: Some(\"", "password: Some(\""];

/// The log file and the previous one it is moved to when it grows past its limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogFiles {
    pub current: PathBuf,
    pub previous: PathBuf,
}

impl LogFiles {
    /// The log of the configuration at `config`: `<name>.log` and `<name>.old.log` beside
    /// it, as its sync state and backups are.
    pub fn beside(config: &Path) -> Self {
        Self {
            current: sibling(config, ".log"),
            previous: sibling(config, ".old.log"),
        }
    }
}

fn sibling(config: &Path, suffix: &str) -> PathBuf {
    let mut name = config
        .file_name()
        .map_or_else(|| OsString::from("emusync"), OsString::from);
    name.push(suffix);
    config.with_file_name(name)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    /// An operation started or ended, or something worth knowing when reading the errors.
    Info,
    Error,
}

impl Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `pad`, so the width in a record's format lines the levels up.
        f.pad(match self {
            Self::Info => "INFO",
            Self::Error => "ERROR",
        })
    }
}

enum Command {
    Record(String),
    /// Answered once every record queued before it is in the file.
    Flush(SyncSender<bool>),
}

struct WriterHandle {
    queue: SyncSender<Command>,
    dropped_records: Arc<AtomicU64>,
    thread: ThreadId,
    path: PathBuf,
}

/// Where records go. Clones share one writer; the default log writes nothing.
#[derive(Clone, Default)]
pub struct DiagnosticLog {
    writer: Option<Arc<WriterHandle>>,
}

impl DiagnosticLog {
    /// A log that writes nothing, for tests and when the file cannot be opened.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Opens `files.current` for appending, creating it, and starts the writer thread.
    /// The folder is created when missing, as on a first run before the configuration
    /// is written.
    pub fn open(files: LogFiles, max_bytes: u64) -> io::Result<Self> {
        if let Some(folder) = files
            .current
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty())
        {
            fs::create_dir_all(folder)?;
        }
        let mut file = open_for_append(&files.current)?;
        if ends_in_partial_line(&files.current) {
            // The next record starts on a line of its own.
            file.write_all(b"\n")?;
        }
        let size_bytes = file.metadata()?.len();
        let (queue, commands) = mpsc::sync_channel(QUEUE_CAPACITY);
        let dropped_records = Arc::new(AtomicU64::new(0));
        let path = files.current.clone();
        let writer = FileWriter {
            files,
            file: Some(file),
            size_bytes,
            max_bytes,
            dropped_records: dropped_records.clone(),
            has_lost_records: false,
        };
        let thread = thread::Builder::new()
            .name("emusync-log".into())
            .spawn(move || writer.run(commands))?;
        Ok(Self {
            writer: Some(Arc::new(WriterHandle {
                queue,
                dropped_records,
                thread: thread.thread().id(),
                path,
            })),
        })
    }

    /// The file records are written to, if this log writes any.
    pub fn path(&self) -> Option<&Path> {
        self.writer.as_deref().map(|writer| writer.path.as_path())
    }

    pub fn info(&self, topic: &'static str, message: impl Display) {
        self.record(Level::Info, topic, message);
    }

    pub fn error(&self, topic: &'static str, message: impl Display) {
        self.record(Level::Error, topic, message);
    }

    /// Queues one record; never waits for the disk.
    fn record(&self, level: Level, topic: &'static str, message: impl Display) {
        let Some(writer) = &self.writer else {
            return;
        };
        let line = format_record(
            OffsetDateTime::now_utc(),
            level,
            topic,
            &message.to_string(),
        );
        if let Err(TrySendError::Full(_)) = writer.queue.try_send(Command::Record(line)) {
            writer.dropped_records.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Waits until every record queued before this call is in the file, for at most
    /// `timeout`. Returns whether they are: false also when a record since the previous
    /// flush could not be written. The writer thread cannot wait for itself.
    pub fn flush(&self, timeout: Duration) -> bool {
        let Some(writer) = &self.writer else {
            return true;
        };
        if thread::current().id() == writer.thread {
            return false;
        }
        // A timeout too long to add to now waits without a deadline.
        let deadline = Instant::now().checked_add(timeout);
        let is_past_deadline = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
        let (written_tx, written_rx) = mpsc::sync_channel(1);
        let mut command = Command::Flush(written_tx);
        loop {
            match writer.queue.try_send(command) {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) => {
                    if is_past_deadline() {
                        return false;
                    }
                    command = returned;
                    thread::sleep(Duration::from_millis(5));
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        let answer = match deadline {
            Some(deadline) => {
                written_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            }
            None => written_rx
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        answer.unwrap_or(false)
    }
}

struct FileWriter {
    files: LogFiles,
    /// `None` while the file cannot be opened; each record tries again.
    file: Option<File>,
    size_bytes: u64,
    max_bytes: u64,
    dropped_records: Arc<AtomicU64>,
    /// Whether a record since the last flush could not be written.
    has_lost_records: bool,
}

impl FileWriter {
    /// Writes records until every `DiagnosticLog` is gone.
    fn run(mut self, commands: Receiver<Command>) {
        for command in commands {
            self.write_dropped_count();
            match command {
                Command::Record(line) => self.write(&line),
                Command::Flush(written) => {
                    let _ = written.send(!std::mem::take(&mut self.has_lost_records));
                }
            }
        }
    }

    fn write_dropped_count(&mut self) {
        let dropped = self.dropped_records.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            let line = format_record(
                OffsetDateTime::now_utc(),
                Level::Error,
                "log",
                &format!(
                    "{dropped} records were dropped: they arrived faster than they could be written"
                ),
            );
            self.write(&line);
        }
    }

    fn write(&mut self, line: &str) {
        let line_bytes = line.len() as u64;
        if self.size_bytes > 0 && self.size_bytes.saturating_add(line_bytes) > self.max_bytes {
            self.rotate();
        }
        if self.file.is_none() {
            self.reopen();
        }
        // A record that cannot be written is lost: there is nowhere left to report it but
        // the next flush.
        let is_written = self
            .file
            .as_mut()
            .is_some_and(|file| file.write_all(line.as_bytes()).is_ok());
        if is_written {
            self.size_bytes = self.size_bytes.saturating_add(line_bytes);
        } else {
            self.has_lost_records = true;
        }
    }

    /// Makes the current file the previous log and starts an empty one.
    fn rotate(&mut self) {
        // Closed first: Windows does not rename a file this process holds open.
        self.file = None;
        if fs::rename(&self.files.current, &self.files.previous).is_err() {
            // Without a previous log the file would grow without limit; start it again.
            // Truncating an existing file keeps its permissions (0600). A handle opened
            // only to append cannot truncate on Windows, so this one opens to write.
            let _ = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&self.files.current);
        }
        self.reopen();
    }

    fn reopen(&mut self) {
        match open_for_append(&self.files.current) {
            Ok(file) => {
                self.size_bytes = file.metadata().map_or(0, |metadata| metadata.len());
                self.file = Some(file);
            }
            Err(_) => self.file = None,
        }
    }
}

/// Only the user may read the log: it holds paths and the names of their games.
/// A log found with wider permissions (restored from a backup, copied by hand) is made
/// private too.
fn open_for_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Whether the file at `path` holds something that does not end in a newline, as a run
/// cut off in the middle of a record leaves it.
fn ends_in_partial_line(path: &Path) -> bool {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut last_byte = [0_u8; 1];
    file.seek(SeekFrom::End(-1)).is_ok()
        && file.read_exact(&mut last_byte).is_ok()
        && last_byte[0] != b'\n'
}

/// One record: `<UTC time> <LEVEL> [<topic>] <message>`, ending in a newline. Each further
/// line of the message is indented, so no message can pass for a record of its own.
fn format_record(at: OffsetDateTime, level: Level, topic: &str, message: &str) -> String {
    let message = redact_secrets(message);
    let (message, cut_bytes) = cut_to_limit(&message);
    let mut line = String::with_capacity(message.len() + 48);
    let _ = write!(
        line,
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z {level:<5} [{topic}] ",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        at.millisecond(),
    );
    for (index, text) in message.lines().enumerate() {
        if index > 0 {
            line.push_str("\n    ");
        }
        line.extend(
            text.chars()
                .map(|c| if c.is_control() && c != '\t' { ' ' } else { c }),
        );
    }
    if cut_bytes > 0 {
        let _ = write!(line, " … ({cut_bytes} more bytes cut)");
    }
    line.push('\n');
    line
}

fn cut_to_limit(message: &str) -> (&str, usize) {
    if message.len() <= MAX_MESSAGE_BYTES {
        return (message, 0);
    }
    let end = message.floor_char_boundary(MAX_MESSAGE_BYTES);
    (&message[..end], message.len() - end)
}

/// `text` without URL queries and fragments, credentials in URLs (also in a URL's
/// `Debug` form), bearer tokens and the values of `SECRET_FIELDS`.
fn redact_secrets(text: &str) -> String {
    let mut redacted = redact_urls(text);
    for field in SECRET_FIELDS {
        redacted = redact_values_after(&redacted, field, SecretValue::Assigned);
    }
    for field in URL_DEBUG_FIELDS {
        redacted = redact_values_after(&redacted, field, SecretValue::DebugString);
    }
    redact_values_after(&redacted, "Bearer ", SecretValue::Following)
}

/// Keeps each URL's scheme, host and path. Its query and fragment can carry a capability
/// (a resumable upload session, an authorization code) and its user information a
/// password, so both are replaced.
fn redact_urls(text: &str) -> String {
    let mut redacted = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(separator) = rest.find("://") {
        let scheme_start = rest[..separator]
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            .last()
            .map_or(separator, |(index, _)| index);
        let body_start = separator + "://".len();
        redacted.push_str(&rest[..body_start]);
        let after = &rest[body_start..];
        if scheme_start == separator {
            rest = after;
            continue;
        }
        let body_len = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
            .unwrap_or(after.len());
        redact_url_body(&after[..body_len], &mut redacted);
        rest = &after[body_len..];
    }
    redacted.push_str(rest);
    redacted
}

/// `body` is what follows `scheme://`: authority, path, query and fragment.
fn redact_url_body(body: &str, redacted: &mut String) {
    let authority_len = body.find(['/', '?', '#']).unwrap_or(body.len());
    let (authority, tail) = body.split_at(authority_len);
    match authority.rfind('@') {
        Some(at) => {
            redacted.push_str(REDACTED);
            redacted.push_str(&authority[at..]);
        }
        None => redacted.push_str(authority),
    }
    match tail.find(['?', '#']) {
        Some(query_start) => {
            redacted.push_str(&tail[..=query_start]);
            redacted.push_str(REDACTED);
            // Errors print their URL in parentheses: keep the one that closes it.
            if tail.ends_with(')') {
                redacted.push(')');
            }
        }
        None => redacted.push_str(tail),
    }
}

/// Where a secret's value is, relative to the marker that names it.
#[derive(Clone, Copy)]
enum SecretValue {
    /// After `=` or `:`, optionally quoted and spaced, as in a form or JSON (also JSON
    /// printed with `Debug`, whose quotes are escaped). Ends at the first delimiter.
    Assigned,
    /// Right after the marker. Ends at the first delimiter.
    Following,
    /// Right after the marker, inside a `Debug` string: ends only at its closing quote,
    /// because `&`, `,` and `;` are not escaped there.
    DebugString,
}

/// Replaces the value after each `marker`.
fn redact_values_after(text: &str, marker: &str, kind: SecretValue) -> String {
    let mut redacted = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(found) = rest.find(marker) {
        let marker_end = found + marker.len();
        redacted.push_str(&rest[..marker_end]);
        let after = &rest[marker_end..];
        let prefix_len = match kind {
            SecretValue::Assigned => match assignment_prefix_len(after) {
                Some(len) => len,
                None => {
                    rest = after;
                    continue;
                }
            },
            SecretValue::Following | SecretValue::DebugString => 0,
        };
        redacted.push_str(&after[..prefix_len]);
        let value = &after[prefix_len..];
        let value_len = match kind {
            SecretValue::DebugString => debug_string_len(value),
            SecretValue::Assigned | SecretValue::Following => value
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            '"' | '\'' | '\\' | '&' | ',' | ';' | '}' | ')' | ']' | '<' | '>'
                        )
                })
                .unwrap_or(value.len()),
        };
        if value_len > 0 {
            redacted.push_str(REDACTED);
        }
        rest = &value[value_len..];
    }
    redacted.push_str(rest);
    redacted
}

/// The length of a `Debug` string's contents before its closing quote; `\` escapes the
/// character after it.
fn debug_string_len(value: &str) -> usize {
    let mut characters = value.char_indices();
    while let Some((index, character)) = characters.next() {
        match character {
            '\\' => {
                characters.next();
            }
            '"' => return index,
            _ => {}
        }
    }
    value.len()
}

/// The length of a quote, spaces, `=` or `:`, spaces and a quote before a value, if
/// `after` starts with an assignment. A quote may be escaped (`\"`), as in JSON printed
/// with `Debug`.
fn assignment_prefix_len(after: &str) -> Option<usize> {
    let bytes = after.as_bytes();
    let quote_len = |index: usize| match (bytes.get(index), bytes.get(index + 1)) {
        (Some(b'"'), _) => 1,
        (Some(b'\\'), Some(b'"')) => 2,
        _ => 0,
    };
    let mut index = quote_len(0);
    while bytes.get(index) == Some(&b' ') {
        index += 1;
    }
    if !matches!(bytes.get(index), Some(b'=' | b':')) {
        return None;
    }
    index += 1;
    while bytes.get(index) == Some(&b' ') {
        index += 1;
    }
    index += quote_len(index);
    Some(index)
}

/// `error` followed by each cause its own message does not already include.
pub fn error_chain(error: &(dyn std::error::Error + '_)) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_message = cause.to_string();
        if !message.contains(&cause_message) {
            message.push_str(": ");
            message.push_str(&cause_message);
        }
        source = cause.source();
    }
    message
}

/// Records every panic with its thread, place and message, then lets the previous hook
/// report it as before. Process-wide: install it once, from `main`.
pub fn install_panic_hook(log: DiagnosticLog) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log.error("panic", panic_message(info));
        // The panic may end the process: the record must be in the file first.
        log.flush(PANIC_FLUSH_TIMEOUT);
        previous(info);
    }));
}

/// `thread '<name>' panicked at <file>:<line>:<column>: <message>`.
fn panic_message(info: &PanicHookInfo<'_>) -> String {
    let thread = thread::current();
    let thread_name = thread.name().unwrap_or("unnamed");
    let location = info.location().map_or_else(
        || "an unknown location".to_owned(),
        |location| {
            format!(
                "{}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            )
        },
    );
    let payload = info.payload_as_str().unwrap_or("(no message)");
    format!("thread '{thread_name}' panicked at {location}: {payload}")
}

/// The operating system and architecture, and on Linux the distribution's name.
pub fn system_description() -> String {
    let description = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    #[cfg(target_os = "linux")]
    if let Some(name) = fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|os_release| os_release_pretty_name(&os_release))
    {
        return format!("{description}, {name}");
    }
    description
}

#[cfg(target_os = "linux")]
fn os_release_pretty_name(os_release: &str) -> Option<String> {
    os_release
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
        .map(|value| value.trim().trim_matches('"').to_owned())
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_is_one_timestamped_line_with_its_continuations_indented() {
        let at = OffsetDateTime::from_unix_timestamp_nanos(1_764_844_530_123_000_000).unwrap();
        let line = format_record(at, Level::Error, "sync", "first\r\nsecond\nthird\u{7}");
        assert_eq!(
            line,
            "2025-12-04T10:35:30.123Z ERROR [sync] first\n    second\n    third \n"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_distribution_name_comes_from_pretty_name() {
        let os_release = "NAME=\"Debian\"\nPRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\n";
        assert_eq!(
            os_release_pretty_name(os_release).as_deref(),
            Some("Debian GNU/Linux 12 (bookworm)")
        );
        assert_eq!(os_release_pretty_name("PRETTY_NAME=\"\"\n"), None);
    }
}
