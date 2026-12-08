//! The loop that `entrypoint.sh` was: banner, heartbeat, one check every
//! CHECK_INTERVAL seconds, and TERM/INT handling as PID 1.
//!
//! A signal during a check lets the in-flight request finish (each call has
//! its own timeout, 30 s at most), stops at the next step, releases the lock
//! and exits 0; a signal during the sleep exits at once. No polling: the
//! signal thread wakes the sleeping main thread through a condition variable.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

use crate::env::Env;
use crate::ipmatch::parse_uint;
use crate::run::{run_once, INTERRUPTED};

const DEFAULT_HEARTBEAT: &str = "/tmp/heartbeat";

#[derive(Default)]
struct Shared {
    in_run: bool,
    signal: Option<&'static str>,
}

type Sync = Arc<(Mutex<Shared>, Condvar)>;

fn say(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stdout().lock(), "{line}");
}

/// Listen for TERM/INT on a background thread. The first signal is
/// recorded; later ones are ignored (`trap '' TERM INT`).
fn install_signals(sync: Sync) -> bool {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let Ok(mut signals) = signal_hook::iterator::Signals::new([SIGTERM, SIGINT]) else {
        return false;
    };
    std::thread::Builder::new()
        .name("signals".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            for sig in signals.forever() {
                let name = if sig == SIGTERM { "TERM" } else { "INT" };
                let (lock, cvar) = &*sync;
                let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
                if s.signal.is_some() {
                    continue;
                }
                s.signal = Some(name);
                INTERRUPTED.store(true, Ordering::SeqCst);
                if s.in_run {
                    say(&format!(
                        "Senal {name}: esperando a que termine la ejecucion en curso..."
                    ));
                }
                cvar.notify_all();
            }
        })
        .is_ok()
}

fn check_interval(env: &Env, warn: bool) -> u64 {
    let raw = env.get_or("CHECK_INTERVAL", "300");
    match parse_uint(raw, 10, 86400) {
        Some(n) => n,
        None => {
            if warn {
                say(&format!(
                    "WARN: CHECK_INTERVAL='{}' no es un numero de segundos (10-86400). Usando 300.",
                    env.get("CHECK_INTERVAL")
                ));
            }
            300
        }
    }
}

/// ` Domains:   a.test b.test ` like `echo | tr ',' '\n' | cut -d: -f2 | tr '\n' ' '`.
fn banner_domains(domains: &str) -> String {
    let text = format!("{domains}\n").replace(',', "\n");
    let mut out = String::new();
    for line in text.split_terminator('\n') {
        let field = match line.split(':').nth(1) {
            Some(f) if line.contains(':') => f,
            _ => line,
        };
        out.push_str(field);
        out.push(' ');
    }
    out
}

fn touch(path: &Path) {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path);
    match f {
        Ok(f) => {
            let _ = f.set_modified(SystemTime::now());
        }
        Err(e) => eprintln!("touch: {}: {}", path.display(), e),
    }
}

pub fn run_loop(app_dir: &Path) -> i32 {
    let env = Env::process();
    let interval = check_interval(&env, true);
    let heartbeat = env.path_or("HEARTBEAT_FILE", DEFAULT_HEARTBEAT.into());
    say("========================================");
    say(" laliga-cloudflare-toggle");
    say("========================================");
    say(&format!(" Interval:  {interval}s"));
    say(&format!(
        " Domains:   {}",
        banner_domains(env.get_or("DOMAINS", "none"))
    ));
    say(&format!(" DRY_RUN:   {}", env.get_or("DRY_RUN", "false")));
    say(&format!(
        " Telegram:  {}",
        if env.get("TELEGRAM_BOT_TOKEN").is_empty() {
            "off"
        } else {
            "on"
        }
    ));
    say(&format!(
        " Timeout:   {}h",
        env.get_or("MAX_DISABLED_HOURS", "12")
    ));
    say("========================================");

    let sync: Sync = Arc::new((Mutex::new(Shared::default()), Condvar::new()));
    install_signals(sync.clone());
    let (lock, cvar) = &*sync;
    loop {
        touch(&heartbeat);
        {
            let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(sig) = s.signal {
                say(&format!("Senal {sig}: saliendo."));
                return 0;
            }
            s.in_run = true;
        }
        run_once(app_dir);
        let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
        s.in_run = false;
        let (guard, _) = cvar
            .wait_timeout_while(s, Duration::from_secs(interval), |s| s.signal.is_none())
            .unwrap_or_else(|e| e.into_inner());
        if let Some(sig) = guard.signal {
            say(&format!("Senal {sig}: saliendo."));
            return 0;
        }
    }
}

/// A single check (cron, or `toggle-proxy.sh` run by hand).
pub fn once(app_dir: &Path) -> i32 {
    let sync: Sync = Arc::new((Mutex::new(Shared::default()), Condvar::new()));
    install_signals(sync);
    run_once(app_dir)
}

/// Healthy while the heartbeat is younger than 3 intervals.
pub fn healthcheck() -> i32 {
    let env = Env::process();
    let interval = check_interval(&env, false);
    let heartbeat = env.path_or("HEARTBEAT_FILE", DEFAULT_HEARTBEAT.into());
    let age = std::fs::metadata(&heartbeat)
        .and_then(|m| m.modified())
        .ok()
        .map(|t| {
            SystemTime::now()
                .duration_since(t)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        });
    match age {
        Some(a) if a < interval * 3 => 0,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_domain_list() {
        assert_eq!(banner_domains("Z:a.test,Y:b.test"), "a.test b.test ");
        assert_eq!(banner_domains("none"), "none ");
        assert_eq!(banner_domains("Z:a.test,"), "a.test  ");
    }

    #[test]
    fn interval_parsing() {
        assert_eq!(
            check_interval(&Env::from_pairs(&[("CHECK_INTERVAL", "060")]), false),
            60
        );
        assert_eq!(
            check_interval(&Env::from_pairs(&[("CHECK_INTERVAL", "abc")]), false),
            300
        );
        assert_eq!(
            check_interval(&Env::from_pairs(&[("CHECK_INTERVAL", "5")]), false),
            300
        );
        assert_eq!(check_interval(&Env::from_pairs(&[]), false), 300);
    }
}
