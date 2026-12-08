//! State files under the state directory, byte-compatible with what the Bash
//! version wrote with `jq -c` (one compact JSON document and a newline):
//!
//! - `proxy_disabled.json`         `[{zone_id, domain, record_id, name, type, content, disabled_at, status}]`
//! - `proxy_disabled_ips.json`     `{"domain": ["ip", ...]}` (legacy: `["ip", ...]`)
//! - `proxy_disabled_clear.json`   `{"domain": epoch}`
//! - `proxy_disabled_outbox.json`  `[{hash, text, created_at, attempts, next_at}]`
//!
//! Writes go through a unique temporary file in the same directory and a
//! rename, like `mktemp` + `mv`.

use serde_json::{Map, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ipmatch::canon_name;

pub struct Paths {
    pub state: PathBuf,
    pub ips: PathBuf,
    pub clear: PathBuf,
    pub outbox: PathBuf,
    pub lock_dir: PathBuf,
    pub lock_file: PathBuf,
}

impl Paths {
    /// `${STATE_FILE%.json}_ips.json` etc.; the lock lives next to the state.
    pub fn new(state: PathBuf) -> Self {
        let s = state.to_string_lossy();
        let base = s.strip_suffix(".json").unwrap_or(&s).to_string();
        let dir = state
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let dir = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        };
        Paths {
            ips: PathBuf::from(format!("{base}_ips.json")),
            clear: PathBuf::from(format!("{base}_clear.json")),
            outbox: PathBuf::from(format!("{base}_outbox.json")),
            lock_dir: dir.join("toggle-proxy.lock.d"),
            lock_file: dir.join("toggle-proxy.lock"),
            state,
        }
    }
}

/// `[[ -s file ]]`
pub fn non_empty(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false)
}

/// `[[ -f file ]]` (regular file, following symlinks)
pub fn is_file(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

/// Parse a file that holds exactly one JSON document. None when missing,
/// empty or unparseable.
pub fn read_json(p: &Path) -> Option<Value> {
    if !non_empty(p) {
        return None;
    }
    let bytes = fs::read(p).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Number of JSON documents in a file and the first one (`jq -s`); None if
/// any part does not parse.
pub fn read_json_stream(p: &Path) -> Option<Vec<Value>> {
    let bytes = fs::read(p).ok()?;
    serde_json::Deserializer::from_slice(&bytes)
        .into_iter::<Value>()
        .collect::<Result<Vec<_>, _>>()
        .ok()
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write `content` + "\n" atomically: unique `<file>.XXXXXX` (mode 0600, like
/// mktemp) in the same directory, then rename over the target.
pub fn atomic_write(file: &Path, content: &str) -> Result<(), ()> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    for _ in 0..100 {
        let mut seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ (u64::from(std::process::id()) << 32)
            ^ TMP_COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        let mut suffix = String::with_capacity(6);
        for _ in 0..6 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            suffix.push(ALPHABET[((seed >> 33) % ALPHABET.len() as u64) as usize] as char);
        }
        let tmp = crate::log::with_suffix(file, &format!(".{suffix}"));
        let f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp);
        let mut f = match f {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(()),
        };
        let ok = f.write_all(content.as_bytes()).is_ok() && f.write_all(b"\n").is_ok();
        drop(f);
        if ok && fs::rename(&tmp, file).is_ok() {
            return Ok(());
        }
        let _ = fs::remove_file(&tmp);
        return Err(());
    }
    Err(())
}

/// Compact JSON like `jq -c`.
pub fn compact(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

/// `jq -r` rendering of a scalar: strings raw, everything else as JSON.
pub fn jq_raw(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => compact(other),
    }
}

/// `.key // empty` with `jq -r`: None for missing, null or false.
pub fn jq_alt(v: &Value, key: &str) -> Option<String> {
    match v.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => None,
        Some(x) => Some(jq_raw(x)),
    }
}

/// `with_entries(.key |= canon)` (a later duplicate overwrites the value and
/// keeps the first position, like jq's from_entries).
pub fn canon_keys(m: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in m {
        out.insert(canon_name(k), v.clone());
    }
    out
}

/// POSIX `cksum` of a text, as "CRC-LENGTH" (the outbox dedupe hash).
pub fn cksum_hash(text: &str) -> String {
    let data = text.as_bytes();
    let mut crc: u32 = 0;
    let mut feed = |b: u8| {
        crc ^= u32::from(b) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    };
    for &b in data {
        feed(b);
    }
    let mut len = data.len() as u64;
    while len > 0 {
        feed((len & 0xff) as u8);
        len >>= 8;
    }
    format!("{}-{}", !crc, data.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cksum_matches_posix() {
        // printf 'hello' | cksum  ->  3287646509 5
        assert_eq!(cksum_hash("hello"), "3287646509-5");
        // printf '' | cksum -> 4294967295 0
        assert_eq!(cksum_hash(""), "4294967295-0");
    }

    #[test]
    fn derived_paths() {
        let p = Paths::new(PathBuf::from("/app/state/proxy_disabled.json"));
        assert_eq!(p.ips, PathBuf::from("/app/state/proxy_disabled_ips.json"));
        assert_eq!(
            p.clear,
            PathBuf::from("/app/state/proxy_disabled_clear.json")
        );
        assert_eq!(
            p.outbox,
            PathBuf::from("/app/state/proxy_disabled_outbox.json")
        );
        assert_eq!(p.lock_dir, PathBuf::from("/app/state/toggle-proxy.lock.d"));
        let p = Paths::new(PathBuf::from("state.db"));
        assert_eq!(p.ips, PathBuf::from("state.db_ips.json"));
        assert_eq!(p.lock_dir, PathBuf::from("./toggle-proxy.lock.d"));
    }

    #[test]
    fn atomic_write_and_raw() {
        let dir = std::env::temp_dir().join(format!("toggle-state-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x.json");
        atomic_write(&f, r#"{"a":1}"#).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "{\"a\":1}\n");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temporary left");
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(jq_raw(&Value::from("x")), "x");
        assert_eq!(jq_raw(&Value::from(2000000000u64)), "2000000000");
        assert_eq!(jq_raw(&Value::Null), "null");
        let v: Value = serde_json::from_str(r#"{"a":null,"b":false,"c":0}"#).unwrap();
        assert_eq!(jq_alt(&v, "a"), None);
        assert_eq!(jq_alt(&v, "b"), None);
        assert_eq!(jq_alt(&v, "c").as_deref(), Some("0"));
    }
}
