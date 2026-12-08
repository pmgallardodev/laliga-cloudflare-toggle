//! Log lines `[YYYY-mm-dd HH:MM:SS] [LEVEL] message` to stdout and appended
//! to the log file, plus size-based rotation (.1 and .2).
//!
//! A failed write never aborts the run: state and notifications matter more
//! than the log. The file is opened per line (O_APPEND), like `>>` in Bash, so
//! a rotation or deletion between lines behaves the same.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct Logger {
    file: PathBuf,
}

impl Logger {
    pub fn new(file: PathBuf) -> Self {
        Logger { file }
    }

    pub fn log(&self, level: &str, msg: &str) {
        let line = format!(
            "[{}] [{}] {}\n",
            timestamp(),
            level,
            sanitize(msg, MAX_LINE)
        );
        let _ = std::io::stdout().lock().write_all(line.as_bytes());
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    pub fn info(&self, msg: &str) {
        self.log("INFO", msg);
    }
    pub fn warn(&self, msg: &str) {
        self.log("WARN", msg);
    }
    pub fn error(&self, msg: &str) {
        self.log("ERROR", msg);
    }
    pub fn dry(&self, msg: &str) {
        self.log("DRY_RUN", msg);
    }

    /// Rotate when the log is larger than `max_bytes` (0 = never): .1 -> .2,
    /// log -> .1. Errors are ignored.
    pub fn rotate(&self, max_bytes: u64) {
        if max_bytes == 0 {
            return;
        }
        let Ok(meta) = std::fs::metadata(&self.file) else {
            return;
        };
        if !meta.is_file() || meta.len() <= max_bytes {
            return;
        }
        let one = with_suffix(&self.file, ".1");
        let _ = std::fs::rename(&one, with_suffix(&self.file, ".2"));
        let _ = std::fs::rename(&self.file, &one);
    }
}

/// Longest message written to the log, in characters.
pub const MAX_LINE: usize = 2000;
/// Longest single external field (feed ISP, Telegram description...).
pub const MAX_FIELD: usize = 300;

/// Text from outside (feed, DNS, Cloudflare, Telegram, state files) made safe
/// for one log line: control characters (newlines included) escaped as
/// `\n`, `\r`, `\t` or `\u{..}`, and at most `max` characters, then "…".
/// Ordinary text comes back unchanged.
pub fn sanitize(s: &str, max: usize) -> std::borrow::Cow<'_, str> {
    if s.chars().count() <= max && !s.chars().any(char::is_control) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::new();
    for (n, c) in s.chars().enumerate() {
        if n >= max {
            out.push('…');
            break;
        }
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    std::borrow::Cow::Owned(out)
}

pub fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Local time like `date '+%Y-%m-%d %H:%M:%S'` (TZ handled by libc, the same
/// way musl's `date` did in the Alpine image). "?" if the clock fails.
pub fn timestamp() -> String {
    // SAFETY: time(NULL) and localtime_r with a valid out pointer are
    // thread-safe libc calls.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return "?".to_string();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_keeps_normal_text_and_neutralises_the_rest() {
        let normal =
            "  [same24] Movistar bloquea 188.114.97.5 (mismo bloque que nuestra 188.114.97.2)";
        assert!(matches!(
            sanitize(normal, MAX_LINE),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(sanitize("→🙂ñ", 3), "→🙂ñ");
        // A feed ISP cannot forge a second log line or terminal escapes
        assert_eq!(
            sanitize(
                "DIGI\n[2026-01-01 00:00:00] [INFO] Hecho.\x1b[2J\t\r",
                MAX_FIELD
            ),
            "DIGI\\n[2026-01-01 00:00:00] [INFO] Hecho.\\u{1b}[2J\\t\\r"
        );
        assert_eq!(sanitize(&"x".repeat(10), 4), "xxxx…");
        assert_eq!(
            sanitize(&"x".repeat(MAX_FIELD + 50), MAX_FIELD)
                .chars()
                .count(),
            MAX_FIELD + 1
        );
    }

    #[test]
    fn log_line_is_one_line() {
        let dir = std::env::temp_dir().join(format!("toggle-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("t.log");
        Logger::new(file.clone()).warn("a\nb");
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.ends_with("[WARN] a\\nb\n"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
