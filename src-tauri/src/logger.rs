//! Small size-bounded file logger.
//!
//! Clood is a GUI app, so `eprintln!` output is lost; call diagnostics go to
//! `<data_dir>/clood.log` instead. When the file would exceed [`MAX_LOG_BYTES`] it is
//! rotated to `clood.log.1` (replacing the previous one), so the logs never take more
//! than about twice that on disk. Lines are single-line, length-capped, and anything
//! that looks like an OpenAI API key is redacted. Never pass audio payloads here.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Size at which `clood.log` is rotated to `clood.log.1`.
#[cfg_attr(test, allow(dead_code))]
const MAX_LOG_BYTES: u64 = 1024 * 1024;
/// Longest single log line kept (longer messages are truncated).
const MAX_LINE_CHARS: usize = 2000;

/// After a failed rotation (file held open by a viewer on Windows), wait this long before
/// trying again instead of retrying on every line.
const ROTATION_RETRY: Duration = Duration::from_secs(60);

#[derive(Default)]
struct RotationState {
    last_failed: Option<Instant>,
}

static WRITE_LOCK: Mutex<RotationState> = Mutex::new(RotationState { last_failed: None });

#[cfg_attr(test, allow(dead_code))]
pub fn log_path() -> PathBuf {
    crate::config::data_dir().join("clood.log")
}

/// Appends one timestamped line to the log file (and stderr in debug builds).
pub fn log(message: impl AsRef<str>) {
    let line = format!("{} {}\n", utc_timestamp(), sanitize(message.as_ref()));
    #[cfg(debug_assertions)]
    eprint!("[clood] {line}");
    // Unit tests must not write into the user's real data directory.
    #[cfg(not(test))]
    {
        let mut state = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = append_bounded(&log_path(), &line, MAX_LOG_BYTES, &mut state, Instant::now());
    }
    #[cfg(test)]
    let _ = &WRITE_LOCK;
}

fn append_bounded(
    path: &Path,
    line: &str,
    max_bytes: u64,
    state: &mut RotationState,
    now: Instant,
) -> std::io::Result<()> {
    if let Ok(meta) = fs::metadata(path) {
        let retry_allowed = state
            .last_failed
            .is_none_or(|failed| now.saturating_duration_since(failed) >= ROTATION_RETRY);
        if meta.len() + line.len() as u64 > max_bytes && retry_allowed {
            // rename replaces an existing backup, so the old backup is never deleted first
            // (deleting it and then failing the rename would lose it). On Windows the rename
            // fails while a viewer holds the log open: keep appending rather than going silent,
            // and retry later rather than on every line.
            match fs::rename(path, rotated_path(path)) {
                Ok(()) => state.last_failed = None,
                Err(_) => state.last_failed = Some(now),
            }
        }
    } else if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line.as_bytes())
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".1");
    path.with_file_name(name)
}

/// One line, bounded length, API-key-looking tokens redacted.
fn sanitize(message: &str) -> String {
    let redacted = redact_api_keys(message);
    let mut out: String = redacted
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .take(MAX_LINE_CHARS)
        .collect();
    if redacted.chars().count() > MAX_LINE_CHARS {
        out.push_str(" […]");
    }
    out
}

/// Replaces `sk-…` tokens (OpenAI key format) with `sk-***`.
pub fn redact_api_keys(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("sk-") {
        let boundary_ok = rest[..pos]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        out.push_str(&rest[..pos]);
        let tail = &rest[pos + 3..];
        let token_len = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(tail.len());
        if boundary_ok && token_len >= 8 {
            out.push_str("sk-***");
            rest = &tail[token_len..];
        } else {
            out.push_str("sk-");
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

fn utc_timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let millis = now.subsec_millis();
    let (y, mo, d) = civil_from_days((secs / 86_400) as i64);
    let sod = secs % 86_400;
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        sod / 3600,
        (sod / 60) % 60,
        sod % 60
    )
}

/// Days since 1970-01-01 → (year, month, day) in the proleptic Gregorian calendar.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_api_keys_but_not_ordinary_text() {
        assert_eq!(
            redact_api_keys("Incorrect API key provided: sk-proj-AbCdEf1234567890. Bye"),
            "Incorrect API key provided: sk-***. Bye"
        );
        assert_eq!(redact_api_keys("task-list and sk-short"), "task-list and sk-short");
        assert_eq!(redact_api_keys("risk-assessment"), "risk-assessment");
    }

    #[test]
    fn sanitize_keeps_one_bounded_line() {
        let s = sanitize(&format!("a\nb{}", "x".repeat(MAX_LINE_CHARS * 2)));
        assert!(!s.contains('\n'));
        assert!(s.chars().count() <= MAX_LINE_CHARS + 4);
        assert!(s.starts_with("a b"));
    }

    #[test]
    fn civil_dates_are_correct() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(20_803), (2026, 12, 16));
    }

    #[test]
    fn log_file_is_rotated_when_it_reaches_the_cap() {
        let dir = std::env::temp_dir().join(format!("clood-log-test-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("clood.log");
        let mut state = RotationState::default();
        for i in 0..50 {
            append_bounded(&path, &format!("line {i:03} {}\n", "y".repeat(80)), 1000, &mut state, Instant::now()).unwrap();
        }
        let current = fs::metadata(&path).unwrap().len();
        let rotated = fs::metadata(rotated_path(&path)).unwrap().len();
        assert!(current <= 1000, "current log {current} bytes");
        assert!(rotated <= 1000, "rotated log {rotated} bytes");
        let tail = fs::read_to_string(&path).unwrap();
        assert!(tail.contains("line 049"));
        // The backup is replaced by the newer rotation (no delete-then-rename).
        let backup = fs::read_to_string(rotated_path(&path)).unwrap();
        assert!(!backup.contains("line 000"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_rotation_keeps_logging_and_retries_only_after_a_while() {
        let dir = std::env::temp_dir().join(format!("clood-log-test-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("clood.log");
        // A non-empty directory where the backup goes makes the rename fail.
        let blocker = rotated_path(&path);
        fs::create_dir_all(blocker.join("x")).unwrap();
        let mut state = RotationState::default();
        let t0 = Instant::now();
        let line = format!("{}\n", "z".repeat(99));
        for _ in 0..15 {
            append_bounded(&path, &line, 1000, &mut state, t0).unwrap();
        }
        // Over the cap but still logging, and the failure is remembered.
        assert_eq!(fs::metadata(&path).unwrap().len(), 1500);
        assert_eq!(state.last_failed, Some(t0));
        // The blocker is gone, but within the retry window nothing is attempted.
        fs::remove_dir_all(&blocker).unwrap();
        append_bounded(&path, &line, 1000, &mut state, t0 + Duration::from_secs(30)).unwrap();
        assert!(!blocker.exists());
        // After the window the rotation happens.
        append_bounded(&path, &line, 1000, &mut state, t0 + ROTATION_RETRY).unwrap();
        assert!(blocker.is_file());
        assert_eq!(fs::metadata(&path).unwrap().len(), 100);
        assert!(state.last_failed.is_none());
        let _ = fs::remove_dir_all(dir);
    }
}
