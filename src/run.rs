//! One check (what `toggle-proxy.sh` did per execution): lock, rotate the log,
//! validate config and state files, flush the Telegram outbox, fetch the
//! hayahora feed once, then per domain reconcile pending intents, find our
//! Cloudflare IPs, decide and toggle the proxy, and finally clean up and send
//! the alerts.
//!
//! Log texts, Telegram texts, Cloudflare calls, state formats and exit codes
//! are the Bash version's; the parity harness (tests/parity.sh) diffs both.

use serde_json::{Map, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::dns::{self, Query, Resolver, Server};
use crate::env::Env;
use crate::feed::{self, Feed};
use crate::http::Http;
use crate::ipmatch::{self, canon_name, epoch_of, in_scope, parse_uint, restore_due, tg_part};
use crate::log::{sanitize, Logger, MAX_FIELD};
use crate::state::{self, atomic_write, compact, jq_alt, jq_raw, Paths};

/// Set by the signal thread on TERM/INT; checked between external calls.
pub static INTERRUPTED: AtomicBool = AtomicBool::new(false);

const TELEGRAM_TEXT_BUDGET: usize = 3500;
const CF_API_BASE: &str = "https://api.cloudflare.com/client/v4";
const TELEGRAM_API_BASE: &str = "https://api.telegram.org";
const HAYAHORA_API: &str = "https://hayahora.futbol/estado/data.json";
const PROTECTED_DOMAINS_BUILTIN: &str = "media.upload-post.com";
const OUTBOX_MAX: usize = 20;
const CF_MAX_PAGES: u64 = 50;
const MAX_CANDIDATE_HOSTS: usize = 10;
const LOCK_STALE_MINUTES: u64 = 30;
/// Upper bound for one DNS batch: a 2 s UDP round, the next system
/// nameservers if the first one is silent, and 2 s of TCP retries.
const DNS_DEADLINE: Duration = Duration::from_secs(6);
const DEFAULT_DNS_QUERY_ROUNDS: usize = 3;
const DNS_RESOLVERS: [Ipv4Addr; 3] = [
    Ipv4Addr::new(1, 1, 1, 1),
    Ipv4Addr::new(8, 8, 8, 8),
    Ipv4Addr::new(9, 9, 9, 9),
];
const ECS_RESOLVER: Ipv4Addr = Ipv4Addr::new(8, 8, 8, 8);
/// Movistar, Vodafone, Orange, DIGI, MasMovil
const ES_ECS_SUBNETS: [(Ipv4Addr, u8); 5] = [
    (Ipv4Addr::new(80, 58, 0, 0), 16),
    (Ipv4Addr::new(62, 37, 0, 0), 16),
    (Ipv4Addr::new(90, 160, 0, 0), 16),
    (Ipv4Addr::new(79, 116, 0, 0), 16),
    (Ipv4Addr::new(37, 29, 0, 0), 16),
];

/// Early termination with an exit code (`exit N` in the Bash script).
#[derive(Debug)]
pub struct Exit(pub i32);

type Step<T = ()> = Result<T, Exit>;

/// Run one check. Returns the process exit code (0, 1, or 143 on a signal).
pub fn run_once(app_dir: &Path) -> i32 {
    let env = match Env::with_dotenv(app_dir) {
        Ok(env) => env,
        Err(e) => {
            // Never guess a value (DRY_RUN above all) from a file we cannot
            // read like Bash would: refuse to run
            let penv = Env::process();
            let log_file = penv.path_or("LOG_FILE", app_dir.join("logs/toggle-proxy.log"));
            let _ = std::fs::create_dir_all(parent(&log_file));
            Logger::new(log_file).error(&format!(
                "No se pudo interpretar {}: {e}. Abortando sin cambios.",
                app_dir.join(".env").display()
            ));
            return 1;
        }
    };
    let log_file = env.path_or("LOG_FILE", app_dir.join("logs/toggle-proxy.log"));
    let state_file = env.path_or("STATE_FILE", app_dir.join("state/proxy_disabled.json"));
    for dir in [parent(&log_file), parent(&state_file)] {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("mkdir: {}: {}", dir.display(), e);
            return 1;
        }
    }
    let log = Logger::new(log_file);
    let log_max_raw = env.get_or("LOG_MAX_BYTES", "5242880").to_string();
    let (log_max, log_max_ok) = match parse_uint(&log_max_raw, 0, 1_000_000_000_000) {
        Some(n) => (n, true),
        None => (5_242_880, false),
    };
    let paths = Paths::new(state_file);
    let Some(_lock) = take_lock_or_exit(&log, &paths.lock_dir, &paths.lock_file) else {
        return 0;
    };
    log.rotate(log_max);
    if !log_max_ok {
        log.warn(&format!(
            "LOG_MAX_BYTES='{log_max_raw}' no es un numero de bytes. Usando 5242880 (5 MB)."
        ));
    }
    let mut run = Run::new(&env, log, paths);
    match run.body() {
        Ok(()) => 0,
        Err(Exit(143)) => {
            run.log.warn("Senal recibida: saliendo.");
            143
        }
        Err(Exit(code)) => code,
    }
}

fn parent(p: &Path) -> PathBuf {
    match p.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

// --- Lock -------------------------------------------------------------------
//
// Two layers, both next to the state file:
//
// 1. `toggle-proxy.lock`: a kernel lock (flock) on a file that is never
//    removed. Released by the kernel when the process dies, and it works
//    across containers that share the state volume on one host, where PIDs
//    from another PID namespace mean nothing.
// 2. `toggle-proxy.lock.d/` (mkdir + pid), the lock of the Bash version, still
//    taken while holding (1) so that an old Bash container running at the
//    same time during a rolling deploy waits for us, and honoured when a Bash
//    run holds it. Its PID may belong to another container, so a lock.d that
//    is not ours is only considered stale after 30 minutes; one we left
//    ourselves (marked with an `owner` file) is stale as soon as we hold (1).

const LOCK_OWNER: &str = "laliga-toggle";

/// Both locks; on drop the lock.d is removed if it is still ours and the
/// flock is released when the file closes.
pub struct LockGuard {
    dir: PathBuf,
    _file: std::fs::File,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let pid = std::fs::read_to_string(self.dir.join("pid")).unwrap_or_default();
        if pid.trim_end_matches('\n') == std::process::id().to_string() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// Exclusive non-blocking flock on `file`; the open File holds it. Err when
/// another process holds it (or the file cannot be opened at all).
fn flock_file(path: &Path) -> Result<std::fs::File, ()> {
    use std::os::unix::io::AsRawFd;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path);
    let f = f.map_err(|_| ())?;
    // SAFETY: flock on a valid descriptor owned by `f`.
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Ok(f)
    } else {
        Err(())
    }
}

fn take_lock_dir(dir: &Path) -> bool {
    if std::fs::create_dir(dir).is_err() {
        return false;
    }
    let pid = format!("{}\n", std::process::id());
    std::fs::write(dir.join("pid"), pid).is_ok()
        && std::fs::write(dir.join("owner"), format!("{LOCK_OWNER}\n")).is_ok()
}

fn read_trimmed(p: &Path) -> String {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .trim_end_matches('\n')
        .to_string()
}

fn take_lock_or_exit(log: &Logger, dir: &Path, file: &Path) -> Option<LockGuard> {
    use std::io::{Seek, Write};
    let mut f = match flock_file(file) {
        Ok(f) => f,
        Err(_) => {
            let pid = read_trimmed(file);
            let shown = if pid.is_empty() { "?" } else { &pid };
            log.warn(&format!(
                "Otra instancia en ejecucion (PID {shown}). Saliendo."
            ));
            return None;
        }
    };
    let _ = f.set_len(0);
    let _ = f.rewind();
    let _ = writeln!(f, "{}", std::process::id());

    if take_lock_dir(dir) {
        return Some(LockGuard {
            dir: dir.to_path_buf(),
            _file: f,
        });
    }
    let lock_pid = read_trimmed(&dir.join("pid"));
    let ours = read_trimmed(&dir.join("owner")) == LOCK_OWNER;
    let stale_reason = if ours {
        // Only a laliga-toggle holding the flock could own it, and we do
        let shown = if lock_pid.is_empty() { "?" } else { &lock_pid };
        format!("PID {shown} ya no tiene el lock del state")
    } else if lock_older_than(dir, LOCK_STALE_MINUTES * 60) {
        format!("tiene mas de {LOCK_STALE_MINUTES} minutos")
    } else {
        String::new()
    };
    if stale_reason.is_empty() {
        let shown = if lock_pid.is_empty() { "?" } else { &lock_pid };
        log.warn(&format!(
            "Otra instancia en ejecucion (PID {shown}). Saliendo."
        ));
        return None;
    }
    log.warn(&format!(
        "Lock huerfano encontrado ({stale_reason}). Limpiando."
    ));
    let stale = crate::log::with_suffix(dir, &format!(".stale.{}", std::process::id()));
    if std::fs::rename(dir, &stale).is_ok() {
        let _ = std::fs::remove_dir_all(&stale);
    }
    if take_lock_dir(dir) {
        Some(LockGuard {
            dir: dir.to_path_buf(),
            _file: f,
        })
    } else {
        log.warn("Otra instancia tomo el lock a la vez. Saliendo.");
        None
    }
}

fn lock_older_than(dir: &Path, secs: u64) -> bool {
    std::fs::metadata(dir)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| std::time::SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age.as_secs() > secs)
}

// --- Run --------------------------------------------------------------------

struct Run {
    log: Logger,
    paths: Paths,
    http: Http,
    dry_run: bool,
    dry_run_raw: String,
    tg_token: String,
    tg_chat: String,
    tg_base: String,
    hayahora_api: String,
    cf_token: String,
    cf_base: String,
    protected_raw: String,
    domains_raw: String,
    domains_set: bool,
    max_hours_raw: String,
    min_clear_raw: String,
    now_file: Option<PathBuf>,
    dns_override: Option<SocketAddr>,
    dns_rounds_raw: String,
    dns_rounds: usize,

