# Feature: rust-rewrite

Branch: `feat/rust-rewrite` (base: `origin/main` @ 3044833). Not merged, not pushed to `main`
(pushing `main` deploys to production through Coolify).

## Objective

Rewrite the LaLiga Cloudflare toggle (`toggle-proxy.sh` 1,303 lines, `lib/ip-match.sh` 394,
`entrypoint.sh` 65) in Rust with the same decisions and side effects, and much lower CPU, memory
and wall time.

## Why

Each 5-minute check spawned dozens of processes (curl, jq per JSON operation, 18 `dig` per domain)
and parsed the ~5.8 MB feed several times with jq. Past incidents in
`odd/tasks/telegram-alerts-and-flapping.md` (CPU loop, a subprocess per feed entry) came from that
model. A static binary removes the subprocesses, parses the feed once in a streaming pass and runs
the DNS lookups of all domains concurrently.

## Constraints

- Identical env vars (names, defaults, parsing quirks), Cloudflare calls, Telegram texts, log
  lines and levels (Loki alerts match Spanish strings), state file formats and paths, DRY_RUN
  semantics, exit codes, heartbeat semantics.
- No subprocesses. Small static binary (musl, rustls, LTO, `panic = "abort"`).
- Do not touch the VPS, Coolify or Cloudflare. No secrets in tests (fake tokens).
- Owner rule: Conventional Commits, no AI attribution lines.

## Design

One binary, `laliga-toggle`, three subcommands: `run` (the loop that `entrypoint.sh` was, default),
`once` (one check, what `toggle-proxy.sh` was; for cron) and `healthcheck` (Docker HEALTHCHECK,
no shell in the image).

| Module | Replaces |
|---|---|
| `src/ipmatch.rs` | `lib/ip-match.sh` pure helpers |
| `src/feed.rs` | `feed_is_valid`, `HAYAHORA_ACTIVE_JQ`, `cf_blocked_count` jq |
| `src/env.rs` | `set -a; source .env`, `${VAR:-default}` |
| `src/log.rs` | `log`, `rotate_log` |
| `src/http.rs` | `curl` (ureq + rustls/ring, bundled roots, no redirects, any status) |
| `src/dns.rs` | `dig +short +time=2 +tries=1 [@server] [+subnet=]` |
| `src/state.rs` | `atomic_write`, state/ips/clear/outbox file helpers, `cksum` |
| `src/run.rs` | `toggle-proxy.sh` body (lock, quarantine, outbox, feed, per-domain flow, alerts) |
| `src/entrypoint.rs` | `entrypoint.sh` and the Dockerfile `HEALTHCHECK` |

