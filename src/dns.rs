//! Minimal DNS stub resolver replacing `dig +short +time=2 +tries=1`.
//!
//! Each query goes out on its own UDP socket (its own source port, as every
//! `dig` process had: anycast resolvers such as 8.8.8.8 spread flows over
//! backends by 5-tuple, and one shared socket pins every query to a single
//! backend and its cached answer). Queries to one server are paced: at most
//! PER_SERVER in flight, the next one leaves when an answer arrives. Each
//! query waits 2 s for its answer; one that gets none is sent once more
//! (system queries move on to the next nameserver), which can only add
//! answers that a lost datagram would have hidden. Everything ends by the
//! batch deadline.
//!
//! Queries carry EDNS(0) (UDP size 1232) and, when asked, an EDNS Client
//! Subnet option byte-identical to `dig +subnet=a.b.c.d/nn`. A truncated
//! answer is retried over TCP. Only A/AAAA records of the answer section are
//! returned: the CNAME lines `dig +short` also printed were dropped by
//! `is_cloudflare_ip` anyway.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

pub const TYPE_A: u16 = 1;
pub const TYPE_AAAA: u16 = 28;
/// dig +time=2 +tries=1: one UDP try per server, 2 s.
const TIMEOUT: Duration = Duration::from_secs(2);
/// How often cancellation is checked while waiting.
const POLL: Duration = Duration::from_millis(100);
/// Queries in flight per server at once (dig ran them one by one).
const PER_SERVER: usize = 8;
/// UDP attempts per query: dig's single try plus one resend on silence.
const RETRY_ROUNDS: usize = 2;
/// Truncated answers retried over TCP at the same time.
const TCP_WORKERS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Server {
    /// /etc/resolv.conf
    System,
    Ip(IpAddr),
}

#[derive(Debug, Clone)]
pub struct Query {
    pub server: Server,
    pub name: String,
    pub qtype: u16,
    /// EDNS Client Subnet (IPv4 network, prefix length)
    pub ecs: Option<(Ipv4Addr, u8)>,
}

pub struct Resolver {
    system: Vec<SocketAddr>,
    /// Test hook: every query goes to this server (TOGGLE_TEST_DNS_SERVER).
    override_server: Option<SocketAddr>,
    /// Port of the explicit resolvers (53; tests use local servers).
    explicit_port: u16,
}

