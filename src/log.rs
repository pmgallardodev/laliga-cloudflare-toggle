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
        let line = format!("[{}] [{}] {}\n", timestamp(), level, msg);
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