Dependencies (43 crates in the Linux build graph): `ureq` (blocking HTTPS, no async runtime),
`rustls` with `ring` (no cmake, smaller than aws-lc-rs), `serde_json` with `preserve_order`
(rewritten state entries keep jq's key order), `signal-hook` (TERM/INT without polling), `libc`
(`localtime_r` for log timestamps, `kill(pid, 0)` for the lock). DNS is a 300-line stub resolver
(no hickory/tokio).

## Behaviour inventory

Each item maps to the Rust symbol and the test that covers it. "IT" = scenario in
`tests/test-integration.sh` (run for both implementations; `tests/parity.sh` diffs every run),
"EP" = `tests/test-entrypoint.sh`, "unit" = `cargo test`.

### Environment

| Item | Bash | Rust | Test |
|---|---|---|---|
| `.env` next to the program, sourced with `set -a` (wins over env), re-read every run | toggle-proxy.sh:24 | `env::Env::with_dotenv`, `run::run_once` | unit `dotenv_subset` |
| `LOG_FILE` default `<dir>/logs/toggle-proxy.log` | :34 | `run_once` | IT `defaults-unset`, all |
| `STATE_FILE` default `<dir>/state/proxy_disabled.json`; ips/clear/outbox/lock derived from it | :35, :122, :276, :455, :457 | `state::Paths::new` | unit `derived_paths`, IT `lock-custom-state` |
| `DRY_RUN` exactly `true` | :36 | `Run::new` | IT `hysteresis`, `dry-run-*`, `corrupt-dry-run`, `outbox-dry-run` |
| `TELEGRAM_BOT_TOKEN`, `TELEGRAM_CHAT_ID` (both needed) | :37 | `Run::tg_enabled` | IT outbox/telegram cases |
| `HAYAHORA_API` default | :39 | `Run::new` | IT (mock URL) |
| `PROTECTED_DOMAINS` + builtin `media.upload-post.com`, canonical, subdomains | :48, :204 | `Run::is_protected_domain` | IT `protected-case` |
| `LOG_MAX_BYTES` 0..1e12, default 5242880, WARN on invalid | :57 | `run_once` | IT `log-rotation` |
| `CLOUDFLARE_API_TOKEN`, `DOMAINS` required (DRY_RUN: only DOMAINS), exit 1 | :333 | `Run::body` | parity (all runs set them) |
| `DOMAINS` `ZONE:DOMAIN,...`, first line, xargs trim, canonical, ERROR on malformed, exit 1 if none | :703 | `Run::body`, `xargs_trim` | unit `xargs_like_trim`, IT `names-canonical` |
| `MAX_DISABLED_HOURS` 1..720 default 12, WARN | :725 | `Run::body` | IT `max-hours-*` |
| `MIN_CLEAR_MINUTES` 0..10080 default 15, WARN | :734 | `Run::body` | IT `minutes-08`, `hysteresis-zero` |
| `CHECK_INTERVAL` 10..86400 default 300, `WARN:` echo | entrypoint.sh:16 | `entrypoint::check_interval` | EP `real-interval-*`, unit `interval_parsing` |
| `HEARTBEAT_FILE` default `/tmp/heartbeat` | entrypoint.sh:13 | `entrypoint::run_loop`, `healthcheck` | EP heartbeat/healthcheck |
| Test-only overrides (unset in production) | stub PATH | `TOGGLE_TEST_CF_API_BASE`, `TOGGLE_TEST_TELEGRAM_API_BASE`, `TOGGLE_TEST_DNS_SERVER`, `TOGGLE_TEST_NOW_FILE` | all IT/EP rust runs |

### Run flow

| Item | Bash | Rust | Test |
|---|---|---|---|
| mkdir log/state dirs, exit 1 on failure | :51 | `run_once` | — (manual) |
| mkdir lock with PID, stale if PID dead or > 30 min, rename-break, `Otra instancia...` exit 0 | :276-312 | `take_lock_or_exit`, `LockGuard` | IT `lock-live`, `lock-old`, `lock-dead`, `lock-custom-state` |
| Log rotation `.1`/`.2` after the lock | :63, :318 | `Logger::rotate` | IT `log-rotation` |
| TERM/INT: `Senal recibida: saliendo.`, exit 143, lock released | :317 | `run::INTERRUPTED`, `Run::checkpoint` | EP `real-term-during-run` |
| Quarantine state/ips/clear/outbox (`.corrupt-<epoch>`, ERROR, alert once; DRY_RUN does not move) | :629-690 | `Run::quarantine_if_invalid`, `notify_corrupt_files`, `state_quarantine_exists` | IT `corrupt-*` |
| Outbox flush at start (not DRY_RUN), stop at first retryable, drop permanent | :169 | `Run::flush_outbox` | IT `outbox-*` |
| Feed: one GET, `-f` (>= 400 fails), 15 s, gzip, validation, WARN with first 200 chars | :745 | `Run::body`, `feed::parse` | unit `feed_is_valid_cases`, IT `feed-*` |
| Feed down + empty state: fail-safe exit 0 (corrupt alert still sent) | :766 | `Run::body` | IT `corrupt-state-feed-down` |
| Per domain: reconcile pending (GET; grey confirms + alerts, proxied drops, 404/81044 drops, else retry) | :916, :1045 | `Run::reconcile_pending` | IT `ambiguous-patch`, `pending-*` |
| Candidates: saved IPs when state exists, legacy broad check without them | :1059 | `Run::saved_ips_for`, `Feed::cf_blocked_count` | IT `feed-null-description`, `corrupt-ips` |
| Candidates: 18 apex lookups (system, 1.1.1.1, 8.8.8.8, 9.9.9.9, Google ECS x5; A+AAAA), Cloudflare-only, sorted unique | :476 | `apex_queries`, `cloudflare_only`, `dns::Resolver` | unit `apex_query_set`, IT `cidr-origin-not-cloudflare` |
| Grey apex: proxied in-scope hosts (no wildcard, unique, max 10), 7 lookups each | :501 | `Run::resolve_child_candidates` | IT `grey-apex-proxied-child`, `child-candidates-bounded` |
| Exact CIDR membership, /24 and /48 neighbours only inside Cloudflare, exact first | lib:69-250 | `ipmatch::Prepared`, `find_blocks` | unit `match_rules_*`, `cf4/cf6_boundaries`, `find_blocks_*` |
| Match WARN lines, reason summary (3 + `+N mas`) | :1097 | `Run::body`, `summarize_matches` | unit, IT `telegram-rejected-and-bounded` |
| Feed down: clear timer reset, timeout from oldest `disabled_at` (epoch or ISO), unreadable = expired | :1116 | `Run::body`, `epoch_of`, `iso_to_epoch` | IT `legacy-iso-*`, `unparseable-timestamp`, `timeout-oldest`, `outage-resets-clear` |
| Blocked: DRY_RUN messages, reset clear mark, save IPs, disable | :1158 | `Run::body` | IT `dry-run-*`, `hysteresis` |
| Disable: list zone (paginated, max 50 pages, cache per domain), scope, proxiable, not read-only, partial warnings, protected, re-apply, write-ahead pending, PATCH `{"proxied":false}`, 4xx removes intent, no response keeps it | :406, :796 | `Run::cf_list_records`, `disable_domain`, `partial_mitigation_warnings` | IT `readonly-and-api-errors`, `pagination-101`, `cname-other-zone`, `read-only-same-name`, `patch-body`, `atomic-tmp` |
| Clear: hysteresis mark, wait message, DRY_RUN message | :1190 | `Run::body`, `restore_due` | IT `hysteresis*`, `minutes-08` |
| Enable: GET each record, SKIP if proxied, rename WARN, PATCH `{"proxied":true}`, per-record accounting, 404 resolved, partial restore line | :952 | `Run::enable_domain` | IT `partial-restore`, `restore-missing`, `rename-not-reverted` |
| End: delete state/ips/clear when empty (keep ips/clear if a state quarantine exists) | :1239 | `Run::body` | IT `hysteresis`, `corrupt-state` |
| Alerts: DESHABILITADO, REAPLICADO, REHABILITADO, corrupt; truncation and HTML escape | :1253-1297 | `Run::body`, `tg_part`, `truncate_text`, `html_escape` | unit, IT (parity diffs every payload byte) |
| Telegram: JSON body, 0/1/2 classification, retry_after, outbox (cksum dedupe, cap 20) | :89-165 | `Run::send_telegram`, `notify_telegram`, `outbox_add`, `state::cksum_hash` | unit `cksum_matches_posix`, IT `outbox-*` |
| Write-ahead state, atomic unique tmp (0600) + rename | :226, :257 | `state::atomic_write`, `Run::state_*` | unit `atomic_write_and_raw`, IT `atomic-tmp`, `log-failure` |
| Unguarded writes under `set -e` (save IPs, clear/ips forget after restore, state init) exit 1 | :1172-1177, :1023 | `map_err(|_| Exit(1))` | — (needs a read-only fs) |
| Final WARN on errors, `Hecho.` | :1299 | `Run::body` | all IT |

### Loop, signals, Docker

| Item | Bash | Rust | Test |
|---|---|---|---|
| Banner (Interval, Domains, DRY_RUN, Telegram, Timeout) | entrypoint.sh:22 | `entrypoint::run_loop`, `banner_domains` | EP `banner`, unit `banner_domain_list` |
| Heartbeat touched before each check | :55 | `entrypoint::touch` | EP heartbeat |
| TERM/INT during a check: `Senal X: esperando...`, wait, `Senal X: saliendo.`, exit 0 | :35 | `install_signals`, `run_loop` | EP `real-term-during-run` |
| TERM/INT during the sleep: immediate exit 0 | :61 | `Condvar::wait_timeout_while` | EP `real-term-during-sleep`, `real-int` |
| HEALTHCHECK: heartbeat younger than 3 x CHECK_INTERVAL | Dockerfile | `entrypoint::healthcheck` | EP `healthcheck:*` |

### Intentional changes

1. **Lock holding our own PID is stale.** The loop now runs checks in-process, so a lock left by a
   crashed check holds PID 1, which is alive (it is us). Bash would wait 30 minutes; Rust logs
   `Lock huerfano encontrado (PID 1 es este mismo proceso). Limpiando.` A lock written by the Bash
   version (other PID) behaves as before.
2. **Healthcheck parses CHECK_INTERVAL like the loop** (base 10, 10..86400, default 300). The old
   `sh` arithmetic read `060` as octal and failed on `abc`.
3. **Child-candidate listing retry logs normally.** In Bash, when the zone listing failed, the retry
   inside `$(resolve_child_candidates)` captured its own ERROR log lines as "candidates" (then
   logged as `IPs candidatas: [..] [ERROR] ...`). Rust logs the error and reports no candidates.
   No decision changes (garbage lines never matched an IP).
4. **No dependency check** (`curl jq dig`): there are no external commands.
5. **DNS answers**: only A/AAAA records are collected; `dig +short` also printed CNAME targets,
   which `is_cloudflare_ip` discarded. A truncated UDP answer is retried over TCP like dig.

## Tasks

| ID | Task | Route | Status |
|---|---|---|---|
| R1 | Rust port: pure helpers + feed + env + log + http + dns + state + run + loop, unit tests ported 1:1 from `tests/test-ip-match.sh` | inline (delegated worker executing directly) | done |
| R2 | Parity harness: `IMPL=bash|rust` in `test-integration.sh`/`test-entrypoint.sh`, `mock_server.py` backed by the same stubs, `tests/parity.sh` | inline | done |
| R3 | Docker: multi-stage musl build, scratch image, `healthcheck` subcommand, STOPSIGNAL | inline | done |
| R4 | Benchmark Bash vs Rust (`benches/compare.sh`) | inline | done |
| R5 | Remove Bash scripts and `lib/`, README update | inline | done |

## Verification evidence

Toolchain: rustc/cargo 1.100.1 (rustup from Homebrew); MSRV build checked with
`cargo +1.85 build --release --locked`; Linux static builds checked with
`cargo zigbuild --release --locked --target {x86_64,aarch64}-unknown-linux-musl`.

- R1: `cargo fmt --check` clean; `cargo clippy --all-targets -- -D warnings` clean;
  `cargo test` 31 passed / 0 failed (the 206 checks of `tests/test-ip-match.sh` grouped into
  18 tests in `ipmatch` and `feed`, plus dns, env, state, run and loop helpers).
  RED/GREEN: the unit ports were written against the Bash expectations and passed on the first
  run; the only failing expectation was a wrong hand-computed `cksum` value in the new test,
  fixed against `printf hello | cksum` (3287646509 5). No RED observed in the implementation.
- R2: `bash tests/test-integration.sh` (IMPL=rust) 142 ok / 0; IMPL=bash 142 ok / 0 on bash 5
  and `/bin/bash` 3.2 (before the Bash files were removed). `bash tests/parity.sh`:
  **62 of 62 cases identical** (log without timestamps, Cloudflare/feed/Telegram calls, Telegram
  payload bytes, state files bytes, resulting DNS records, per run). First parity run: 7 cases
  differed only by harness normalisation (`//` in `$TMPDIR`, a timestamp not at line start);
  fixed in the harness, no product change. `bash tests/test-entrypoint.sh`: rust 16 ok / 0,
  bash 26 ok / 0 (16 shared real-app scenarios + 10 fake-child ones).
  Real network: `DRY_RUN` on 8 public domains, Bash and Rust back to back twice: identical log
  (timestamps stripped, 72 lines), including every `IPs candidatas` line (same DNS results).
- R3: Dockerfile not built locally (no Docker daemon on this machine). The same build
  (`--release --locked`, static musl) was verified with cargo-zigbuild: x86_64 1,925,168 bytes,
  aarch64 1,692,112 bytes, `file`: "statically linked, stripped".
- R4: see Benchmark.
- R5: after removal, `bash tests/run-all.sh`: fmt, clippy, cargo test, release build,
  integration 142/0, loop 16/0, parity 62/62 (Bash taken from `git archive 3044833`).

## Benchmark

`bash benches/compare.sh 5` on macOS arm64 (M-series), live hayahora feed (6.3 MB, 21,816
entries) and real DNS, DRY_RUN, 8 domains, median of 5:

| Implementation | Wall (s) | CPU user+sys (s) | Max RSS (KiB) | Peak footprint (KiB) |
|---|---|---|---|---|
| Bash (toggle-proxy.sh) | 4.30 | 2.20 | 74,432 (largest process: jq on the feed) | n/a |
| Rust (laliga-toggle once) | 0.30 | 0.10 | 13,456 | 3,600 |

Idle loop after one check: RSS 13.4 MB on macOS, of which the physical footprint (private dirty
memory, `vmmap`) is 2.9 MB; the rest is resident pages of the shared system libraries that macOS
counts in RSS (a run with no TLS stays at 2.7 MB RSS). CPU time did not move over 10 s idle
(0:00.08). A static musl binary on Linux has no shared libraries, so its RSS should be close to
the footprint; not measured (no Linux host or Docker here).

Sizes: binary 1.55 MB (macOS arm64), 1.93 MB (x86_64 musl), 1.69 MB (aarch64 musl). The scratch
image is the binary plus three empty directories (~2 MB); the previous image was Alpine 3.20 +
bash, curl, jq and bind-tools (not measured here).

## Commits

- `79fecf1` feat: port the toggle to a Rust binary
- `b4cba59` test: run the integration and loop scenarios against both implementations
- `37d4c0a` perf(feed): parse the hayahora feed while it streams in
- `41221bd` build(docker): build a static musl binary into a scratch image
- `89a6b19` test(bench): compare Bash and Rust on a real DRY_RUN check
- docs(odd): this document
- refactor!: remove the Bash implementation (last commit of the branch)

## Cutover risks

- **Compose/Coolify overrides.** The image has no shell: a `healthcheck:` or `command:` in the
  Coolify compose that calls `sh`, `stat` or `./entrypoint.sh` will fail. Use the image's own
  HEALTHCHECK, or `["/app/laliga-toggle", "healthcheck"]`.
- **State volume.** Same paths and byte-identical JSON (parity covers it). A lock directory left
  by the Bash version is broken by the usual rules (dead PID or > 30 min).
- **DNS.** Same servers and ECS subnets; the system resolver is read from `/etc/resolv.conf` of the
  container (Docker's). EDNS cookie and CNAME lines of `dig` are not reproduced (no effect on the
  candidates). Real-network comparison matched on 8 domains.
- **TLS roots** are the bundled Mozilla set (webpki-roots), not the Alpine CA store.
- **Log timestamps** use libc local time like `date` did; scratch has no zoneinfo, so a `TZ=Area/City`
  is UTC, the same as the Alpine image without tzdata.
- **Memory on Linux** not measured; the target (< 5 MB idle) is inferred from the macOS footprint.

## Review round 1 (Codex gpt-6.2-sol on 3044833..b32540f, 2026-12-08)

| ID | Finding | Fix | Tests (RED -> GREEN) |
|---|---|---|---|
| F1 | `.env` `DRY_RUN=${DRY_RUN:-true}` read as empty, so live mode | `94b9ccd` sanitize first, then `5748e36`: Bash default forms implemented (checked against bash), any other syntax or a DRY_RUN other than true/false logs ERROR and exits 1 | IT `dry-run-dotenv-default` RED 0/2 -> GREEN 2/2; unit `default_expansions_follow_bash`, `unsupported_syntax_is_an_error` |
| F2 | lock broken across containers (foreign PID looks dead) | `8f3648d`: flock on `state/toggle-proxy.lock` + Bash lock.d still taken (old Bash containers wait) and honoured until 30 min unless it carries our owner marker | IT `lock-dead` RED -> GREEN (intentional diff from Bash), new `lock-two-processes` (one PATCH), `lock-dead-old`; unit `flock_excludes_a_second_holder`, `lock_dir_left_by_us_is_stale_but_a_bash_one_is_honoured` |
| F3 | serial TCP fallback without a batch deadline; prefetch detached on feed failure | `07ec8cc`: one 6 s deadline per batch, cancel polled every 100 ms, TCP retries 4 at a time in scoped threads, prefetch cancelled and joined on drop | unit: silent server, cancel, TCP fallback answers, 10 hanging TCP retries end by the deadline. RED not runnable (the old API had no deadline; by construction 10 x 2 s serial) |
| F4 | parity ignored runner exit codes and missing cases | `00e8f6d`: exit codes, identical case inventory, documented expected diffs must differ | first run caught a stale release binary (exit 1) |
| F5 | no tests beyond the mock | `e36ab7e` + F3 DNS tests | 4 HTTP/HTTPS tests |
| F6 | raw external data in log lines | `94b9ccd`: control characters escaped, fields capped (300), lines capped (2000) | unit `sanitize_*`, `log_line_is_one_line`; parity unchanged |
| F7 | scratch image not smoke-tested | `9ead733`: explicit crt-static and `RUN ["/app/laliga-toggle","--version"]` in the scratch stage (fails on a dynamic binary); commands in README | zigbuild x86_64 musl: statically linked, 1,941,840 bytes; MSRV 1.85 build ok |

Intentional changes added: `lock-dead` (fresh Bash lock with a PID unknown here is respected) and
`lock-dead-old` (same break, reason "tiene mas de 30 minutos" instead of "PID N ya no existe");
DRY_RUN other than true/false and unsupported `.env` syntax refuse to run (Bash went live).

## Shadow test on hermes-vps (team lead, image 066a704, 2026-12-08)

Decisions and non-IP log lines identical; Bash ~10.5 s vs Rust ~1.05 s per run. But the
`IPs candidatas` sets of Rust varied between runs (Bash 15,13,13,15,5,5,5 every run; Rust lost or
gained IPs, e.g. lost 188.114.96.12/97.12 and 2a06:98c1:3120::c/3121::c for radardetrenes.com).

Findings (from the Mac):
- ECS encoding is not the cause: our OPT RDATA is byte-identical to `dig +subnet` (captured dig
  9.10.6 query bytes; test `ecs_option_is_byte_identical_to_dig` passes on the old resolver too).
- From Spain every resolver (system, 1.1.1.1, 8.8.8.8, 9.9.9.9, Google with each ECS subnet) and
  even foreign ECS subnets return the same answers (Cloudflare's authoritative ignores ECS; the
  answer follows the resolver's egress), so the variance cannot be reproduced here: 10 runs of
  `benches/dns-compare.sh` on 8 domains are identical (4,4,4,4,5,4,0,4 every run, no IP only on
  either side).
- Likely cause on the VPS: the old resolver sent every query of a run from one UDP socket, i.e.
  one flow per resolver; anycast resolvers pick a backend per flow (each with its own cache and
  egress), whereas each `dig` process used a new source port. Plus no resend when a datagram was
  lost (100+ queries in a burst).

Fix `571b412`: one socket (source port) per query, at most 8 in flight per server, one resend on
silence within the 6 s batch deadline. RED on the previous resolver:
`every_query_uses_its_own_source_port` (1 port for 20 queries) and `a_lost_datagram_is_sent_again`
failed; GREEN now. `405b225`: `laliga-toggle resolve [-v]` and `benches/dns-compare.sh` to verify on
the VPS. 8 domains resolve in 0.10-0.18 s from the Mac. run-all: cargo test 48/0, integration
147/0, loop 16/0, parity 65/65.

Pending: re-run the comparison on hermes-vps (`bash benches/dns-compare.sh 10 <domains>` with the
new binary, or `laliga-toggle resolve -v` inside the container to see which query returns each IP).

### Round 2 on hermes-vps (252e0aa)

Rust was stable but always missed 104.21.48.226, 172.67.188.62 and two IPv6 for radardetrenes.com.
The team lead found Quad9 answers by query shape (`+noedns` or `+dnssec` give the 188.114.x set,
dig's default gives the 104.21.x set). Fix: queries now match dig 9.18/9.20 defaults (RD+AD,
OPT 1232/v0/DO=0, ECS then COOKIE). Test `query_bytes_match_dig_defaults` pins bytes captured
from dig 9.20.31; RED on the previous encoder, GREEN now. run-all: 48/0 unit, 147/0 integration,
16/0 loop, parity 65/65. Pending: VPS re-run.

### Round 3: wider candidate coverage (owner-approved, beyond Bash)

VPS re-run with 3535144 reached parity (decisions and non-IP log lines identical; candidate sets
vary run to run in both versions, mean 9.00 Bash vs 9.02 Rust IPs per domain). Owner approved
`DNS_QUERY_ROUNDS` (1-5, default 3, 1 = Bash): every query is sent N times on independent sockets
and the answers united. Tests first: unit `dns_query_rounds_setting` and
`each_query_is_repeated_and_answers_are_united` (RED: did not compile), IT `dns-query-rounds`
(27 apex A queries with 3, WARN and 3 with 9; listed as an intentional parity difference; the
harness runs Rust with 1). run-all: 50/0 unit, 149/0 integration, 16/0 loop, parity 66/66.
Mac, 8 domains, DRY_RUN `once`: rounds 1 0.18-0.23 s, rounds 3 0.45-0.57 s, rounds 5 0.67 s;
any setting occasionally 2.1 s when one datagram is lost (2 s wait before the resend).

### Review round 2 (Codex, b32540f..3535144)

- `.env` read or UTF-8 errors were ignored (a non-UTF-8 comment made DRY_RUN vanish): now ERROR,
  exit 1. Test `unreadable_dotenv_fails_closed` (RED -> GREEN); manual check: exit 1 with the
  ERROR line.
- Resends of explicit-resolver queries went to the system resolver: now they keep their target.
  Tests `resends_keep_an_explicit_target` (RED: system server was queried -> GREEN; also covers the
  DNS_QUERY_ROUNDS copies) and `system_queries_move_to_the_next_nameserver`.
- run-all: 53/0 unit, 149/0 integration, 16/0 loop, parity 66/66.

### Review round 3 (Codex, afc57a3)

DNS_QUERY_ROUNDS repeats were interleaved with the first queries and could starve later domains
with a slow resolver. Now `Resolver::resolve_rounds` runs a complete rounds=1 pass first and the
repeats only with the time left, pass-major. Test `repeats_never_starve_a_first_pass` (300 ms
responder, 3 s budget, 3 domains x 18; RED on the interleaved order, GREEN now) and
`rounds_send_every_query_again_with_time_left`. run-all: 55/0 unit, 149/0 integration, 16/0 loop,
parity 66/66. Mac, 8 domains, rounds 3: 0.48-0.63 s.

## Next step

Owner review of the branch; build the image on a host with Docker, run it once with
`DRY_RUN=true` against a copy of the production state volume, then merge (merging `main` deploys).