    tg_retry_after: i64,
    tg_blocked_until: i64,
    cf_http: String,
    cf_body: String,
    zone_records: Vec<Value>,
    zone_records_zone: Option<String>,
    corrupt_lines: String,
    state_was_corrupt: bool,
    domain_names: Vec<String>,

    any_error: bool,
    total_disabled: usize,
    new_disabled_lines: String,
    total_reapplied: usize,
    reapplied_names: String,
    disable_reasons: String,
    restored_lines: String,
    total_restored: usize,
    partial_warnings: String,
    domain_partial: String,
    restore_pending_lines: String,
    enable_reasons: String,
}

impl Run {
    fn new(env: &Env, log: Logger, paths: Paths) -> Self {
        let first_line = |s: &str| s.split('\n').next().unwrap_or("").to_string();
        Run {
            log,
            paths,
            http: Http::new(),
            dry_run: env.get_or("DRY_RUN", "false") == "true",
            dry_run_raw: env.get_or("DRY_RUN", "false").to_string(),
            tg_token: env.get("TELEGRAM_BOT_TOKEN").to_string(),
            tg_chat: env.get("TELEGRAM_CHAT_ID").to_string(),
            tg_base: env
                .get_or("TOGGLE_TEST_TELEGRAM_API_BASE", TELEGRAM_API_BASE)
                .to_string(),
            hayahora_api: env.get_or("HAYAHORA_API", HAYAHORA_API).to_string(),
            cf_token: env.get("CLOUDFLARE_API_TOKEN").to_string(),
            cf_base: env
                .get_or("TOGGLE_TEST_CF_API_BASE", CF_API_BASE)
                .to_string(),
            protected_raw: first_line(env.get("PROTECTED_DOMAINS")),
            domains_raw: first_line(env.get("DOMAINS")),
            domains_set: !env.get("DOMAINS").is_empty(),
            max_hours_raw: env.get_or("MAX_DISABLED_HOURS", "12").to_string(),
            min_clear_raw: env.get_or("MIN_CLEAR_MINUTES", "15").to_string(),
            now_file: Some(env.get("TOGGLE_TEST_NOW_FILE"))
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            dns_override: env.get("TOGGLE_TEST_DNS_SERVER").parse().ok(),
            dns_rounds_raw: env.get("DNS_QUERY_ROUNDS").to_string(),
            dns_rounds: DEFAULT_DNS_QUERY_ROUNDS,
            tg_retry_after: 0,
            tg_blocked_until: 0,
            cf_http: "000".into(),
            cf_body: String::new(),
            zone_records: Vec::new(),
            zone_records_zone: None,
            corrupt_lines: String::new(),
            state_was_corrupt: false,
            domain_names: Vec::new(),
            any_error: false,
            total_disabled: 0,
            new_disabled_lines: String::new(),
            total_reapplied: 0,
            reapplied_names: String::new(),
            disable_reasons: String::new(),
            restored_lines: String::new(),
            total_restored: 0,
            partial_warnings: String::new(),
            domain_partial: String::new(),
            restore_pending_lines: String::new(),
            enable_reasons: String::new(),
        }
    }

    fn checkpoint(&self) -> Step {
        if INTERRUPTED.load(Ordering::SeqCst) {
            return Err(Exit(143));
        }
        Ok(())
    }

    /// `date +%s` (TOGGLE_TEST_NOW_FILE pins it in the parity tests).
    fn now(&self) -> i64 {
        if let Some(f) = &self.now_file {
            if let Some(n) = std::fs::read_to_string(f)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                return n;
            }
        }
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    // --- Telegram -------------------------------------------------------

    /// 0 delivered, 1 retry later (network, 429, 5xx, unreadable), 2 dropped.
    fn send_telegram(&mut self, message: &str) -> Step<u8> {
        self.checkpoint()?;
        self.tg_retry_after = 0;
        let payload = ipmatch::telegram_payload(&self.tg_chat, message);
        let url = format!("{}/bot{}/sendMessage", self.tg_base, self.tg_token);
        let Some(reply) = self.http.request(
            "POST",
            &url,
            &[("Content-Type", "application/json")],
            Some(&payload),
            Duration::from_secs(10),
        ) else {
            self.log
                .warn("No se pudo enviar notificacion de Telegram (error de red). Se reintentara.");
            return Ok(1);
        };
        let response = String::from_utf8_lossy(&reply.body)
            .trim_end_matches('\n')
            .to_string();
        let v: Option<Value> = serde_json::from_str(&response).ok();
        let obj = v.as_ref().filter(|v| v.is_object() || v.is_null());
        let field = |k: &str| obj.and_then(|o| jq_alt(o, k)).filter(|s| !s.is_empty());
        let ok = obj.map(|o| o.get("ok").map(jq_raw).unwrap_or_else(|| "null".into()));
        if ok.as_deref() == Some("true") {
            return Ok(0);
        }
        let code = field("error_code").unwrap_or_default();
        let desc = field("description");
        let retry = obj
            .and_then(|o| match o.get("parameters") {
                Some(p @ Value::Object(_)) => jq_alt(p, "retry_after"),
                _ => None,
            })
            .unwrap_or_default();
        let is_4xx =
            code.len() == 3 && code.starts_with('4') && code.bytes().all(|b| b.is_ascii_digit());
        if is_4xx && code != "429" {
            let what = desc.unwrap_or_else(|| format!("HTTP {code}"));
            let what = sanitize(&what, MAX_FIELD);
            self.log.error(&format!(
                "Telegram rechazo la notificacion: {what}. Se descarta."
            ));
            return Ok(2);
        }
        self.tg_retry_after = parse_uint(&retry, 0, 86400).unwrap_or(0) as i64;
        let what = desc.unwrap_or_else(|| {
            format!(
                "respuesta no valida: {}",
                response.chars().take(200).collect::<String>()
            )
        });
        let what = sanitize(&what, MAX_FIELD);
        self.log.error(&format!(
            "Telegram rechazo la notificacion: {what}. Se reintentara."
        ));
        Ok(1)
    }

    fn tg_enabled(&self) -> bool {
        !self.tg_token.is_empty() && !self.tg_chat.is_empty()
    }

    fn notify_telegram(&mut self, message: &str) -> Step {
        if !self.tg_enabled() {
            return Ok(());
        }
        let now = self.now();
        if now < self.tg_blocked_until {
            if self.outbox_add(message, self.tg_blocked_until).is_err() {
                self.log
                    .error("No se pudo guardar la notificacion en la bandeja");
            }
            return Ok(());
        }
        if self.send_telegram(message)? == 1 {
            self.tg_blocked_until = now
                + if self.tg_retry_after > 0 {
                    self.tg_retry_after
                } else {
                    1
                };
            if self.outbox_add(message, now + self.tg_retry_after).is_err() {
                self.log
                    .error("No se pudo guardar la notificacion en la bandeja");
            }
        }
        Ok(())
    }

    fn read_outbox(&self) -> Vec<Value> {
        match state::read_json(&self.paths.outbox) {
            Some(Value::Array(a)) => a,
            _ => Vec::new(),
        }
    }

    fn outbox_add(&mut self, text: &str, next_at: i64) -> Result<(), ()> {
        let hash = state::cksum_hash(text);
        let old = self.read_outbox();
        let has = |list: &[Value]| {
            list.iter()
                .any(|e| e.get("hash") == Some(&Value::from(hash.as_str())))
        };
        let mut new = old.clone();
        if !has(&old) {
            let mut e = Map::new();
            e.insert("hash".into(), Value::from(hash.as_str()));
            e.insert("text".into(), Value::from(text));
            e.insert("created_at".into(), Value::from(self.now()));
            e.insert("attempts".into(), Value::from(1));
            e.insert("next_at".into(), Value::from(next_at));
            new.push(Value::Object(e));
        }
        if new.len() > OUTBOX_MAX {
            new.drain(..new.len() - OUTBOX_MAX);
        }
        let dropped = old.len() as i64 + 1 - new.len() as i64;
        if dropped > 0 && !has(&old) {
            self.log.warn(&format!(
                "Bandeja de Telegram llena ({OUTBOX_MAX}): se descarta el mensaje pendiente mas antiguo."
            ));
        }
        atomic_write(&self.paths.outbox, &compact(&Value::Array(new)))
    }

    fn flush_outbox(&mut self) -> Step {
        if !self.tg_enabled() || !state::non_empty(&self.paths.outbox) {
            return Ok(());
        }
        let outbox = self.read_outbox();
        if outbox.is_empty() {
            let _ = std::fs::remove_file(&self.paths.outbox);
            return Ok(());
        }
        self.log.info(&format!(
            "Reenviando {} notificacion(es) pendiente(s) de Telegram",
            outbox.len()
        ));
        let mut keep: Vec<Value> = Vec::new();
        let mut stop = false;
        for entry in outbox {
            let now = self.now();
            let next_at = jq_alt(&entry, "next_at").unwrap_or_else(|| "0".into());
            let next_at = parse_uint(&next_at, 0, 9_999_999_999).unwrap_or(0) as i64;
            if stop || now < next_at {
                keep.push(entry);
                continue;
            }
            let text = jq_alt(&entry, "text").unwrap_or_default();
            let rc = if text.is_empty() {
                0
            } else {
                self.send_telegram(&text)?
            };
            if rc == 1 {
                stop = true;
                self.tg_blocked_until = now
                    + if self.tg_retry_after > 0 {
                        self.tg_retry_after
                    } else {
                        1
                    };
                let mut e = entry;
                if let Value::Object(m) = &mut e {
                    let attempts = m.get("attempts").and_then(Value::as_i64).unwrap_or(0);
                    m.insert("attempts".into(), Value::from(attempts + 1));
                    m.insert("next_at".into(), Value::from(now + self.tg_retry_after));
                }
                keep.push(e);
            }
        }
        if keep.is_empty() {
            let _ = std::fs::remove_file(&self.paths.outbox);
        } else if atomic_write(&self.paths.outbox, &compact(&Value::Array(keep))).is_err() {
            self.log
                .error("No se pudo actualizar la bandeja de Telegram");
        }
        Ok(())
    }

