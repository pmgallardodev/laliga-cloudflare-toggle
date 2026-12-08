//! laliga-toggle: turns the Cloudflare proxy off while LaLiga blocks our
//! IPs (per hayahora.futbol) and back on when the block ends.
//!
//! Subcommands:
//!   run          loop forever: one check every CHECK_INTERVAL seconds
//!                (the Docker entrypoint; the default)
//!   once         a single check, for cron (exit 0, 1 on bad config, 143 on TERM/INT)
//!   healthcheck  exit 0 if the loop touched the heartbeat file recently

mod dns;
mod entrypoint;
mod env;
mod feed;
mod http;
mod ipmatch;
mod log;
mod run;
mod state;

use std::path::PathBuf;

fn app_dir() -> PathBuf {
    // `SCRIPT_DIR` of the Bash version: the directory of the executable
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn main() {
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "run".to_string());
    let code = match cmd.as_str() {
        "run" => entrypoint::run_loop(&app_dir()),
        "once" => entrypoint::once(&app_dir()),
        "healthcheck" => entrypoint::healthcheck(),
        "resolve" => run::debug_resolve(&std::env::args().skip(2).collect::<Vec<_>>()),
        "-V" | "--version" => {
            println!("laliga-toggle {}", env!("CARGO_PKG_VERSION"));
            0
        }
        _ => {
            eprintln!("usage: laliga-toggle [run|once|healthcheck]");
            2
        }
    };
    std::process::exit(code);
}
