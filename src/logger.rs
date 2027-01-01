use chrono::Local;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixDatagram;
use std::sync::{Mutex, OnceLock};

/// Persistent log file — written alongside stderr and journal so logs are always available
static LOG_FILE: Mutex<Option<LogSink>> = Mutex::new(None);

/// Size cap of the live log file; one backup of the same size is kept.
const MAX_LOG_LEN: u64 = 5 * 1024 * 1024;

/// Log file that rotates while running: it lives in `$XDG_RUNTIME_DIR` (RAM),
/// so a long session must not grow it without bound.
struct LogSink {
    file: File,
    path: std::path::PathBuf,
    len: u64,
    max_len: u64,
}

impl LogSink {
    fn open(path: std::path::PathBuf, max_len: u64) -> Option<Self> {
        let file = open_log_file_at(&path)?;
        let len = file.metadata().map_or(0, |m| m.len());
        Some(Self {
            file,
            path,
            len,
            max_len,
        })
    }

    fn write_line(&mut self, line: &str) {
        let line_len = line.len() as u64 + 1;
        if self.len > 0 && self.len + line_len > self.max_len {
            self.rotate();
        }
        write_line_best_effort(&mut self.file, line);
        self.len += line_len;
    }

    /// Never logs: called with `LOG_FILE` locked.
    fn rotate(&mut self) {
        if std::fs::rename(&self.path, backup_path(&self.path)).is_err() {
            // No backup possible: drop old lines rather than grow without bound.
            let _ = self.file.set_len(0);
        } else if let Some(file) = open_log_file_at(&self.path) {
            self.file = file;
        }
        self.len = 0;
    }
}

fn backup_path(log_path: &std::path::Path) -> std::path::PathBuf {
    log_path.with_extension("log.1")
}

/// Systemd journal socket — sends structured log datagrams directly to systemd-journald
static JOURNAL_SOCKET: Mutex<Option<UnixDatagram>> = Mutex::new(None);

/// Syslog priority for a log `level` (`ERROR`/`FATAL PANIC` -> 3, `WARN` -> 4,
/// `INFO` -> 6, `DEBUG` -> 7).
pub fn priority_for_level(level: &str) -> &'static str {
    match level {
        "ERROR" | "FATAL PANIC" => "3",
        "WARN" => "4",
        "INFO" => "6",
        "DEBUG" => "7",
        _ => "6",
    }
}

/// Format one human-readable log line: `[ts] [LEVEL] [tag] message`.
pub fn format_log_line(ts: &str, level: &str, tag: &str, content: &str) -> String {
    format!("[{}] [{: <5}] [{}] {}", ts, level, tag, content)
}