    // --- Names ----------------------------------------------------------

    fn all_protected(&self) -> String {
        if self.protected_raw.is_empty() {
            PROTECTED_DOMAINS_BUILTIN.to_string()
        } else {
            format!("{},{}", PROTECTED_DOMAINS_BUILTIN, self.protected_raw)
        }
    }

    fn is_protected_domain(&self, name: &str) -> bool {
        let record = canon_name(name);
        self.all_protected()
            .split(',')
            .map(canon_name)
            .filter(|p| !p.is_empty())
            .any(|p| in_scope(&record, &p))
    }

    // --- State ----------------------------------------------------------

    fn read_state(&self) -> Vec<Value> {
        match state::read_json(&self.paths.state) {
            Some(Value::Array(a)) => a,
            _ => Vec::new(),
        }
    }

    fn state_update(&self, f: impl FnOnce(Vec<Value>) -> Vec<Value>) -> Result<(), ()> {
        let new = f(self.read_state());
        atomic_write(&self.paths.state, &compact(&Value::Array(new)))
    }

    #[allow(clippy::too_many_arguments)]
    fn state_add_pending(
        &self,
        zid: &str,
        domain: &str,
        id: &str,
        name: &str,
        typ: &str,
        content: &str,
        ts: i64,
    ) -> Result<(), ()> {
        self.state_update(|mut s| {
            s.retain(|e| e.get("record_id") != Some(&Value::from(id)));
            let mut m = Map::new();
            m.insert("zone_id".into(), zid.into());
            m.insert("domain".into(), domain.into());
            m.insert("record_id".into(), id.into());
            m.insert("name".into(), name.into());
            m.insert("type".into(), typ.into());
            m.insert("content".into(), content.into());
            m.insert("disabled_at".into(), ts.into());
            m.insert("status".into(), "pending".into());
            s.push(Value::Object(m));
            s
        })
    }

    fn state_confirm(&self, id: &str) -> Result<(), ()> {
        self.state_update(|mut s| {
            for e in s.iter_mut() {
                if e.get("record_id") == Some(&Value::from(id)) {
                    if let Value::Object(m) = e {
                        m.insert("status".into(), "disabled".into());
                    }
                }
            }
            s
        })
    }

    fn state_remove(&self, id: &str) -> Result<(), ()> {
        self.state_update(|mut s| {
            s.retain(|e| e.get("record_id") != Some(&Value::from(id)));
            s
        })
    }