impl Resolver {
    pub fn new(override_server: Option<SocketAddr>) -> Self {
        let mut system = std::fs::read_to_string("/etc/resolv.conf")
            .map(|t| parse_resolv_conf(&t))
            .unwrap_or_default();
        if system.is_empty() {
            system.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 53));
        }
        Resolver {
            system,
            override_server,
            explicit_port: 53,
        }
    }

    /// Test constructor: these system nameservers, explicit resolvers on
    /// `explicit_port`.
    #[cfg(test)]
    pub fn with_servers(system: Vec<SocketAddr>, explicit_port: u16) -> Self {
        Resolver {
            system,
            override_server: None,
            explicit_port,
        }
    }

    /// Resolve a batch; returns the A/AAAA answers of each query (as text,
    /// the way dig prints them), empty on any failure.
    ///
    /// Everything (UDP rounds, the fallback to the next system nameserver,
    /// TCP retries of truncated answers) ends by `deadline`, and `cancel` is
    /// polled at least every 100 ms, so the caller can always join quickly.
    pub fn resolve(
        &self,
        queries: &[Query],
        deadline: Instant,
        cancel: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Vec<String>> {
        let mut results = vec![Vec::new(); queries.len()];
        let mut pending: Vec<usize> = (0..queries.len()).collect();
        let mut targets: Vec<SocketAddr> =
            queries.iter().map(|q| self.target(q.server, 0)).collect();
        // Round 0 to every server; a query that got no response at all is
        // sent once more (system queries to the next nameserver, while there
        // are more) as long as there is time left.
        let mut round = 0;
        loop {
            let unanswered =
                self.round(queries, &pending, &targets, &mut results, deadline, cancel);
            round += 1;
            if Instant::now() >= deadline || cancel() {
                break;
            }
            let system_rounds = if self.override_server.is_some() {
                RETRY_ROUNDS
            } else {
                self.system.len().max(RETRY_ROUNDS)
            };
            pending = unanswered
                .into_iter()
                .filter(|&i| match queries[i].server {
                    Server::System => round < system_rounds,
                    Server::Ip(_) => round < RETRY_ROUNDS,
                })
                .collect();
            if pending.is_empty() {
                break;
            }
            // A resend keeps its target; only system queries move on to the
            // next nameserver of resolv.conf
            for &i in &pending {
                if queries[i].server == Server::System {
                    targets[i] = self.target(Server::System, round);
                }
            }
        }
        results
    }

    /// Every query `rounds` times, answers united per query (index-aligned
    /// with `queries`). The first pass is a complete `resolve` (with its
    /// resend) exactly as `rounds = 1`; the repeats only run in the time left
    /// before `deadline`, pass after pass, so they can add answers but never
    /// take budget or slots from a first query.
    pub fn resolve_rounds(
        &self,
        queries: &[Query],
        rounds: usize,
        deadline: Instant,
        cancel: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Vec<String>> {
        let mut united = self.resolve(queries, deadline, cancel);
        let extra = rounds.max(1) - 1;
        if extra > 0 && !queries.is_empty() && Instant::now() < deadline && !cancel() {
            // Pass-major: every query once more before any query a third time
            let again: Vec<Query> = (0..extra).flat_map(|_| queries.iter().cloned()).collect();
            let answers = self.resolve(&again, deadline, cancel);
            for (k, a) in answers.into_iter().enumerate() {
                united[k % queries.len()].extend(a);
            }
        }
        for u in &mut united {
            u.sort();
            u.dedup();
        }
        united
    }

    fn target(&self, server: Server, round: usize) -> SocketAddr {
        if let Some(s) = self.override_server {
            return s;
        }
        match server {
            Server::System => self.system[round.min(self.system.len() - 1)],
            Server::Ip(ip) => SocketAddr::new(ip, self.explicit_port),
        }
    }

    /// Send the pending queries (each on its own socket, at most PER_SERVER
    /// in flight per server) and wait up to 2 s for each answer, never past
    /// `deadline`. Returns the indices with no response at all.
    fn round(
        &self,
        queries: &[Query],
        pending: &[usize],
        targets: &[SocketAddr],
        results: &mut [Vec<String>],
        deadline: Instant,
        cancel: &(dyn Fn() -> bool + Sync),
    ) -> Vec<usize> {
        struct Flight {
            i: usize,
            id: u16,
            sock: UdpSocket,
            until: Instant,
        }
        let base = id_seed();
        let mut wires: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut no_answer: Vec<usize> = Vec::new();
        // Per-server queues, in query order
        let mut queues: Vec<(SocketAddr, std::collections::VecDeque<usize>)> = Vec::new();
        for (n, &i) in pending.iter().enumerate() {
            let q = &queries[i];
            match encode_query(base.wrapping_add(n as u16), &q.name, q.qtype, q.ecs) {
                Some(w) => {
                    wires.insert(i, w);
                    match queues.iter_mut().find(|(t, _)| *t == targets[i]) {
                        Some((_, qu)) => qu.push_back(i),
                        None => queues.push((targets[i], std::collections::VecDeque::from([i]))),
                    }
                }
                None => no_answer.push(i),
            }
        }
        let mut flights: Vec<Flight> = Vec::new();
        let mut truncated: Vec<usize> = Vec::new();
        let launch = |i: usize, flights: &mut Vec<Flight>, no_answer: &mut Vec<usize>| {
            let target = targets[i];
            let bind: SocketAddr = if target.is_ipv6() {
                (Ipv6Addr::UNSPECIFIED, 0).into()
            } else {
                (Ipv4Addr::UNSPECIFIED, 0).into()
            };
            let wire = &wires[&i];
            let sent = UdpSocket::bind(bind).ok().and_then(|s| {
                s.set_nonblocking(true).ok()?;
                s.send_to(wire, target).ok()?;
                Some(s)
            });
            match sent {
                Some(sock) => flights.push(Flight {
                    i,
                    id: u16::from_be_bytes([wire[0], wire[1]]),
                    sock,
                    until: (Instant::now() + TIMEOUT).min(deadline),
                }),
                None => no_answer.push(i),
            }
        };
        // Keep every server's window full (a failed send frees its slot)
        let top_up = |flights: &mut Vec<Flight>,
                      queues: &mut Vec<(SocketAddr, std::collections::VecDeque<usize>)>,
                      no_answer: &mut Vec<usize>| {
            for (t, qu) in queues.iter_mut() {
                while flights.iter().filter(|f| targets[f.i] == *t).count() < PER_SERVER {
                    match qu.pop_front() {
                        Some(i) => launch(i, flights, no_answer),
                        None => break,
                    }
                }
            }
        };
        top_up(&mut flights, &mut queues, &mut no_answer);
        let mut buf = [0u8; 4096];
        while !flights.is_empty() && !cancel() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            // Expired flights: no response
            let mut done: Vec<usize> = Vec::new();
            for (k, f) in flights.iter().enumerate() {
                if now >= f.until {
                    done.push(k);
                }
            }
            for k in done.into_iter().rev() {
                let f = flights.swap_remove(k);
                no_answer.push(f.i);
            }
            top_up(&mut flights, &mut queues, &mut no_answer);
            if flights.is_empty() {
                break;
            }
            // Wait for any socket, up to the nearest expiry or POLL
            let next = flights.iter().map(|f| f.until).min().unwrap_or(now + POLL);
            let wait = next.saturating_duration_since(now).min(POLL);
            let mut fds: Vec<libc::pollfd> = flights
                .iter()
                .map(|f| libc::pollfd {
                    fd: std::os::unix::io::AsRawFd::as_raw_fd(&f.sock),
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect();
            // SAFETY: fds points to flights.len() valid pollfd structs.
            let ready = unsafe {
                libc::poll(
                    fds.as_mut_ptr(),
                    fds.len() as libc::nfds_t,
                    wait.as_millis() as i32,
                )
            };
            if ready > 0 {
                let mut answered: Vec<usize> = Vec::new();
                for (k, pfd) in fds.iter().enumerate() {
                    if pfd.revents == 0 {
                        continue;
                    }
                    let f = &flights[k];
                    while let Ok((n, from)) = f.sock.recv_from(&mut buf) {
                        let target = targets[f.i];
                        if from != target
                            && !(from.ip().is_loopback()
                                && target.ip().is_loopback()
                                && from.port() == target.port())
                        {
                            continue;
                        }
                        let q = &queries[f.i];
                        match decode_response(&buf[..n], f.id, &q.name, q.qtype) {
                            Some(Decoded::Answers(a)) => {
                                results[f.i] = a;
                                answered.push(k);
                                break;
                            }
                            Some(Decoded::Truncated) => {
                                truncated.push(f.i);
                                answered.push(k);
                                break;
                            }
                            None => {}
                        }
                    }
                }
                answered.sort_unstable();
                for k in answered.into_iter().rev() {
                    flights.swap_remove(k);
                }
                top_up(&mut flights, &mut queues, &mut no_answer);
            }
        }
        // Cancelled: whatever is still in flight or queued got no answer
        no_answer.extend(flights.iter().map(|f| f.i));
        for (_, qu) in queues {
            no_answer.extend(qu);
        }
        // TCP retries in parallel (at most TCP_WORKERS at a time), all scoped:
        // every thread is joined before this returns, by `deadline` at the
        // latest (TCP gets its own 2 s like dig, within the batch deadline)
        let tcp_end = (Instant::now() + TIMEOUT).min(deadline);
        for chunk in truncated.chunks(TCP_WORKERS) {
            if cancel() || Instant::now() >= tcp_end {
                break;
            }
            let answers: Vec<(usize, Option<Vec<String>>)> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|&i| {
                        let q = &queries[i];
                        let wire = &wires[&i];
                        let target = targets[i];
                        let h = std::thread::Builder::new()
                            .stack_size(64 * 1024)
                            .spawn_scoped(scope, move || {
                                tcp_query(target, wire, &q.name, q.qtype, tcp_end, cancel)
                            });
                        (i, h)
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|(i, h)| (i, h.ok().and_then(|h| h.join().ok()).flatten()))
                    .collect()
            });
            for (i, a) in answers {
                if let Some(a) = a {
                    results[i] = a;
                }
            }
        }
        no_answer
    }
}