fn append_journal_field(out: &mut Vec<u8>, key: &str, value: &str) {
    if !value.contains('\n') && !value.contains('\r') {
        out.extend_from_slice(key.as_bytes());
        out.push(b'=');
        out.extend_from_slice(value.as_bytes());
        out.push(b'\n');
    } else {
        out.extend_from_slice(key.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(&(value.len() as u64).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
        out.push(b'\n');
    }
}

/// Encode a systemd-journal native datagram payload for `tag`/`content`/`priority`.
/// Multiline fields use journald's binary length-prefixed encoding so errors are not dropped.
pub fn encode_journal_payload(tag: &str, content: &str, priority: &str) -> Vec<u8> {
    let message = format!("[{tag}] {content}");
    let mut out = Vec::with_capacity(message.len() + tag.len() + 64);
    append_journal_field(&mut out, "MESSAGE", &message);
    append_journal_field(&mut out, "SYSLOG_IDENTIFIER", "niri-bar");
    append_journal_field(&mut out, "PRIORITY", priority);
    append_journal_field(&mut out, "NIRI_TAG", tag);
    out
}

/// True when debug logging is enabled via `RUST_LOG` (contains
/// `debug`/`trace` or equals `1`) or `NIRI_BAR_DEBUG=1`/`true`.
pub fn parse_debug_flag(rust_log: Option<&str>, niri_debug: Option<&str>) -> bool {
    if let Some(v) = rust_log {
        let l = v.to_lowercase();
        if l.contains("debug") || l.contains("trace") || l == "1" {
            return true;
        }
    }
    if let Some(v) = niri_debug {
        if v == "1" || v.eq_ignore_ascii_case("true") {
            return true;
        }
    }
    false
}

fn write_line_best_effort(writer: &mut impl Write, line: &str) {
    let _ = writeln!(writer, "{line}");
}

/// Write a pre-formatted log line to stderr, file, and systemd journal.
pub fn emit(level: &str, tag: &str, content: &str) {
    let ts = timestamp();
    let formatted = format_log_line(&ts, level, tag, content);

    // 1. Output to stderr (never use eprintln!: a closed/broken stderr would
    //    panic inside the panic hook and abort the process).
    write_line_best_effort(&mut std::io::stderr(), &formatted);

    // 2. Output to log file
    if let Ok(mut guard) = LOG_FILE.lock() {
        if let Some(ref mut sink) = *guard {
            sink.write_line(&formatted);
        }
    }

    // 3. Output to systemd journal
    if let Ok(guard) = JOURNAL_SOCKET.lock() {
        if let Some(ref sock) = *guard {
            let priority = priority_for_level(level);
            let payload = encode_journal_payload(tag, content, priority);
            let _ = sock.send(&payload);
        }
    }
}

#[macro_export]
macro_rules! log_info {
    ($tag:expr, $($arg:tt)*) => {
        $crate::logger::emit("INFO", $tag, &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_warn {
    ($tag:expr, $($arg:tt)*) => {
        $crate::logger::emit("WARN", $tag, &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_error {
    ($tag:expr, $($arg:tt)*) => {
        $crate::logger::emit("ERROR", $tag, &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_debug {
    ($tag:expr, $($arg:tt)*) => {
        if $crate::logger::is_debug_enabled() {
            $crate::logger::emit("DEBUG", $tag, &format!($($arg)*));
        }
    };
}

/// Current local timestamp for log lines (`%Y-%m-%d %H:%M:%S%.3f`).
pub fn timestamp() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

/// True when debug logging is currently enabled (see [`parse_debug_flag`]).
pub fn is_debug_enabled() -> bool {
    static DEBUG_ENABLED: OnceLock<bool> = OnceLock::new();
    *DEBUG_ENABLED.get_or_init(|| {
        let rust_log = std::env::var("RUST_LOG").ok();
        let niri_debug = std::env::var("NIRI_BAR_DEBUG").ok();
        parse_debug_flag(rust_log.as_deref(), niri_debug.as_deref())
    })
}

fn current_uid() -> Option<u32> {
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

fn log_file_path() -> Option<std::path::PathBuf> {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.trim().is_empty() {
            return Some(std::path::PathBuf::from(dir).join("niri-bar.log"));
        }
    }
    // Per-UID fallback (no predictable /tmp symlink target).
    if let Some(uid) = current_uid() {
        return Some(std::path::PathBuf::from(format!("/tmp/niri-bar-{uid}.log")));
    }
    None
}

fn open_log_file_at(log_path: &std::path::Path) -> Option<File> {
    // Refuse symlinks (same-user hijack → append to victim file).
    if let Ok(meta) = std::fs::symlink_metadata(log_path) {
        if meta.file_type().is_symlink() {
            write_line_best_effort(
                &mut std::io::stderr(),
                &format!("niri-bar: refusing to log to symlink {log_path:?}"),
            );
            return None;
        }
        if should_rotate_log(meta.len()) {
            let _ = std::fs::rename(log_path, backup_path(log_path));
        }
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log_path)
        .ok()
}

fn open_log_file() -> Option<LogSink> {
    LogSink::open(log_file_path()?, MAX_LOG_LEN)
}

/// Pure rotation decision for tests: true when `len` exceeds the 5MB cap.
pub fn should_rotate_log(len: u64) -> bool {
    len > MAX_LOG_LEN
}

fn open_journal_socket() -> Option<UnixDatagram> {
    let sock = UnixDatagram::unbound().ok()?;
    sock.connect("/run/systemd/journal/socket").ok()?;
    Some(sock)
}

/// Initialize stderr + file + journald logging and install the panic hook.
///
/// Log file: `$XDG_RUNTIME_DIR/niri-bar.log`, falling back to
/// per-UID `/tmp/niri-bar-<uid>.log` (symlinks refused). Rotated at 5MB, including while running.
/// Journald via `/run/systemd/journal/socket` when present.
/// Panics are reported as `FATAL PANIC` with location.
pub fn init_logger() {
    // Open the persistent log file
    if let Some(sink) = open_log_file() {
        if let Ok(mut guard) = LOG_FILE.lock() {
            *guard = Some(sink);
        }
    }

    // Connect to systemd journal socket
    if let Some(sock) = open_journal_socket() {
        if let Ok(mut guard) = JOURNAL_SOCKET.lock() {
            *guard = Some(sock);
        }
    }

    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".into());

        let msg = match info.payload().downcast_ref::<&str>() {
            Some(s) => *s,
            None => match info.payload().downcast_ref::<String>() {
                Some(s) => s.as_str(),
                None => "unspecified error payload",
            },
        };

        emit("FATAL PANIC", "panic", &format!("at {}: {}", loc, msg));
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_rotate_log() {
        assert!(!should_rotate_log(0));
        assert!(!should_rotate_log(5 * 1024 * 1024));
        assert!(should_rotate_log(5 * 1024 * 1024 + 1));
    }

    #[test]
    fn test_priority_for_level() {
        assert_eq!(priority_for_level("ERROR"), "3");
        assert_eq!(priority_for_level("FATAL PANIC"), "3");
        assert_eq!(priority_for_level("WARN"), "4");
        assert_eq!(priority_for_level("INFO"), "6");
        assert_eq!(priority_for_level("DEBUG"), "7");
        assert_eq!(priority_for_level("UNKNOWN"), "6");
    }

    #[test]
    fn test_format_log_line() {
        let formatted = format_log_line("2026-09-01 12:00:00.000", "INFO", "taskbar", "Window 42 focused");
        assert_eq!(
            formatted,
            "[2026-09-01 12:00:00.000] [INFO ] [taskbar] Window 42 focused"
        );
    }

    #[test]
    fn test_format_journal_payload() {
        let payload = encode_journal_payload("volume", "Volume changed to 80%", "6");
        let text = String::from_utf8(payload).unwrap();
        assert!(text.contains("MESSAGE=[volume] Volume changed to 80%"));
        assert!(text.contains("SYSLOG_IDENTIFIER=niri-bar"));
        assert!(text.contains("PRIORITY=6"));
        assert!(text.contains("NIRI_TAG=volume"));
    }

    #[test]
    fn test_parse_debug_flag() {
        // RUST_LOG variants
        assert!(parse_debug_flag(Some("debug"), None));
        assert!(parse_debug_flag(Some("niri_bar=trace"), None));
        assert!(parse_debug_flag(Some("1"), None));
        assert!(!parse_debug_flag(Some("info"), None));
        assert!(!parse_debug_flag(Some("warn"), None));

        // NIRI_BAR_DEBUG variants
        assert!(parse_debug_flag(None, Some("1")));
        assert!(parse_debug_flag(None, Some("true")));
        assert!(parse_debug_flag(None, Some("TRUE")));
        assert!(!parse_debug_flag(None, Some("0")));
        assert!(!parse_debug_flag(None, Some("false")));

        // Both None
        assert!(!parse_debug_flag(None, None));
    }

    #[test]
    fn test_timestamp_non_empty() {
        let ts = timestamp();
        assert!(!ts.is_empty());
        assert!(ts.contains('-'));
        assert!(ts.contains(':'));
    }

    #[test]
    fn test_format_journal_payload_multiline_uses_binary_framing() {
        let long_tail = "x".repeat(150);
        let msg = format!("line1\n{long_tail}");
        let bytes = encode_journal_payload("config", &msg, "4");
        let expected_msg = format!("[config] {msg}");
        let mut expected_prefix = Vec::new();
        expected_prefix.extend_from_slice(b"MESSAGE\n");
        expected_prefix.extend_from_slice(&(expected_msg.len() as u64).to_le_bytes());
        expected_prefix.extend_from_slice(expected_msg.as_bytes());
        expected_prefix.push(b'\n');
        assert!(
            bytes.starts_with(&expected_prefix),
            "Multiline journald MESSAGE must use binary framing (MESSAGE\\n<u64 LE><bytes>\\n)"
        );
        assert!(bytes.ends_with(b"SYSLOG_IDENTIFIER=niri-bar\nPRIORITY=4\nNIRI_TAG=config\n"));
    }

    #[test]
    fn test_current_uid_succeeds_on_linux() {
        assert!(current_uid().is_some());
    }

    #[test]
    fn test_open_log_file_at_sets_0600_and_refuses_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::util::TestTempDir::new("logger");

        let log_path = dir.join("niri-bar.log");
        let file = open_log_file_at(&log_path).expect("log file must open");
        let mode = file.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "Log file must be owner-only (0600), got {mode:o}");
        drop(file);

        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "secret").unwrap();
        let link_path = dir.join("sym.log");
        std::os::unix::fs::symlink(&victim, &link_path).unwrap();
        assert!(
            open_log_file_at(&link_path).is_none(),
            "Symlink log target must be refused"
        );
    }

    #[test]
    fn test_log_rotates_while_running_and_stays_bounded() {
        const MAX: u64 = 1000;
        let dir = crate::util::TestTempDir::new("logger_rotate");
        let path = dir.join("niri-bar.log");
        let backup = dir.join("niri-bar.log.1");
        let mut sink = LogSink::open(path.clone(), MAX).expect("log file must open");
        let size = |p: &std::path::Path| std::fs::metadata(p).map_or(0, |m| m.len());

        for i in 0..200 {
            sink.write_line(&format!("line {i:03} {}", "x".repeat(40)));
            assert!(size(&path) <= MAX, "live log exceeded cap at line {i}: {}", size(&path));
            assert!(
                size(&backup) <= MAX,
                "backup exceeded cap at line {i}: {}",
                size(&backup)
            );
        }

        // Rotation loses nothing at the seam: backup + live end with consecutive lines.
        let all = std::fs::read_to_string(&backup).unwrap() + &std::fs::read_to_string(&path).unwrap();
        let ids: Vec<u32> = all.lines().map(|l| l[5..8].parse().unwrap()).collect();
        assert_eq!(ids.last(), Some(&199));
        assert!(ids.windows(2).all(|w| w[1] == w[0] + 1), "lines lost across rotation");
    }

    #[test]
    fn test_log_stays_bounded_when_backup_cannot_be_written() {
        const MAX: u64 = 1000;
        let dir = crate::util::TestTempDir::new("logger_norename");
        let path = dir.join("niri-bar.log");
        // A directory at the backup path makes the rename fail.
        std::fs::create_dir(dir.join("niri-bar.log.1")).unwrap();
        let mut sink = LogSink::open(path.clone(), MAX).expect("log file must open");
        for _ in 0..100 {
            sink.write_line(&"x".repeat(50));
            assert!(std::fs::metadata(&path).unwrap().len() <= MAX);
        }
        assert!(std::fs::metadata(&path).unwrap().len() > 0, "logging must continue");
    }

    #[test]
    fn test_write_line_best_effort_ignores_broken_pipe() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "broken pipe"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        // Must never panic when stderr is closed or broken.
        write_line_best_effort(&mut FailingWriter, "fatal panic line");
    }
}