    fn mine<'a>(&self, state: &'a [Value], zid: &str, d: &str) -> Vec<&'a Value> {
        state.iter().filter(|e| entry_is_mine(e, zid, d)).collect()
    }

    fn domain_state_count(&self, zid: &str, d: &str) -> usize {
        let s = self.read_state();
        self.mine(&s, zid, d).len()
    }

    fn read_ips_file(&self) -> Value {
        match state::read_json(&self.paths.ips) {
            Some(Value::Object(m)) => Value::Object(state::canon_keys(&m)),
            Some(v) => v,
            None => Value::Object(Map::new()),
        }
    }

    /// One IP per line as `$(saved_ips_for ...)` captured them (trailing
    /// empty lines dropped).
    fn saved_ips_for(&self, d: &str) -> Vec<String> {
        let all: Vec<String> = match self.read_ips_file() {
            Value::Array(a) => a.iter().map(jq_raw).collect(),
            Value::Object(m) => match m.get(d) {
                Some(Value::Array(a)) => a.iter().map(jq_raw).collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        let joined = all.join("\n");
        let joined = joined.trim_end_matches('\n');
        if joined.is_empty() {
            return Vec::new();
        }
        joined.split('\n').map(str::to_string).collect()
    }

    fn save_ips_for(&self, d: &str, ips: &[String]) -> Result<(), ()> {
        let ips_json = Value::Array(ips.iter().map(|s| Value::from(s.as_str())).collect());
        let mut obj = match self.read_ips_file() {
            Value::Object(m) => m,
            Value::Array(old) => {
                let mut m = Map::new();
                for x in &self.domain_names {
                    m.insert(x.clone(), Value::Array(old.clone()));
                }
                m
            }
            _ => Map::new(),
        };
        obj.insert(d.to_string(), ips_json);
        atomic_write(&self.paths.ips, &compact(&Value::Object(obj)))
    }

    fn forget_ips_for(&self, d: &str) -> Result<(), ()> {
        if !state::is_file(&self.paths.ips) {
            return Ok(());
        }
        let new = match self.read_ips_file() {
            Value::Object(mut m) => {
                m.shift_remove(d);
                Value::Object(m)
            }
            other => other,
        };
        atomic_write(&self.paths.ips, &compact(&new))
    }

    fn read_clear_file(&self) -> Map<String, Value> {
        match state::read_json(&self.paths.clear) {
            Some(Value::Object(m)) => state::canon_keys(&m),
            _ => Map::new(),
        }
    }

    fn clear_since_for(&self, d: &str) -> String {
        let m = Value::Object(self.read_clear_file());
        jq_alt(&m, d).unwrap_or_default()
    }

    fn set_clear_since(&self, d: &str, t: i64) -> Result<(), ()> {
        let mut m = self.read_clear_file();
        m.insert(d.to_string(), t.into());
        atomic_write(&self.paths.clear, &compact(&Value::Object(m)))
    }

    fn forget_clear_for(&self, d: &str) -> Result<(), ()> {
        if !state::is_file(&self.paths.clear) {
            return Ok(());
        }
        let mut m = self.read_clear_file();
        m.shift_remove(d);
        atomic_write(&self.paths.clear, &compact(&Value::Object(m)))
    }

    // --- Corrupt files --------------------------------------------------

    fn quarantine_if_invalid(&mut self, file: &Path, valid: fn(&Value) -> bool) {
        if !state::non_empty(file) {
            return;
        }
        if let Some(docs) = state::read_json_stream(file) {
            if docs.len() == 1 && valid(&docs[0]) {
                return;
            }
        }
        if self.dry_run {
            self.log.error(&format!(
                "{} esta corrupto (DRY_RUN: no se mueve)",
                file.display()
            ));
            return;
        }
        let dest = crate::log::with_suffix(file, &format!(".corrupt-{}", self.now()));
        let base = |p: &Path| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        if std::fs::rename(file, &dest).is_ok() {
            self.log.error(&format!(
                "{} esta corrupto. Movido a {} para revisarlo.",
                file.display(),
                dest.display()
            ));
            self.corrupt_lines
                .push_str(&format!("  - {} → {}\n", base(file), base(&dest)));
        } else {
            self.log.error(&format!(
                "{} esta corrupto y no se pudo mover a {}.",
                file.display(),
                dest.display()
            ));
            self.corrupt_lines
                .push_str(&format!("  - {} (no se pudo mover)\n", base(file)));
        }
    }

    fn notify_corrupt_files(&mut self) -> Step {
        if self.corrupt_lines.is_empty() {
            return Ok(());
        }
        let mut hint = String::new();
        if self.state_was_corrupt {
            let suspect = match self.read_ips_file() {
                Value::Object(m) => {
                    let mut keys: Vec<&String> = m.keys().collect();
                    keys.sort();
                    keys.iter()
                        .map(|k| k.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                }
                _ => String::new(),
            };
            let de = if suspect.is_empty() {
                String::new()
            } else {
                format!(" de {}", tg_part(&suspect, usize::MAX))
            };
            hint = format!(
                "El script ya no sabe que registros quito y no los restaurara solo. Revisa en Cloudflare los registros en gris{de} y borra el fichero .corrupt cuando termines."
            );
        }
        let msg = format!(
            "⚠️ <b>Fichero de estado corrupto</b>\n\nSe ha movido a cuarentena:\n<code>{}</code>\n{}",
            tg_part(&self.corrupt_lines, TELEGRAM_TEXT_BUDGET),
            hint
        );
        self.notify_telegram(msg.trim_end_matches('\n'))?;
        self.corrupt_lines.clear();
        Ok(())
    }

    fn state_quarantine_exists(&self) -> bool {
        let Some(name) = self
            .paths
            .state
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
        else {
            return false;
        };
        let prefix = format!("{name}.corrupt-");
        std::fs::read_dir(parent(&self.paths.state))
            .map(|rd| {
                rd.flatten()
                    .any(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            })
            .unwrap_or(false)
    }

    // --- Cloudflare -----------------------------------------------------

    /// Leaves the body in cf_body and the status in cf_http ("000" without a
    /// complete response). true only for 2xx with success=true.
    fn cf_api(&mut self, method: &str, endpoint: &str, data: Option<&str>) -> Step<bool> {
        self.checkpoint()?;
        self.cf_body.clear();
        self.cf_http = "000".into();
        let url = format!("{}{}", self.cf_base, endpoint);
        let auth = format!("Bearer {}", self.cf_token);
        let reply = self.http.request(
            method,
            &url,
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            data,
            Duration::from_secs(30),
        );
        let Some(reply) = reply else {
            self.log.error(&format!(
                "Cloudflare API {method} {endpoint} -> sin respuesta (error de red o timeout)"
            ));
            return Ok(false);
        };
        self.cf_http = format!("{:03}", reply.status);
        self.cf_body = String::from_utf8_lossy(&reply.body)
            .trim_end_matches('\n')
            .to_string();
        let body: Option<Value> = serde_json::from_str(&self.cf_body).ok();
        if !(200..300).contains(&reply.status) {
            let errors = match body.as_ref().and_then(|b| b.as_object()) {
                Some(o) => match o.get("errors") {
                    None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
                    Some(e) => format!(" {}", sanitize(&compact(e), MAX_FIELD * 3)),
                },
                None => String::new(),
            };
            self.log.error(&format!(
                "Cloudflare API {method} {endpoint} -> HTTP {}{errors}",
                self.cf_http
            ));
            return Ok(false);
        }
        let success = match &body {
            Some(Value::Object(o)) => o
                .get("success")
                .map(jq_raw)
                .unwrap_or_else(|| "null".into()),
            Some(Value::Null) => "null".into(),
            _ => "false".into(),
        };
        if success != "true" {
            let errors = match &body {
                Some(Value::Object(o)) => o
                    .get("errors")
                    .map(|e| sanitize(&compact(e), MAX_FIELD * 3).into_owned())
                    .unwrap_or_else(|| "null".into()),
                Some(Value::Null) => "null".into(),
                _ => String::new(),
            };
            self.log.error(&format!("Cloudflare API error: {errors}"));
            return Ok(false);
        }
        Ok(true)
    }

    fn cf_rejected(&self) -> bool {
        self.cf_http.len() == 3 && self.cf_http.starts_with('4')
    }

    fn cf_record_missing(&self) -> bool {
        if self.cf_http == "404" {
            return true;
        }
        let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&self.cf_body) else {
            return false;
        };
        let items: Vec<&Value> = match o.get("errors") {
            Some(Value::Array(a)) => a.iter().collect(),
            Some(Value::Object(m)) => m.values().collect(),
            _ => Vec::new(),
        };
        items
            .iter()
            .any(|e| e.get("code").and_then(Value::as_f64) == Some(81044.0))
    }

    /// Every DNS record of a zone (100 per page, up to 50 pages), cached per
    /// domain iteration. Any failed page fails the whole listing.
    fn cf_list_records(&mut self, zone_id: &str) -> Step<bool> {
        if self.zone_records_zone.as_deref() == Some(zone_id) {
            return Ok(true);
        }
        let mut page: u64 = 1;
        let mut total_pages: u64 = 1;
        let mut all: Vec<Value> = Vec::new();
        loop {
            let mut endpoint = format!("/zones/{zone_id}/dns_records?per_page=100");
            if page > 1 {
                endpoint.push_str(&format!("&page={page}"));
            }
            if !self.cf_api("GET", &endpoint, None)? {
                return Ok(false);
            }
            let body: Value = serde_json::from_str(&self.cf_body).unwrap_or(Value::Null);
            match body.get("result") {
                None | Some(Value::Null) | Some(Value::Bool(false)) => {}
                Some(Value::Array(a)) => all.extend(a.iter().cloned()),
                Some(_) => return Ok(false),
            }
            if page == 1 {
                let tp = body
                    .get("result_info")
                    .and_then(|ri| jq_alt(ri, "total_pages"))
                    .unwrap_or_else(|| "1".into());
                total_pages = parse_uint(&tp, 1, 999_999).unwrap_or(1);
                if total_pages > CF_MAX_PAGES {
                    self.log.warn(&format!(
                        "  La zona tiene {total_pages} paginas de registros; solo se leen {CF_MAX_PAGES}."
                    ));
                    total_pages = CF_MAX_PAGES;
                }
            }
            if page >= total_pages {
                break;
            }
            page += 1;
        }
        self.zone_records = all;
        self.zone_records_zone = Some(zone_id.to_string());
        Ok(true)
    }

    // --- Candidates -----------------------------------------------------

    /// One DNS batch in the foreground, bounded by DNS_DEADLINE and a signal.
    fn resolve(&self, queries: &[Query]) -> Vec<Vec<String>> {
        let cancelled = || INTERRUPTED.load(Ordering::SeqCst);
        Resolver::new(self.dns_override).resolve(queries, Instant::now() + DNS_DEADLINE, &cancelled)
    }

    fn resolve_child_candidates(&mut self, zone_id: &str, domain: &str) -> Step<Vec<String>> {
        if self.cf_token.is_empty() {
            return Ok(Vec::new());
        }
        if !self.cf_list_records(zone_id)? {
            return Ok(Vec::new());
        }
        let mut hosts: Vec<String> = self
            .zone_records
            .iter()
            .filter(|r| is_proxied_web_record(r))
            .filter_map(|r| r.get("name").and_then(Value::as_str).map(canon_name))
            .filter(|n| in_scope(n, domain) && !n.starts_with('*'))
            .collect();
        hosts.sort();
        hosts.dedup();
        hosts.truncate(MAX_CANDIDATE_HOSTS);
        let mut queries = Vec::new();
        for host in &hosts {
            for qtype in [dns::TYPE_A, dns::TYPE_AAAA] {
                queries.push(Query {
                    server: Server::System,
                    name: host.clone(),
                    qtype,
                    ecs: None,
                });
            }
            for sub in ES_ECS_SUBNETS {
                queries.push(Query {
                    server: Server::Ip(IpAddr::V4(ECS_RESOLVER)),
                    name: host.clone(),
                    qtype: dns::TYPE_A,
                    ecs: Some(sub),
                });
            }
        }
        self.checkpoint()?;
        let queries = repeated(queries, self.dns_rounds);
        Ok(cloudflare_only(self.resolve(&queries)))
    }

    /// Partial mitigation warnings: "name\twarning".
    fn partial_mitigation_warnings(&self, domain: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for r in &self.zone_records {
            if !is_proxied_web_record(r) {
                continue;
            }
            let Some(name) = r.get("name").and_then(Value::as_str).map(canon_name) else {
                continue;
            };
            if !in_scope(&name, domain) {
                continue;
            }
            let typ = r.get("type").map(jq_raw).unwrap_or_else(|| "null".into());
            let read_only = matches!(
                r.get("meta").and_then(|m| m.get("read_only")),
                Some(Value::Bool(true))
            );
            if read_only {
                out.push((
                    name.clone(),
                    format!("{typ} {name} es de solo lectura y sigue con proxy: ese nombre sigue pasando por Cloudflare"),
                ));
            } else if typ == "CNAME" {
                let content = canon_name(r.get("content").and_then(Value::as_str).unwrap_or(""));
                if !in_scope(&content, domain) {
                    out.push((
                        name.clone(),
                        format!("CNAME {name} -> {content} apunta fuera de {domain}: si el destino tiene proxy, el trafico sigue pasando por Cloudflare"),
                    ));
                }
            }
        }
        out
    }

    // --- Disable / reconcile / enable -----------------------------------

    fn disable_domain(&mut self, zone_id: &str, domain: &str) -> Step {
        self.log.info(&format!(
            "=== DESHABILITANDO proxy de Cloudflare: {domain} (zona: {}...) ===",
            head8(zone_id)
        ));
        if !state::is_file(&self.paths.state) || !state::non_empty(&self.paths.state) {
            atomic_write(&self.paths.state, "[]").map_err(|_| Exit(1))?;
        }
        if !self.cf_list_records(zone_id)? {
            self.log.error(&format!(
                "No se pudieron obtener registros DNS para {domain}. Saltando."
            ));
            self.any_error = true;
            return Ok(());
        }
        let targets: Vec<(String, String, String, String)> = self
            .zone_records
            .iter()
            .filter(|r| {
                matches!(
                    r.get("type").and_then(Value::as_str),
                    Some("A" | "AAAA" | "CNAME")
                )
            })
            .filter_map(|r| {
                let name = canon_name(r.get("name")?.as_str()?);
                (in_scope(&name, domain)
                    && r.get("proxiable") == Some(&Value::Bool(true))
                    && r.get("proxied") == Some(&Value::Bool(true))
                    && !matches!(
                        r.get("meta").and_then(|m| m.get("read_only")),
                        Some(Value::Bool(true))
                    ))
                .then(|| {
                    let raw = |k: &str| r.get(k).map(jq_raw).unwrap_or_else(|| "null".into());
                    (raw("id"), name, raw("type"), raw("content"))
                })
            })
            .collect();
        for (w_name, w_text) in self.partial_mitigation_warnings(domain) {
            if w_name.is_empty() || self.is_protected_domain(&w_name) {
                continue;
            }
            self.log
                .warn(&format!("  [PARCIAL] {}", sanitize(&w_text, MAX_FIELD * 2)));
            self.domain_partial.push_str(&format!("  - {w_text}\n"));
        }
        if targets.is_empty() {
            self.log
                .info(&format!("  No hay registros proxied para {domain}."));
            return Ok(());
        }
        self.log.info(&format!(
            "  {} registro(s) proxied encontrado(s)",
            targets.len()
        ));
        for (id, name, typ, content) in targets {
            if self.is_protected_domain(&name) {
                self.log.warn(&format!(
                    "  [PROTEGIDO] {name} esta en la lista de dominios protegidos. NO se tocara."
                ));
                continue;
            }
            let body = r#"{"proxied":false}"#;
            let endpoint = format!("/zones/{zone_id}/dns_records/{id}");
            let in_state = self
                .read_state()
                .iter()
                .any(|e| e.get("record_id") == Some(&Value::from(id.as_str())));
            if in_state {
                if self.cf_api("PATCH", &endpoint, Some(body))? {
                    self.log.warn(&format!(
                        "  [REAPLICADO] {name} estaba en state file pero alguien reactivo el proxy. Quitado de nuevo."
                    ));
                    self.total_reapplied += 1;
                    self.reapplied_names.push_str(&format!("  - {name}\n"));
                } else {
                    self.log.error(&format!(
                        "  [FAIL] No se pudo volver a deshabilitar proxy para {typ} {name}"
                    ));
                    self.any_error = true;
                }
                continue;
            }
            if self
                .state_add_pending(zone_id, domain, &id, &name, &typ, &content, self.now())
                .is_err()
            {
                self.log.error(&format!(
                    "  No se pudo escribir el state: no se toca {typ} {name}"
                ));
                self.any_error = true;
                continue;
            }
            if self.cf_api("PATCH", &endpoint, Some(body))? {
                if self.state_confirm(&id).is_err() {
                    self.log.error(&format!(
                        "  No se pudo confirmar {name} en el state (queda pending; se comprobara)"
                    ));
                    self.any_error = true;
                }
                self.log.info(&format!(
                    "  [OK] Proxy deshabilitado: {typ} {name} -> {content}"
                ));
                self.total_disabled += 1;
                self.new_disabled_lines
                    .push_str(&format!("  - {typ} {name} → {content}\n"));
            } else if self.cf_rejected() {
                if self.state_remove(&id).is_err() {
                    self.any_error = true;
                }
                self.log.error(&format!(
                    "  [FAIL] No se pudo deshabilitar proxy para {typ} {name}"
                ));
                self.any_error = true;
            } else {
                self.log.error(&format!(
                    "  [INCIERTO] Sin respuesta al quitar el proxy de {typ} {name}. Queda pending y se comprobara en la proxima ejecucion."
                ));
                self.any_error = true;
            }
        }
        Ok(())
    }

    fn reconcile_pending(&mut self, zone_id: &str, domain: &str) -> Step {
        let state = self.read_state();
        let pending: Vec<[String; 4]> = self
            .mine(&state, zone_id, domain)
            .into_iter()
            .filter(|e| e.get("status") == Some(&Value::from("pending")))
            .map(|e| ["record_id", "name", "type", "content"].map(|k| tsv_field(e.get(k))))
            .collect();
        for [id, name, typ, content] in pending {
            if id.is_empty() {
                continue;
            }
            if !self.cf_api("GET", &format!("/zones/{zone_id}/dns_records/{id}"), None)? {
                if self.cf_record_missing() {
                    self.log.warn(&format!(
                        "  [PENDIENTE] {name} ya no existe en Cloudflare. Se descarta."
                    ));
                    if self.state_remove(&id).is_err() {
                        self.any_error = true;
                    }
                } else {
                    self.log.error(&format!(
                        "  [PENDIENTE] No se pudo comprobar {name}. Se reintentara."
                    ));
                    self.any_error = true;
                }
                continue;
            }
            let proxied = serde_json::from_str::<Value>(&self.cf_body)
                .ok()
                .map(|b| {
                    b.get("result")
                        .and_then(|r| r.get("proxied"))
                        .map(jq_raw)
                        .unwrap_or_else(|| "null".into())
                })
                .unwrap_or_else(|| "unknown".into());
            if proxied == "false" {
                if self.state_confirm(&id).is_ok() {
                    self.log.info(&format!(
                        "  [CONFIRMADO] {typ} {name} quedo sin proxy en una ejecucion anterior."
                    ));
                    self.total_disabled += 1;
                    self.new_disabled_lines
                        .push_str(&format!("  - {typ} {name} → {content}\n"));
                } else {
                    self.any_error = true;
                }
            } else if proxied == "true" {
                self.log.info(&format!("  [PENDIENTE] {name} sigue con proxy: el cambio no llego a aplicarse. Se descarta."));
                if self.state_remove(&id).is_err() {
                    self.any_error = true;
                }
            } else {
                self.log.error(&format!(
                    "  [PENDIENTE] Respuesta inesperada al comprobar {name}. Se reintentara."
                ));
                self.any_error = true;
            }
        }
        Ok(())
    }

    fn enable_domain(&mut self, zone_id: &str, domain: &str) -> Step {
        self.log.info(&format!(
            "=== REHABILITANDO proxy de Cloudflare: {domain} (zona: {}...) ===",
            head8(zone_id)
        ));
        let state = self.read_state();
        let records: Vec<Value> = self
            .mine(&state, zone_id, domain)
            .into_iter()
            .cloned()
            .collect();
        self.log.info(&format!(
            "  Restaurando {} registro(s) deshabilitado(s) previamente",
            records.len()
        ));
        // Not reset after a failed PATCH, like the Bash variable it mirrors
        let mut record_type = String::new();
        for rec in &records {
            let raw = |k: &str| rec.get(k).map(jq_raw).unwrap_or_else(|| "null".into());
            let record_id = raw("record_id");
            let record_name = raw("name");
            if !self.cf_api(
                "GET",
                &format!("/zones/{zone_id}/dns_records/{record_id}"),
                None,
            )? {
                if self.cf_record_missing() {
                    self.log.warn(&format!(
                        "  {record_name} ya no existe en Cloudflare. Se da por resuelto."
                    ));
                    if self.state_remove(&record_id).is_err() {
                        self.any_error = true;
                    }
                } else {
                    self.log.error(&format!(
                        "  No se pudo obtener registro {record_id} ({record_name}). Saltando."
                    ));
                    self.any_error = true;
                }
                continue;
            }
            let current: Value = serde_json::from_str(&self.cf_body).unwrap_or(Value::Null);
            let result = current.get("result").cloned().unwrap_or(Value::Null);
            let current_proxied = result
                .get("proxied")
                .map(compact)
                .unwrap_or_else(|| "null".into());
            if current_proxied == "true" {
                self.log
                    .info(&format!("  [SKIP] {record_name} ya tiene proxy activo"));
            } else {
                record_type = result
                    .get("type")
                    .map(jq_raw)
                    .unwrap_or_else(|| "null".into());
                let current_name = canon_name(
                    &result
                        .get("name")
                        .filter(|v| !v.is_null())
                        .map(jq_raw)
                        .unwrap_or_default(),
                );
                if current_name != canon_name(&record_name) {
                    self.log.warn(&format!(
                        "  {record_name} ahora se llama {current_name}. Se restaura el proxy sin tocar el nombre."
                    ));
                }
                let body = r#"{"proxied":true}"#;
                if self.cf_api(
                    "PATCH",
                    &format!("/zones/{zone_id}/dns_records/{record_id}"),
                    Some(body),
                )? {
                    self.log.info(&format!(
                        "  [OK] Proxy rehabilitado: {record_type} {record_name}"
                    ));
                } else {
                    self.log.error(&format!(
                        "  [FAIL] No se pudo rehabilitar proxy para {record_name}"
                    ));
                    self.any_error = true;
                    continue;
                }
            }
            if self.state_remove(&record_id).is_err() {
                self.log.error(&format!(
                    "  No se pudo actualizar state file tras rehabilitar {record_name}"
                ));
                self.any_error = true;
            }
            self.total_restored += 1;
            let typ = if record_type.is_empty() {
                raw("type")
            } else {
                record_type.clone()
            };
            self.restored_lines
                .push_str(&format!("  - {typ} {record_name}\n"));
            record_type.clear();
        }
        let remaining = self.domain_state_count(zone_id, domain);
        if remaining == 0 {
            self.forget_ips_for(domain).map_err(|_| Exit(1))?;
            self.forget_clear_for(domain).map_err(|_| Exit(1))?;
            self.log
                .info(&format!("  Todos los registros de {domain} restaurados."));
        } else {
            self.log.warn(&format!(
                "  {remaining} registro(s) de {domain} no se pudieron rehabilitar. Se reintentara en la proxima ejecucion."
            ));
            self.restore_pending_lines.push_str(&format!(
                "  - {domain}: {remaining} registro(s) siguen en gris\n"
            ));
        }
        Ok(())
    }

    // --- Main flow ------------------------------------------------------

    fn body(&mut self) -> Step {
        // Bash treated anything but "true" as live mode; a typo or an
        // unexpanded "${DRY_RUN:-true}" must not touch Cloudflare
        if self.dry_run_raw != "true" && self.dry_run_raw != "false" {
            self.log.error(&format!(
                "DRY_RUN='{}' no es true ni false. Abortando sin cambios.",
                sanitize(&self.dry_run_raw, MAX_FIELD)
            ));
            return Err(Exit(1));
        }
        if self.dry_run {
            self.log
                .info("*** MODO DRY_RUN: solo deteccion, no se tocara Cloudflare ***");
            if !self.domains_set {
                self.log
                    .error("Variable requerida DOMAINS no esta definida en .env");
                return Err(Exit(1));
            }
        } else {
            for (var, set) in [
                ("CLOUDFLARE_API_TOKEN", !self.cf_token.is_empty()),
                ("DOMAINS", self.domains_set),
            ] {
                if !set {
                    self.log.error(&format!(
                        "Variable requerida {var} no esta definida en .env"
                    ));
                    return Err(Exit(1));
                }
            }
        }

        let p = (
            self.paths.state.clone(),
            self.paths.ips.clone(),
            self.paths.clear.clone(),
            self.paths.outbox.clone(),
        );
        self.quarantine_if_invalid(&p.0, |v| {
            v.as_array().is_some_and(|a| {
                a.iter()
                    .all(|e| e.get("record_id").is_some_and(Value::is_string) && e.is_object())
            })
        });
        self.state_was_corrupt = !self.corrupt_lines.is_empty();
        self.quarantine_if_invalid(&p.1, |v| match v {
            Value::Array(a) => a.iter().all(Value::is_string),
            Value::Object(m) => m
                .values()
                .all(|x| x.as_array().is_some_and(|a| a.iter().all(Value::is_string))),
            _ => false,
        });
        self.quarantine_if_invalid(&p.2, Value::is_object);
        self.quarantine_if_invalid(&p.3, |v| {
            v.as_array().is_some_and(|a| a.iter().all(Value::is_object))
        });
        if !self.dry_run {
            self.flush_outbox()?;
        }
        if self.state_quarantine_exists() {
            self.log.warn(&format!(
                "Hay un state en cuarentena ({}.corrupt-*). Revisa en Cloudflare los registros en gris y borralo despues; mientras exista no se borran los ficheros de apoyo.",
                self.paths.state.display()
            ));
        }

        // PASO 1: hayahora
        self.log.info(&format!(
            "Dominios protegidos (nunca se quita CDN): {}",
            self.all_protected()
        ));
        self.log
            .info("Comprobando estado de bloqueos LaLiga para nuestros dominios...");

        let mut zone_ids: Vec<String> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for raw in self.domains_raw.clone().split(',') {
            let entry = xargs_trim(raw);
            if entry.is_empty() {
                continue;
            }
            let (zone_id, rest) = match entry.split_once(':') {
                Some((z, r)) => (z.to_string(), r),
                None => (entry.clone(), ""),
            };
            let domain = canon_name(rest);
            if !entry.contains(':') || zone_id.is_empty() || domain.is_empty() {
                self.log.error(&format!(
                    "Entrada mal formada en DOMAINS: '{entry}'. Formato: ZONE_ID:DOMINIO"
                ));
                continue;
            }
            zone_ids.push(zone_id);
            names.push(domain);
        }
        if names.is_empty() {
            self.log
                .error("DOMAINS no contiene ninguna entrada valida. Abortando.");
            return Err(Exit(1));
        }
        self.domain_names = names.clone();

        let max_hours = match parse_uint(&self.max_hours_raw, 1, 720) {
            Some(n) => n as i64,
            None => {
                self.log.warn(&format!(
                    "MAX_DISABLED_HOURS='{}' no es un numero de horas (1-720). Usando 12.",
                    self.max_hours_raw
                ));
                12
            }
        };
        let max_secs = max_hours * 3600;
        let min_clear = match parse_uint(&self.min_clear_raw, 0, 10080) {
            Some(n) => n as i64,
            None => {
                self.log.warn(&format!(
                    "MIN_CLEAR_MINUTES='{}' no es un numero de minutos (0-10080). Usando 15.",
                    self.min_clear_raw
                ));
                15
            }
        };
        let min_clear_secs = min_clear * 60;
        let (rounds, rounds_ok) = dns_query_rounds(&self.dns_rounds_raw);
        if !rounds_ok {
            self.log.warn(&format!(
                "DNS_QUERY_ROUNDS='{}' no es un numero de consultas (1-5). Usando {DEFAULT_DNS_QUERY_ROUNDS}.",
                sanitize(&self.dns_rounds_raw, MAX_FIELD)
            ));
        }
        self.dns_rounds = rounds;

        // Our candidate IPs are resolved while the feed downloads: one batch
        // for every domain that will need it (no state, or pending intents
        // that reconciliation may drop).
        self.checkpoint()?;
        let prefetch = self.prefetch_candidates(&zone_ids, &names);

        self.checkpoint()?;
        let fetched = self.http.get_streamed(
            &self.hayahora_api,
            Duration::from_secs(15),
            |status, body| {
                // curl -f: an HTTP status >= 400 is a failed download
                (status < 400).then(|| feed::parse_stream(body))
            },
        );
        let mut feed: Option<Feed> = None;
        match fetched.flatten() {
            Some(feed::Fetched::Valid(f)) => feed = Some(f),
            Some(feed::Fetched::Invalid(start)) => self.log.warn(&format!(
                "Respuesta de hayahora.futbol vacia o con formato inesperado: {start}"
            )),
            Some(feed::Fetched::Broken) | None => {}
        }
        let feed_ok = feed.is_some();
        if let Some(f) = &feed {
            self.log.info(&format!(
                "hayahora.futbol: {} entrada(s) con bloqueo activo",
                f.active.len()
            ));
        } else {
            self.log.warn(&format!(
                "No se pudo obtener datos de {}",
                self.hayahora_api
            ));
            if self.read_state().is_empty() {
                self.log
                    .info("Sin state file activo. Abortando sin cambios (fail-safe).");
                self.notify_corrupt_files()?;
                return Ok(());
            }
        }
        let mut prefetched = prefetch.map(Prefetch::join);

        // PASO 2 y 3
        let mut checked_domains = 0;
        for idx in 0..names.len() {
            self.checkpoint()?;
            let zone_id = zone_ids[idx].clone();
            let domain = names[idx].clone();
            let mut state_n = self.domain_state_count(&zone_id, &domain);
            let mut domain_reason_added = false;
            self.zone_records_zone = None;

            self.log.info(&format!("--- {domain} ---"));

            if state_n > 0 && !self.dry_run {
                let s = self.read_state();
                let pending = self
                    .mine(&s, &zone_id, &domain)
                    .iter()
                    .filter(|e| e.get("status") == Some(&Value::from("pending")))
                    .count();
                if pending > 0 {
                    let before = self.total_disabled;
                    self.reconcile_pending(&zone_id, &domain)?;
                    if self.total_disabled > before {
                        self.disable_reasons.push_str(&format!(
                            "{domain}: confirmado tras una respuesta incierta de Cloudflare\n"
                        ));
                        domain_reason_added = true;
                    }
                    state_n = self.domain_state_count(&zone_id, &domain);
                }
            }

            let mut legacy_check = false;
            let candidates: Vec<String>;
            if state_n > 0 {
                let saved = self.saved_ips_for(&domain);
                if !saved.is_empty() {
                    self.log.info(&format!(
                        "  Proxy deshabilitado ({state_n} registro(s)). Usando IPs de Cloudflare guardadas."
                    ));
                    candidates = saved;
                } else {
                    self.log.warn(&format!(
                        "  State sin IPs guardadas para {domain} (version antigua). Usando check amplio de Cloudflare."
                    ));
                    legacy_check = true;
                    candidates = Vec::new();
                }
            } else {
                let mut c = match prefetched.as_mut().and_then(|p| p[idx].take()) {
                    Some(c) => c,
                    None => {
                        self.checkpoint()?;
                        cloudflare_only(
                            self.resolve(&repeated(apex_queries(&domain), self.dns_rounds)),
                        )
                    }
                };
                if c.is_empty() {
                    self.log.info(&format!(
                        "  El apex de {domain} no da IPs de Cloudflare. Probando sus subdominios con proxy."
                    ));
                    if !self.cf_token.is_empty() && !self.cf_list_records(&zone_id)? {
                        self.any_error = true;
                    }
                    c = self.resolve_child_candidates(&zone_id, &domain)?;
                }
                if c.is_empty() {
                    self.log.warn(&format!(
                        "  Ninguna IP resuelta de {domain} es de Cloudflare. El proxy podria estar desactivado manualmente. Sin accion."
                    ));
                    continue;
                }
                candidates = c;
            }
            checked_domains += 1;
            if !legacy_check {
                let shown: String = candidates.iter().map(|c| format!("{c} ")).collect();
                self.log.info(&format!("  IPs candidatas: {shown}"));
            }

            // 2. Decidir
            let mut blocked = false;
            let mut reason = String::new();
            if let Some(f) = &feed {
                if legacy_check {
                    if f.cf_blocked_count > 0 {
                        blocked = true;
                        reason = format!(
                            "check amplio: {} IPs de Cloudflare bloqueadas",
                            f.cf_blocked_count
                        );
                        self.log.warn(&format!(
                            "  BLOQUEO CLOUDFLARE ACTIVO ({} IPs bloqueadas). Manteniendo proxy deshabilitado.",
                            f.cf_blocked_count
                        ));
                    } else {
                        self.log
                            .info("  No hay bloqueos de Cloudflare activos. Se puede rehabilitar.");
                    }
                } else {
                    let matches = ipmatch::find_blocks(
                        &candidates,
                        f.active.iter().map(|a| (a.ip.as_str(), a.isp.as_str())),
                    );
                    if !matches.is_empty() {
                        blocked = true;
                        for m in &matches {
                            if m.rule == ipmatch::Rule::Exact {
                                self.log.warn(&format!(
                                    "  [exact] {} bloquea {} (IP nuestra)",
                                    sanitize(&m.isp, MAX_FIELD),
                                    sanitize(&m.ip, MAX_FIELD)
                                ));
                            } else {
                                self.log.warn(&format!(
                                    "  [{}] {} bloquea {} (mismo bloque que nuestra {})",
                                    m.rule.as_str(),
                                    sanitize(&m.isp, MAX_FIELD),
                                    sanitize(&m.ip, MAX_FIELD),
                                    sanitize(&m.cand, MAX_FIELD)
                                ));
                            }
                        }
                        reason = ipmatch::summarize_matches(3, &matches);
                        self.log.warn(&format!(
                            "  BLOQUEO DE {domain} ({} entradas)",
                            matches.len()
                        ));
                    } else {
                        self.log
                            .info(&format!("  Nuestras IPs de {domain} NO estan bloqueadas"));
                    }
                }
            } else {
                if state_n == 0 {
                    self.log
                        .info("  hayahora caida y proxy activo. Sin accion (fail-safe).");
                    continue;
                }
                if !self.dry_run && !self.clear_since_for(&domain).is_empty() {
                    self.log.info(&format!(
                        "  hayahora caida: se reinicia el contador de libre de {domain}."
                    ));
                    if self.forget_clear_for(&domain).is_err() {
                        self.any_error = true;
                    }
                }
                let s = self.read_state();
                let stamps: Vec<String> = self
                    .mine(&s, &zone_id, &domain)
                    .iter()
                    .map(|e| match e.get("disabled_at") {
                        None => "null".to_string(),
                        Some(v) => jq_raw(v),
                    })
                    .collect();
                let mut oldest: Option<i64> = None;
                for ts_raw in stamps {
                    let ts = match epoch_of(&ts_raw) {
                        Some(t) => t,
                        None => {
                            self.log.error(&format!(
                                "  disabled_at='{}' ilegible en el state de {domain}. Se da por vencido el timeout.",
                                sanitize(&ts_raw, MAX_FIELD)
                            ));
                            0
                        }
                    };
                    if oldest.is_none_or(|o| ts < o) {
                        oldest = Some(ts);
                    }
                }
                let elapsed = self.now() - oldest.unwrap_or(0);
                if elapsed < max_secs {
                    let remaining_h = (max_secs - elapsed) / 3600;
                    self.log.info(&format!(
                        "  Proxy deshabilitado hace {}h. Quedan ~{remaining_h}h hasta rehabilitar por timeout. Esperando.",
                        elapsed / 3600
                    ));
                    continue;
                }
                self.log.warn(&format!(
                    "  Proxy deshabilitado hace {}h. Superado limite de {max_hours}h. Rehabilitando.",
                    elapsed / 3600
                ));
                reason = format!("hayahora caida, timeout {max_hours}h alcanzado");
            }

            // 3. Actuar
            if blocked {
                if self.dry_run {
                    if self.is_protected_domain(&domain) {
                        self.log.dry(&format!(
                            "  {domain} bloqueado pero PROTEGIDO: no se tocaria."
                        ));
                    } else if state_n > 0 {
                        self.log.dry(&format!(
                            "  Bloqueo activo. Ya hay {state_n} registro(s) deshabilitado(s) en {domain}. Se comprobarian los restantes."
                        ));
                    } else {
                        self.log.dry(&format!(
                            "  ACCION NECESARIA: se DESHABILITARIA el proxy de {domain}"
                        ));
                    }
                    continue;
                }
                if !self.clear_since_for(&domain).is_empty() {
                    self.log.info(&format!(
                        "  Bloqueo de nuevo: se reinicia el contador de libre de {domain}."
                    ));
                    self.forget_clear_for(&domain).map_err(|_| Exit(1))?;
                }
                if !legacy_check {
                    self.save_ips_for(&domain, &candidates)
                        .map_err(|_| Exit(1))?;
                }
                let before = self.total_disabled;
                self.domain_partial.clear();
                self.disable_domain(&zone_id, &domain)?;
                if self.total_disabled > before && !self.domain_partial.is_empty() {
                    let dp = std::mem::take(&mut self.domain_partial);
                    self.partial_warnings.push_str(&dp);
                }
                if self.total_disabled > before && !domain_reason_added {
                    self.disable_reasons
                        .push_str(&format!("{domain}: {reason}\n"));
                }
            } else if state_n > 0 {
                if feed_ok {
                    let now = self.now();
                    let mut clear_since =
                        parse_uint(&self.clear_since_for(&domain), 0, 9_999_999_999)
                            .map(|n| n as i64);
                    if !restore_due(clear_since, now, min_clear_secs) {
                        if clear_since.is_none() {
                            if self.dry_run {
                                self.log.dry(&format!(
                                    "  Libre por primera vez. Se empezaria a contar {min_clear}m antes de rehabilitar {domain}."
                                ));
                                continue;
                            }
                            if self.set_clear_since(&domain, now).is_err() {
                                self.log.error(&format!(
                                    "  No se pudo guardar la marca de libre de {domain}"
                                ));
                                self.any_error = true;
                            }
                            clear_since = Some(now);
                        }
                        let clear_elapsed = now - clear_since.unwrap_or(now);
                        let clear_wait = (min_clear_secs - clear_elapsed + 59) / 60;
                        self.log.info(&format!(
                            "  Libre desde hace {}m, rehabilitando en {clear_wait}m (MIN_CLEAR_MINUTES={min_clear}).",
                            clear_elapsed / 60
                        ));
                        continue;
                    }
                }
                if self.dry_run {
                    self.log.dry(&format!(
                        "  ACCION NECESARIA: bloqueo terminado. Se REHABILITARIA el proxy en {state_n} registro(s) de {domain}."
                    ));
                    continue;
                }
                self.enable_domain(&zone_id, &domain)?;
                if !reason.is_empty() {
                    self.enable_reasons
                        .push_str(&format!("{domain}: {reason}\n"));
                }
            } else {
                self.log.info("  Sin bloqueo y proxy activo. Sin accion.");
            }
        }

        if checked_domains == 0 {
            self.log.info(
                "Ningun dominio con IPs de Cloudflare que comprobar. Si el proxy esta activo, comprueba la configuracion de DNS.",
            );
        }
        if self.dry_run {
            self.log
                .dry("No se ha modificado nada en Cloudflare (modo prueba)");
            return Ok(());
        }

        // PASO 4
        let final_count = self.read_state().len();
        let p = &self.paths;
        if final_count == 0
            && (state::is_file(&p.state) || state::is_file(&p.ips) || state::is_file(&p.clear))
        {
            if self.state_quarantine_exists() {
                let _ = std::fs::remove_file(&self.paths.state);
            } else {
                for f in [&self.paths.state, &self.paths.ips, &self.paths.clear] {
                    let _ = std::fs::remove_file(f);
                }
                self.log
                    .info("Todos los registros restaurados. State file eliminado.");
            }
        }

        self.notify_corrupt_files()?;

        if self.total_disabled > 0 {
            self.log.info(&format!(
                "Total en state file: {final_count} registro(s) ({} nuevos en esta ejecucion)",
                self.total_disabled
            ));
            let half = (TELEGRAM_TEXT_BUDGET - 500) / 2;
            let mut msg = format!(
                "🔴 <b>Proxy Cloudflare DESHABILITADO</b>\n\nLaLiga ha activado bloqueos. Se ha quitado el proxy (nube naranja → gris) en {} registro(s) nuevo(s), {final_count} en total:\n\n<code>{}</code>\n\nMotivo:\n{}",
                self.total_disabled,
                tg_part(&self.new_disabled_lines, half),
                tg_part(&self.disable_reasons, half)
            );
            if !self.partial_warnings.is_empty() {
                msg.push_str(&format!(
                    "\n\n⚠️ Mitigacion parcial:\n{}",
                    tg_part(&self.partial_warnings, 500)
                ));
            }
            self.notify_telegram(msg.trim_end_matches('\n'))?;
        }

        if self.total_reapplied > 0 {
            let msg = format!(
                "⚠️ <b>Alguien reactivo el proxy de Cloudflare durante el bloqueo</b>\n\nSe ha vuelto a quitar (naranja → gris) en {} registro(s):\n\n<code>{}</code>",
                self.total_reapplied,
                tg_part(&self.reapplied_names, TELEGRAM_TEXT_BUDGET)
            );
            self.notify_telegram(&msg)?;
        }

        if self.total_restored > 0 {
            let half = (TELEGRAM_TEXT_BUDGET - 400) / 2;
            let mut msg = format!(
                "🟢 <b>Proxy Cloudflare REHABILITADO</b>\n\nEl bloqueo de LaLiga ha terminado. Se ha restaurado el proxy (nube gris → naranja) en {} registro(s):\n\n<code>{}</code>\n",
                self.total_restored,
                tg_part(&self.restored_lines, half)
            );
            if !self.enable_reasons.is_empty() {
                msg.push_str(&format!(
                    "\nMotivo:\n{}",
                    tg_part(&self.enable_reasons, half)
                ));
            }
            if !self.restore_pending_lines.is_empty() {
                msg.push_str(&format!(
                    "\n\nRestauracion parcial, pendiente de reintentar:\n{}",
                    tg_part(&self.restore_pending_lines, 400)
                ));
            }
            self.notify_telegram(msg.trim_end_matches('\n'))?;
        }

        if self.any_error {
            self.log
                .warn("Algunos registros fallaron. Se reintentara en la proxima ejecucion.");
        }
        self.log.info("Hecho.");
        Ok(())
    }

    /// Start resolving the apex of every domain that may need it, in the
    /// background. Index-aligned with `names`.
    fn prefetch_candidates(&self, zone_ids: &[String], names: &[String]) -> Option<Prefetch> {
        let state = self.read_state();
        let wanted: Vec<bool> = zone_ids
            .iter()
            .zip(names)
            .map(|(z, d)| {
                let mine = self.mine(&state, z, d);
                mine.is_empty()
                    || (!self.dry_run
                        && mine
                            .iter()
                            .any(|e| e.get("status") == Some(&Value::from("pending"))))
            })
            .collect();
        if !wanted.iter().any(|w| *w) {
            return None;
        }
        let names = names.to_vec();
        let dns_override = self.dns_override;
        let rounds = self.dns_rounds;
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let handle = std::thread::Builder::new()
            .name("dns".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut queries = Vec::new();
                let mut spans = Vec::new();
                for (d, w) in names.iter().zip(&wanted) {
                    let start = queries.len();
                    if *w {
                        queries.extend(repeated(apex_queries(d), rounds));
                    }
                    spans.push((*w, start, queries.len()));
                }
                let cancelled =
                    || stop.load(Ordering::SeqCst) || INTERRUPTED.load(Ordering::SeqCst);
                let answers = Resolver::new(dns_override).resolve(
                    &queries,
                    Instant::now() + DNS_DEADLINE,
                    &cancelled,
                );
                spans
                    .into_iter()
                    .map(|(w, a, b)| w.then(|| cloudflare_only(answers[a..b].to_vec())))
                    .collect()
            })
            .ok()?;
        Some(Prefetch {
            cancel,
            handle: Some(handle),
        })
    }
}

/// The background apex lookups. Never detached: dropping it (early return,
/// signal) cancels the lookups and joins the thread, which takes at most
/// one poll interval (100 ms).
struct Prefetch {
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<Vec<Option<Vec<String>>>>>,
}

impl Prefetch {
    fn join(mut self) -> Vec<Option<Vec<String>>> {
        self.handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// `laliga-toggle resolve [-v] <domain>...`: the candidate IPs of each
/// domain exactly as a check computes them (one batch for all domains), for
/// comparing with dig. `-v` prints every query and its answers.
pub fn debug_resolve(args: &[String]) -> i32 {
    let verbose = args.iter().any(|a| a == "-v");
    let domains: Vec<String> = args
        .iter()
        .filter(|a| *a != "-v")
        .map(|d| canon_name(d))
        .collect();
    let env = Env::process();
    let resolver = Resolver::new(env.get("TOGGLE_TEST_DNS_SERVER").parse().ok());
    let rounds = dns_query_rounds(env.get("DNS_QUERY_ROUNDS")).0;
    let per = 18 * rounds;
    let mut queries = Vec::new();
    for d in &domains {
        queries.extend(repeated(apex_queries(d), rounds));
    }
    let answers = resolver.resolve(&queries, Instant::now() + DNS_DEADLINE, &|| false);
    for (n, d) in domains.iter().enumerate() {
        let part = &answers[n * per..(n + 1) * per];
        if verbose {
            for (q, a) in queries[n * per..(n + 1) * per].iter().zip(part) {
                let server = match q.server {
                    Server::System => "system".to_string(),
                    Server::Ip(ip) => ip.to_string(),
                };
                let ecs = q
                    .ecs
                    .map(|(net, len)| format!(" +subnet={net}/{len}"))
                    .unwrap_or_default();
                let t = if q.qtype == dns::TYPE_A { "A" } else { "AAAA" };
                println!("{d} {t} @{server}{ecs}: {}", a.join(" "));
            }
        }
        let c = cloudflare_only(part.to_vec());
        println!("{d} {} {}", c.len(), c.join(" "));
    }
    0
}

/// `DNS_QUERY_ROUNDS`: how many times each (resolver, type, ECS) query is
/// sent, on independent sockets, before uniting the answers. Public
/// resolvers rotate Cloudflare's answers, so more rounds catch more of the
/// IPs users may get. 1-5, default 3 (1 = one query each, like the Bash
/// version). Returns (value, valid).
fn dns_query_rounds(raw: &str) -> (usize, bool) {
    if raw.is_empty() {
        return (DEFAULT_DNS_QUERY_ROUNDS, true);
    }
    match parse_uint(raw, 1, 5) {
        Some(n) => (n as usize, true),
        None => (DEFAULT_DNS_QUERY_ROUNDS, false),
    }
}

/// Each query `rounds` times in a row.
fn repeated(queries: Vec<Query>, rounds: usize) -> Vec<Query> {
    queries
        .into_iter()
        .flat_map(|q| std::iter::repeat_n(q, rounds.max(1)))
        .collect()
}

/// The 18 apex lookups of a domain: system, 1.1.1.1, 8.8.8.8, 9.9.9.9 and
/// Google with the ECS of each Spanish ISP, for A and AAAA.
fn apex_queries(domain: &str) -> Vec<Query> {
    let mut q = Vec::with_capacity(18);
    for qtype in [dns::TYPE_A, dns::TYPE_AAAA] {
        q.push(Query {
            server: Server::System,
            name: domain.to_string(),
            qtype,
            ecs: None,
        });
        for r in DNS_RESOLVERS {
            q.push(Query {
                server: Server::Ip(IpAddr::V4(r)),
                name: domain.to_string(),
                qtype,
                ecs: None,
            });
        }
        for sub in ES_ECS_SUBNETS {
            q.push(Query {
                server: Server::Ip(IpAddr::V4(ECS_RESOLVER)),
                name: domain.to_string(),
                qtype,
                ecs: Some(sub),
            });
        }
    }
    q
}

/// Union of the answers, Cloudflare IPs only, sorted and unique (`sort -u`
/// in the C locale).
fn cloudflare_only(answers: Vec<Vec<String>>) -> Vec<String> {
    let mut ips: Vec<String> = answers
        .into_iter()
        .flatten()
        .filter(|ip| ipmatch::is_cloudflare_ip(ip))
        .collect();
    ips.sort();
    ips.dedup();
    ips
}

fn is_proxied_web_record(r: &Value) -> bool {
    matches!(
        r.get("type").and_then(Value::as_str),
        Some("A" | "AAAA" | "CNAME")
    ) && r.get("proxied") == Some(&Value::Bool(true))
}

/// State entry belongs to (zone, domain): new entries carry "domain", old
/// ones are matched by name.
fn entry_is_mine(e: &Value, zid: &str, d: &str) -> bool {
    if e.get("zone_id") != Some(&Value::from(zid)) {
        return false;
    }
    match e.get("domain") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => {
            let n = canon_name(e.get("name").and_then(Value::as_str).unwrap_or(""));
            in_scope(&n, d)
        }
        Some(Value::String(sd)) => canon_name(sd) == d,
        Some(_) => false,
    }
}

/// `${zone_id:0:8}`
fn head8(s: &str) -> String {
    s.chars().take(8).collect()
}

/// A field as jq's @tsv prints it.
fn tsv_field(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s
            .replace('\\', "\\\\")
            .replace('\t', "\\t")
            .replace('\n', "\\n")
            .replace('\r', "\\r"),
        Some(other) => compact(other),
    }
}

/// `echo "$entry" | xargs`: words split on blanks, quotes and backslashes
/// removed, joined by one space; an unmatched quote yields nothing.
fn xargs_trim(s: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '\'' | '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some(q) if q == c => break,
                        Some(x) => cur.push(x),
                        None => return String::new(),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(x) = chars.next() {
                    cur.push(x);
                }
            }
            x => {
                in_word = true;
                cur.push(x);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    words.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock_paths(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("toggle-lock-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (
            dir.join("toggle-proxy.lock.d"),
            dir.join("toggle-proxy.lock"),
            dir,
        )
    }

    #[test]
    fn flock_excludes_a_second_holder() {
        let (d, f, root) = lock_paths("two");
        let log = Logger::new(root.join("log"));
        let first = take_lock_or_exit(&log, &d, &f).expect("first holder");
        // A second open file description (another process or container on
        // the same volume) cannot take it while the first one lives
        assert!(take_lock_or_exit(&log, &d, &f).is_none());
        assert!(d.join("pid").exists() && d.join("owner").exists());
        drop(first);
        assert!(!d.exists(), "lock.d removed on release");
        assert!(
            take_lock_or_exit(&log, &d, &f).is_some(),
            "free again after release"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn lock_dir_left_by_us_is_stale_but_a_bash_one_is_honoured() {
        let (d, f, root) = lock_paths("dir");
        let log = Logger::new(root.join("log"));
        // Left by a crashed laliga-toggle (owner marker): broken at once
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("pid"), "1\n").unwrap();
        std::fs::write(d.join("owner"), "laliga-toggle\n").unwrap();
        let g = take_lock_or_exit(&log, &d, &f).expect("our own leftover is stale");
        drop(g);
        // A fresh Bash lock (no marker) with a PID that does not exist here:
        // may be another container, so it is respected
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("pid"), "999999\n").unwrap();
        assert!(take_lock_or_exit(&log, &d, &f).is_none());
        assert!(d.join("pid").exists(), "the Bash lock is left alone");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn xargs_like_trim() {
        assert_eq!(xargs_trim("  Z:example.test  "), "Z:example.test");
        assert_eq!(xargs_trim("a   b"), "a b");
        assert_eq!(xargs_trim("'Z:x.test'"), "Z:x.test");
        assert_eq!(xargs_trim("Z:\"x.test"), "");
        assert_eq!(xargs_trim(""), "");
    }

    #[test]
    fn state_ownership() {
        let e: Value = serde_json::from_str(
            r#"{"zone_id":"Z","domain":"EXAMPLE.test","record_id":"r1","name":"x"}"#,
        )
        .unwrap();
        assert!(entry_is_mine(&e, "Z", "example.test"));
        assert!(!entry_is_mine(&e, "Y", "example.test"));
        let legacy: Value =
            serde_json::from_str(r#"{"zone_id":"Z","record_id":"r1","name":"WWW.Example.Test."}"#)
                .unwrap();
        assert!(entry_is_mine(&legacy, "Z", "example.test"));
        assert!(!entry_is_mine(&legacy, "Z", "other.test"));
    }

    #[test]
    fn dns_query_rounds_setting() {
        assert_eq!(dns_query_rounds(""), (3, true), "default 3");
        assert_eq!(
            dns_query_rounds("1"),
            (1, true),
            "1 = one query each, like Bash"
        );
        assert_eq!(dns_query_rounds("05"), (5, true), "base 10");
        for bad in ["0", "6", "abc", "-1", "2.5", " 3"] {
            assert_eq!(
                dns_query_rounds(bad),
                (3, false),
                "{bad:?} falls back to 3 with WARN"
            );
        }
    }

    #[test]
    fn each_query_is_repeated_and_answers_are_united() {
        let q = repeated(apex_queries("example.test"), 3);
        assert_eq!(q.len(), 54);
        // Each (resolver, type, ECS) query appears 3 times in a row
        for chunk in q.chunks(3) {
            assert!(chunk.iter().all(|x| x.server == chunk[0].server
                && x.qtype == chunk[0].qtype
                && x.ecs == chunk[0].ecs));
        }
        assert_eq!(repeated(apex_queries("example.test"), 1).len(), 18);
        // Rotating answers from the repeats are united, sorted and unique
        let answers = vec![
            vec!["188.114.96.5".to_string()],
            vec!["188.114.96.12".to_string(), "188.114.96.5".to_string()],
            vec!["104.21.48.226".to_string(), "203.0.113.9".to_string()],
        ];
        assert_eq!(
            cloudflare_only(answers),
            ["104.21.48.226", "188.114.96.12", "188.114.96.5"]
        );
    }

    #[test]
    fn apex_query_set() {
        let q = apex_queries("example.test");
        assert_eq!(q.len(), 18);
        assert_eq!(q.iter().filter(|q| q.ecs.is_some()).count(), 10);
        assert_eq!(q.iter().filter(|q| q.server == Server::System).count(), 2);
    }

    #[test]
    fn tsv_escapes() {
        assert_eq!(tsv_field(Some(&Value::from("a\tb"))), "a\\tb");
        assert_eq!(tsv_field(None), "");
        assert_eq!(head8("0123456789abcdef"), "01234567");
    }
}