fn id_seed() -> u16 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    (nanos ^ (std::process::id() << 7)) as u16
}

pub fn parse_resolv_conf(text: &str) -> Vec<SocketAddr> {
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            if w.next()? != "nameserver" {
                return None;
            }
            let ip: IpAddr = w.next()?.parse().ok()?;
            Some(SocketAddr::new(ip, 53))
        })
        .take(3)
        .collect()
}

/// Query bytes as `dig` 9.18/9.20 sends them by default: RD and AD set,
/// one EDNS(0) OPT record (UDP payload 1232, version 0, DO=0) carrying the
/// ECS option first when asked (`+subnet`) and then a COOKIE option with a
/// fresh 8-byte client cookie. Resolvers answer differently to other shapes:
/// Quad9 returns another Cloudflare answer set to a query without EDNS.
pub fn encode_query(
    id: u16,
    name: &str,
    qtype: u16,
    ecs: Option<(Ipv4Addr, u8)>,
) -> Option<Vec<u8>> {
    let mut w = Vec::with_capacity(80);
    w.extend_from_slice(&id.to_be_bytes());
    w.extend_from_slice(&[0x01, 0x20]); // RD, AD (dig's default flags)
    w.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 1]); // QD=1 AN=0 NS=0 AR=1
    let name = name.trim_end_matches('.');
    if name.is_empty() || name.len() > 253 {
        return None;
    }
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        w.push(label.len() as u8);
        w.extend_from_slice(label.as_bytes());
    }
    w.push(0);
    w.extend_from_slice(&qtype.to_be_bytes());
    w.extend_from_slice(&[0, 1]); // IN
    let mut opts: Vec<u8> = Vec::with_capacity(24);
    if let Some((net, prefix)) = ecs {
        let nbytes = usize::from(prefix).div_ceil(8).min(4);
        let mut addr = net.octets();
        if prefix < 32 {
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            addr = (u32::from(net) & mask).to_be_bytes();
        }
        opts.extend_from_slice(&8u16.to_be_bytes()); // ECS
        opts.extend_from_slice(&((4 + nbytes) as u16).to_be_bytes());
        opts.extend_from_slice(&1u16.to_be_bytes()); // family IPv4
        opts.push(prefix);
        opts.push(0); // scope
        opts.extend_from_slice(&addr[..nbytes]);
    }
    opts.extend_from_slice(&10u16.to_be_bytes()); // COOKIE
    opts.extend_from_slice(&8u16.to_be_bytes());
    opts.extend_from_slice(&client_cookie());
    // OPT pseudo-record: root name, type 41, class = UDP payload, TTL 0
    // (extended RCODE 0, version 0, DO=0)
    w.push(0);
    w.extend_from_slice(&41u16.to_be_bytes());
    w.extend_from_slice(&1232u16.to_be_bytes());
    w.extend_from_slice(&[0, 0, 0, 0]);
    w.extend_from_slice(&(opts.len() as u16).to_be_bytes());
    w.extend_from_slice(&opts);
    Some(w)
}

/// 8 pseudo-random bytes for the DNS client cookie (not a secret: dig
/// derives it from a per-process random value too).
fn client_cookie() -> [u8; 8] {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = nanos
        ^ (u64::from(std::process::id()) << 32)
        ^ COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    // splitmix64
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (x ^ (x >> 31)).to_be_bytes()
}

enum Decoded {
    Answers(Vec<String>),
    Truncated,
}

fn read_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

/// Skip a (possibly compressed) name; returns the offset after it.
fn skip_name(b: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let len = *b.get(at)?;
        if len == 0 {
            return Some(at + 1);
        }
        if len & 0xc0 == 0xc0 {
            return Some(at + 2);
        }
        at += 1 + usize::from(len);
    }
}

/// Read the (uncompressed) question name for a sanity check.
fn read_qname(b: &[u8], mut at: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    loop {
        let len = usize::from(*b.get(at)?);
        if len == 0 {
            return Some((name, at + 1));
        }
        if len & 0xc0 != 0 {
            return None;
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(&String::from_utf8_lossy(b.get(at + 1..at + 1 + len)?));
        at += 1 + len;
    }
}

fn decode_response(b: &[u8], id: u16, name: &str, qtype: u16) -> Option<Decoded> {
    if read_u16(b, 0)? != id {
        return None;
    }
    let flags = read_u16(b, 2)?;
    if flags & 0x8000 == 0 {
        return None; // not a response
    }
    if read_u16(b, 4)? != 1 {
        return None;
    }
    let (qname, after) = read_qname(b, 12)?;
    if !qname.eq_ignore_ascii_case(name.trim_end_matches('.')) || read_u16(b, after)? != qtype {
        return None;
    }
    if flags & 0x0200 != 0 {
        return Some(Decoded::Truncated);
    }
    let mut out = Vec::new();
    if flags & 0x000f != 0 {
        return Some(Decoded::Answers(out)); // NXDOMAIN, SERVFAIL...: dig +short prints nothing
    }
    let ancount = read_u16(b, 6)?;
    let mut at = after + 4;
    for _ in 0..ancount {
        at = skip_name(b, at)?;
        let rtype = read_u16(b, at)?;
        let rdlen = usize::from(read_u16(b, at + 8)?);
        let rdata = b.get(at + 10..at + 10 + rdlen)?;
        match (rtype, rdlen) {
            (TYPE_A, 4) => {
                out.push(Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]).to_string())
            }
            (TYPE_AAAA, 16) => {
                let mut o = [0u8; 16];
                o.copy_from_slice(rdata);
                out.push(Ipv6Addr::from(o).to_string());
            }
            _ => {}
        }
        at += 10 + rdlen;
    }
    Some(Decoded::Answers(out))
}

fn remaining(end: Instant) -> Option<Duration> {
    let left = end.checked_duration_since(Instant::now())?;
    (!left.is_zero()).then_some(left)
}

/// Read exactly `buf.len()` bytes by `end`, giving up early on cancel.
fn read_exact_by(
    s: &mut TcpStream,
    buf: &mut [u8],
    end: Instant,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Option<()> {
    let mut got = 0;
    while got < buf.len() {
        if cancel() {
            return None;
        }
        s.set_read_timeout(Some(remaining(end)?.min(POLL))).ok()?;
        match s.read(&mut buf[got..]) {
            Ok(0) => return None,
            Ok(n) => got += n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return None,
        }
    }
    Some(())
}

fn tcp_query(
    server: SocketAddr,
    wire: &[u8],
    name: &str,
    qtype: u16,
    end: Instant,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<String>> {
    let mut s = TcpStream::connect_timeout(&server, remaining(end)?).ok()?;
    s.set_write_timeout(Some(remaining(end)?)).ok()?;
    let mut msg = (wire.len() as u16).to_be_bytes().to_vec();
    msg.extend_from_slice(wire);
    s.write_all(&msg).ok()?;
    let mut len = [0u8; 2];
    read_exact_by(&mut s, &mut len, end, cancel)?;
    let mut buf = vec![0u8; usize::from(u16::from_be_bytes(len))];
    read_exact_by(&mut s, &mut buf, end, cancel)?;
    let id = read_u16(wire, 0)?;
    match decode_response(&buf, id, name, qtype)? {
        Decoded::Answers(a) => Some(a),
        Decoded::Truncated => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_wire_rejects_bad_names() {
        assert!(encode_query(1, "a..b", TYPE_A, None).is_none());
        assert!(encode_query(1, "", TYPE_A, None).is_none());
    }

    #[test]
    fn decode_a_and_aaaa_answers() {
        let q = encode_query(7, "example.test", TYPE_AAAA, None).unwrap();
        // Build a response: copy the header+question, set QR, AN=2, drop the OPT
        let qend = 12 + "example.test".len() + 2 + 4;
        let mut r = q[..qend].to_vec();
        r[2] = 0x81;
        r[3] = 0x80;
        r[7] = 2; // ANCOUNT
        r[11] = 0; // ARCOUNT
                   // CNAME (ignored) then AAAA, both with a compressed owner name
        r.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 2, 0xc0, 12]);
        r.extend_from_slice(&[0xc0, 12, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
        r.extend_from_slice(
            &"2606:4700:3030::6815:1"
                .parse::<Ipv6Addr>()
                .unwrap()
                .octets(),
        );
        match decode_response(&r, 7, "example.test", TYPE_AAAA) {
            Some(Decoded::Answers(a)) => assert_eq!(a, ["2606:4700:3030::6815:1"]),
            _ => panic!("expected answers"),
        }
        assert!(
            decode_response(&r, 8, "example.test", TYPE_AAAA).is_none(),
            "wrong id"
        );
        assert!(
            decode_response(&r, 7, "other.test", TYPE_AAAA).is_none(),
            "wrong question"
        );
    }

    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// Response to a query: header + question copied, QR set, optional TC
    /// and an A record pointing to the question.
    fn reply(q: &[u8], tc: bool, a: Option<[u8; 4]>) -> Vec<u8> {
        let qend = 12 + {
            let mut at = 12;
            while q[at] != 0 {
                at += 1 + q[at] as usize;
            }
            at + 1 - 12 + 4
        };
        let mut r = q[..qend].to_vec();
        r[2] = 0x81 | if tc { 0x02 } else { 0 };
        r[3] = 0x80;
        r[7] = u8::from(a.is_some());
        r[11] = 0;
        if let Some(ip) = a {
            r.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
            r.extend_from_slice(&ip);
        }
        r
    }

    #[derive(Clone, Copy)]
    enum Udp {
        Silent,
        Truncate,
    }
    #[derive(Clone, Copy)]
    enum Tcp {
        Answer,
        Hang,
    }

    /// A DNS server on 127.0.0.1 (same port for UDP and TCP) until `stop`.
    fn server(udp: Udp, tcp: Tcp, stop: Arc<AtomicBool>) -> SocketAddr {
        let u = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = u.local_addr().unwrap();
        let t = TcpListener::bind(addr).unwrap();
        t.set_nonblocking(true).unwrap();
        u.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let s1 = stop.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            while !s1.load(Ordering::SeqCst) {
                if let Ok((n, from)) = u.recv_from(&mut buf) {
                    if let Udp::Truncate = udp {
                        let _ = u.send_to(&reply(&buf[..n], true, None), from);
                    }
                }
            }
        });
        std::thread::spawn(move || {
            let mut held = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                match t.accept() {
                    Ok((mut c, _)) => {
                        c.set_nonblocking(false).unwrap();
                        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                        let mut len = [0u8; 2];
                        if c.read_exact(&mut len).is_err() {
                            continue;
                        }
                        let mut q = vec![0u8; u16::from_be_bytes(len) as usize];
                        if c.read_exact(&mut q).is_err() {
                            continue;
                        }
                        match tcp {
                            Tcp::Answer => {
                                let r = reply(&q, false, Some([104, 16, 1, 2]));
                                let mut m = (r.len() as u16).to_be_bytes().to_vec();
                                m.extend_from_slice(&r);
                                let _ = c.write_all(&m);
                            }
                            // Accept and never answer
                            Tcp::Hang => held.push(c),
                        }
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        addr
    }

    fn queries(n: usize) -> Vec<Query> {
        (0..n)
            .map(|i| Query {
                server: Server::System,
                name: format!("h{i}.example.test"),
                qtype: TYPE_A,
                ecs: None,
            })
            .collect()
    }

    #[test]
    fn silent_server_ends_at_the_deadline() {
        let stop = Arc::new(AtomicBool::new(false));
        let addr = server(Udp::Silent, Tcp::Hang, stop.clone());
        let r = Resolver::new(Some(addr));
        let t = Instant::now();
        let out = r.resolve(
            &queries(5),
            Instant::now() + Duration::from_millis(400),
            &|| false,
        );
        let took = t.elapsed();
        stop.store(true, Ordering::SeqCst);
        assert!(out.iter().all(Vec::is_empty));
        assert!(
            took >= Duration::from_millis(350) && took < Duration::from_millis(900),
            "{took:?}"
        );
    }

    #[test]
    fn cancel_stops_a_batch_within_a_poll() {
        let stop = Arc::new(AtomicBool::new(false));
        let addr = server(Udp::Silent, Tcp::Hang, stop.clone());
        let r = Resolver::new(Some(addr));
        let flag = Arc::new(AtomicBool::new(false));
        let f2 = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            f2.store(true, Ordering::SeqCst);
        });
        let t = Instant::now();
        let _ = r.resolve(
            &queries(3),
            Instant::now() + Duration::from_secs(10),
            &|| flag.load(Ordering::SeqCst),
        );
        let took = t.elapsed();
        stop.store(true, Ordering::SeqCst);
        assert!(took < Duration::from_millis(600), "{took:?}");
    }

    #[test]
    fn truncated_answers_are_retried_over_tcp() {
        let stop = Arc::new(AtomicBool::new(false));
        let addr = server(Udp::Truncate, Tcp::Answer, stop.clone());
        let r = Resolver::new(Some(addr));
        let out = r.resolve(
            &queries(6),
            Instant::now() + Duration::from_secs(5),
            &|| false,
        );
        stop.store(true, Ordering::SeqCst);
        assert!(
            out.iter().all(|a| a == &["104.16.1.2".to_string()]),
            "{out:?}"
        );
    }

    #[test]
    fn hanging_tcp_fallback_is_bounded_and_parallel() {
        // 10 truncated answers whose TCP retry never answers: serially that
        // was 10 x 2 s; now all of them end by the batch deadline
        let stop = Arc::new(AtomicBool::new(false));
        let addr = server(Udp::Truncate, Tcp::Hang, stop.clone());
        let r = Resolver::new(Some(addr));
        let t = Instant::now();
        let out = r.resolve(
            &queries(10),
            Instant::now() + Duration::from_millis(800),
            &|| false,
        );
        let took = t.elapsed();
        stop.store(true, Ordering::SeqCst);
        assert!(out.iter().all(Vec::is_empty));
        assert!(took < Duration::from_millis(1500), "{took:?}");
    }

    /// Query bytes captured from `dig` 9.20.31 (same defaults as the 9.18
    /// of the Alpine image the Bash version ran in) with a UDP listener:
    /// `dig @127.0.0.1 -p PORT [+subnet=...] radardetrenes.com A|AAAA`.
    /// Only the ID (2 bytes) and the random client cookie (last 8) differ.
    #[test]
    fn query_bytes_match_dig_defaults() {
        fn hex(s: &str) -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                .collect()
        }
        let cases: [(Option<&str>, u16, &str); 4] = [
            (None, TYPE_A, "f873012000010000000000010d726164617264657472656e657303636f6d000001000100002904d000000000000c000a00080ac0e6820e87c490"),
            (None, TYPE_AAAA, "359d012000010000000000010d726164617264657472656e657303636f6d00001c000100002904d000000000000c000a000809fd8d26190d0c80"),
            (Some("80.58.0.0"), TYPE_A, "b52b012000010000000000010d726164617264657472656e657303636f6d000001000100002904d00000000000160008000600011000503a000a00080df16a7f61e12558"),
            (Some("37.29.0.0"), TYPE_AAAA, "4cc8012000010000000000010d726164617264657472656e657303636f6d00001c000100002904d00000000000160008000600011000251d000a00089b35eda0ad7ebaa0"),
        ];
        for (net, qtype, dig) in cases {
            let dig = hex(dig);
            let ecs = net.map(|n| (n.parse().unwrap(), 16));
            let ours = encode_query(0, "radardetrenes.com", qtype, ecs).unwrap();
            assert_eq!(ours.len(), dig.len(), "{net:?} {qtype}");
            assert_eq!(
                &ours[2..ours.len() - 8],
                &dig[2..dig.len() - 8],
                "{net:?} {qtype}"
            );
        }
        // The cookie changes between queries
        let a = encode_query(0, "radardetrenes.com", TYPE_A, None).unwrap();
        let b = encode_query(0, "radardetrenes.com", TYPE_A, None).unwrap();
        assert_ne!(&a[a.len() - 8..], &b[b.len() - 8..]);
    }

    /// Server that answers every query from a new source port it records,
    /// dropping the first datagram of each (id) when `drop_first`.
    fn recording_server(
        drop_first: bool,
        stop: Arc<AtomicBool>,
    ) -> (SocketAddr, Arc<std::sync::Mutex<Vec<SocketAddr>>>) {
        let u = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = u.local_addr().unwrap();
        u.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let s2 = seen.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let mut dropped = std::collections::HashSet::new();
            while !stop.load(Ordering::SeqCst) {
                if let Ok((n, from)) = u.recv_from(&mut buf) {
                    s2.lock().unwrap().push(from);
                    // Key by the question name (ID and cookie change on a resend)
                    let qend = 12 + buf[12..n].iter().position(|&b| b == 0).unwrap_or(0);
                    let name = buf[12..qend].to_vec();
                    if drop_first && dropped.insert(name) {
                        continue;
                    }
                    let _ = u.send_to(&reply(&buf[..n], false, Some([104, 16, 1, 2])), from);
                }
            }
        });
        (addr, seen)
    }

    #[test]
    fn every_query_uses_its_own_source_port() {
        let stop = Arc::new(AtomicBool::new(false));
        let (addr, seen) = recording_server(false, stop.clone());
        let out = Resolver::new(Some(addr)).resolve(
            &queries(20),
            Instant::now() + Duration::from_secs(3),
            &|| false,
        );
        stop.store(true, Ordering::SeqCst);
        assert!(out.iter().all(|a| a == &["104.16.1.2".to_string()]));
        let ports: std::collections::HashSet<u16> =
            seen.lock().unwrap().iter().map(|a| a.port()).collect();
        assert_eq!(
            ports.len(),
            20,
            "one flow per query, like one dig process per query"
        );
    }

    #[test]
    fn a_lost_datagram_is_sent_again() {
        let stop = Arc::new(AtomicBool::new(false));
        let (addr, _) = recording_server(true, stop.clone());
        let t = Instant::now();
        let out = Resolver::new(Some(addr)).resolve(
            &queries(4),
            Instant::now() + Duration::from_secs(6),
            &|| false,
        );
        stop.store(true, Ordering::SeqCst);
        assert!(
            out.iter().all(|a| a == &["104.16.1.2".to_string()]),
            "{out:?}"
        );
        assert!(t.elapsed() < Duration::from_millis(4500));
    }

    #[test]
    fn resends_keep_an_explicit_target() {
        // A (explicit resolver, e.g. @9.9.9.9) drops the first datagram of
        // every question; B is the system resolver and must never be asked
        let stop = Arc::new(AtomicBool::new(false));
        let (a, seen_a) = recording_server(true, stop.clone());
        let (b, seen_b) = recording_server(false, stop.clone());
        let r = Resolver::with_servers(vec![b], a.port());
        let explicit: Vec<Query> = (0..3)
            .map(|i| Query {
                server: Server::Ip(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                name: format!("h{i}.example.test"),
                qtype: TYPE_A,
                ecs: if i == 0 {
                    Some(("80.58.0.0".parse().unwrap(), 16))
                } else {
                    None
                },
            })
            .collect();
        // Plus the same questions repeated, as DNS_QUERY_ROUNDS does
        let mut queries = explicit.clone();
        queries.extend(explicit.iter().cloned());
        let out = r.resolve(&queries, Instant::now() + Duration::from_secs(6), &|| false);
        stop.store(true, Ordering::SeqCst);
        assert!(
            out.iter().all(|x| x == &["104.16.1.2".to_string()]),
            "{out:?}"
        );
        assert!(
            seen_b.lock().unwrap().is_empty(),
            "the system resolver got an explicit query"
        );
        assert_eq!(
            seen_a.lock().unwrap().len(),
            9,
            "6 first tries, 3 of them dropped and resent to A"
        );
    }

    #[test]
    fn system_queries_move_to_the_next_nameserver() {
        let stop = Arc::new(AtomicBool::new(false));
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (b, seen_b) = recording_server(false, stop.clone());
        let r = Resolver::with_servers(vec![silent.local_addr().unwrap(), b], 53);
        let out = r.resolve(
            &queries(2),
            Instant::now() + Duration::from_secs(6),
            &|| false,
        );
        stop.store(true, Ordering::SeqCst);
        assert!(
            out.iter().all(|x| x == &["104.16.1.2".to_string()]),
            "{out:?}"
        );
        assert_eq!(seen_b.lock().unwrap().len(), 2);
    }

    /// Answers every query after `delay`, concurrently (one thread per query).
    fn slow_server(delay: Duration, stop: Arc<AtomicBool>) -> SocketAddr {
        let u = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let addr = u.local_addr().unwrap();
        u.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            while !stop.load(Ordering::SeqCst) {
                if let Ok((n, from)) = u.recv_from(&mut buf) {
                    let q = buf[..n].to_vec();
                    let u2 = u.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(delay);
                        let _ = u2.send_to(&reply(&q, false, Some([104, 16, 1, 2])), from);
                    });
                }
            }
        });
        addr
    }

    #[test]
    fn rounds_send_every_query_again_with_time_left() {
        let stop = Arc::new(AtomicBool::new(false));
        let (addr, seen) = recording_server(false, stop.clone());
        let out = Resolver::new(Some(addr)).resolve_rounds(
            &queries(4),
            3,
            Instant::now() + Duration::from_secs(3),
            &|| false,
        );
        stop.store(true, Ordering::SeqCst);
        assert!(out.iter().all(|a| a == &["104.16.1.2".to_string()]));
        assert_eq!(seen.lock().unwrap().len(), 12, "4 queries x 3 rounds");
    }

    #[test]
    fn repeats_never_starve_a_first_pass() {
        // 3 domains x 18 lookups against a resolver that takes 300 ms per
        // answer, 8 in flight: one pass fits the 3 s budget, three
        // interleaved passes do not reach the last domain
        let stop = Arc::new(AtomicBool::new(false));
        let addr = slow_server(Duration::from_millis(300), stop.clone());
        let r = Resolver::new(Some(addr));
        let base: Vec<Query> = (0..3)
            .flat_map(|d| {
                (0..18).map(move |k| Query {
                    server: Server::System,
                    name: format!("q{k}.d{d}.example.test"),
                    qtype: TYPE_A,
                    ecs: None,
                })
            })
            .collect();
        let budget = Duration::from_secs(3);
        let one = r.resolve_rounds(&base, 1, Instant::now() + budget, &|| false);
        let three = r.resolve_rounds(&base, 3, Instant::now() + budget, &|| false);
        stop.store(true, Ordering::SeqCst);
        assert!(
            one.iter().all(|a| !a.is_empty()),
            "rounds=1 answers everything"
        );
        for (k, (a1, a3)) in one.iter().zip(&three).enumerate() {
            assert!(
                a1.iter().all(|ip| a3.contains(ip)),
                "query {k}: rounds=3 lost answers of rounds=1"
            );
        }
    }

    #[test]
    fn resolv_conf() {
        let s = parse_resolv_conf(
            "# x\nsearch lan\nnameserver 127.0.0.11\nnameserver ::1\noptions ndots:0\n",
        );
        assert_eq!(
            s,
            [
                "127.0.0.11:53".parse().unwrap(),
                "[::1]:53".parse().unwrap()
            ]
        );
    }
}
