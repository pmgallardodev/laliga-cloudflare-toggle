//! Minimal DNS stub resolver replacing `dig +short +time=2 +tries=1`.
//!
//! All queries of a batch go out at once over one UDP socket per address
//! family and the answers are collected until a single 2 s deadline, so a
//! domain's 18 lookups cost one round trip instead of 18 processes. Each
//! query carries EDNS(0) (UDP size 1232, like dig) and, when asked, an EDNS
//! Client Subnet option (`dig +subnet=a.b.c.d/nn`). A truncated answer is
//! retried over TCP. Only A/AAAA records of the answer section are returned:
//! the CNAME lines `dig +short` also printed were dropped by
//! `is_cloudflare_ip` anyway.
//!
//! The "system" resolver is the first nameserver of /etc/resolv.conf (dig's
//! default); if it does not answer, the next ones are tried in turn.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

pub const TYPE_A: u16 = 1;
pub const TYPE_AAAA: u16 = 28;
const TIMEOUT: Duration = Duration::from_secs(2);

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
        }
    }

    /// Resolve a batch; returns the A/AAAA answers of each query (as text,
    /// the way dig prints them), empty on any failure.
    pub fn resolve(&self, queries: &[Query]) -> Vec<Vec<String>> {
        let mut results = vec![Vec::new(); queries.len()];
        let mut pending: Vec<usize> = Vec::new();
        let mut targets: Vec<SocketAddr> = Vec::with_capacity(queries.len());
        for (i, q) in queries.iter().enumerate() {
            targets.push(self.target(q.server, 0));
            pending.push(i);
        }
        // Round 0 to every server; then system queries that got no answer
        // move on to the next nameserver.
        let mut round = 0;
        loop {
            let unanswered = self.round(queries, &pending, &targets, &mut results);
            round += 1;
            if self.override_server.is_some() {
                break;
            }
            pending = unanswered
                .into_iter()
                .filter(|&i| queries[i].server == Server::System && round < self.system.len())
                .collect();
            if pending.is_empty() {
                break;
            }
            for &i in &pending {
                targets[i] = self.target(Server::System, round);
            }
        }
        results
    }

    fn target(&self, server: Server, round: usize) -> SocketAddr {
        if let Some(s) = self.override_server {
            return s;
        }
        match server {
            Server::System => self.system[round.min(self.system.len() - 1)],
            Server::Ip(ip) => SocketAddr::new(ip, 53),
        }
    }

    /// Send the pending queries and wait for their answers. Returns the
    /// indices that got no response at all.
    fn round(
        &self,
        queries: &[Query],
        pending: &[usize],
        targets: &[SocketAddr],
        results: &mut [Vec<String>],
    ) -> Vec<usize> {
        let sock4 = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok();
        let sock6 = if pending.iter().any(|&i| targets[i].is_ipv6()) {
            UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()
        } else {
            None
        };
        let base = id_seed();
        // id -> query index
        let mut inflight: HashMap<u16, usize> = HashMap::new();
        let mut wires: HashMap<usize, Vec<u8>> = HashMap::new();
        for (n, &i) in pending.iter().enumerate() {
            let q = &queries[i];
            let id = base.wrapping_add(n as u16);
            let Some(wire) = encode_query(id, &q.name, q.qtype, q.ecs) else {
                continue;
            };
            let sock = if targets[i].is_ipv6() {
                sock6.as_ref()
            } else {
                sock4.as_ref()
            };
            if let Some(s) = sock {
                if s.send_to(&wire, targets[i]).is_ok() {
                    inflight.insert(id, i);
                    wires.insert(i, wire);
                }
            }
        }
        let mut no_answer: Vec<usize> = pending
            .iter()
            .copied()
            .filter(|i| !wires.contains_key(i))
            .collect();
        let deadline = Instant::now() + TIMEOUT;
        let mut truncated: Vec<usize> = Vec::new();
        let mut buf = [0u8; 4096];
        let socks: Vec<&UdpSocket> = [sock4.as_ref(), sock6.as_ref()]
            .into_iter()
            .flatten()
            .collect();
        while !inflight.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            // Poll both sockets with short slices of the remaining time
            let slice = (deadline - now).min(Duration::from_millis(if socks.len() > 1 {
                50
            } else {
                2000
            }));
            for s in &socks {
                let _ = s.set_read_timeout(Some(slice.max(Duration::from_millis(1))));
                let Ok((n, from)) = s.recv_from(&mut buf) else {
                    continue;
                };
                let Some(id) = buf.get(..2).map(|b| u16::from_be_bytes([b[0], b[1]])) else {
                    continue;
                };
                let Some(&i) = inflight.get(&id) else {
                    continue;
                };
                if from != targets[i]
                    && !(from.ip().is_loopback()
                        && targets[i].ip().is_loopback()
                        && from.port() == targets[i].port())
                {
                    continue;
                }
                let q = &queries[i];
                match decode_response(&buf[..n], id, &q.name, q.qtype) {
                    Some(Decoded::Answers(a)) => {
                        results[i] = a;
                        inflight.remove(&id);
                    }
                    Some(Decoded::Truncated) => {
                        truncated.push(i);
                        inflight.remove(&id);
                    }
                    None => {}
                }
            }
        }
        no_answer.extend(inflight.values().copied());
        for i in truncated {
            let q = &queries[i];
            if let Some(a) = tcp_query(targets[i], &wires[&i], &q.name, q.qtype) {
                results[i] = a;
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

pub fn encode_query(
    id: u16,
    name: &str,
    qtype: u16,
    ecs: Option<(Ipv4Addr, u8)>,
) -> Option<Vec<u8>> {
    let mut w = Vec::with_capacity(64);
    w.extend_from_slice(&id.to_be_bytes());
    w.extend_from_slice(&[0x01, 0x00]); // RD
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
                                  // OPT pseudo-record
    w.push(0);
    w.extend_from_slice(&41u16.to_be_bytes());
    w.extend_from_slice(&1232u16.to_be_bytes());
    w.extend_from_slice(&[0, 0, 0, 0]);
    match ecs {
        Some((net, prefix)) => {
            let nbytes = usize::from(prefix).div_ceil(8).min(4);
            let mut addr = net.octets();
            if prefix < 32 {
                let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
                addr = (u32::from(net) & mask).to_be_bytes();
            }
            let opt_len = 4 + nbytes;
            w.extend_from_slice(&((4 + opt_len) as u16).to_be_bytes()); // RDLEN
            w.extend_from_slice(&8u16.to_be_bytes()); // ECS
            w.extend_from_slice(&(opt_len as u16).to_be_bytes());
            w.extend_from_slice(&1u16.to_be_bytes()); // family IPv4
            w.push(prefix);
            w.push(0); // scope
            w.extend_from_slice(&addr[..nbytes]);
        }
        None => w.extend_from_slice(&[0, 0]),
    }
    Some(w)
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

fn tcp_query(server: SocketAddr, wire: &[u8], name: &str, qtype: u16) -> Option<Vec<String>> {
    let mut s = TcpStream::connect_timeout(&server, TIMEOUT).ok()?;
    s.set_read_timeout(Some(TIMEOUT)).ok()?;
    s.set_write_timeout(Some(TIMEOUT)).ok()?;
    let mut msg = (wire.len() as u16).to_be_bytes().to_vec();
    msg.extend_from_slice(wire);
    s.write_all(&msg).ok()?;
    let mut len = [0u8; 2];
    s.read_exact(&mut len).ok()?;
    let mut buf = vec![0u8; usize::from(u16::from_be_bytes(len))];
    s.read_exact(&mut buf).ok()?;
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
    fn query_wire_with_ecs() {
        let w = encode_query(
            0x1234,
            "Example.test.",
            TYPE_A,
            Some(("80.58.0.0".parse().unwrap(), 16)),
        )
        .unwrap();
        // header + "example.test" question + OPT with ECS family 1, /16, 2 address bytes
        assert_eq!(&w[..4], &[0x12, 0x34, 0x01, 0x00]);
        // OPT: type 41, UDP 1232, RDLEN 10, ECS code 8 len 6, family 1, /16, scope 0, 80.58
        let opt = &w[w.len() - 21..];
        assert_eq!(
            opt,
            &[0, 0, 41, 4, 208, 0, 0, 0, 0, 0, 10, 0, 8, 0, 6, 0, 1, 16, 0, 80, 58][..]
        );
        assert!(encode_query(1, "a..b", TYPE_A, None).is_none());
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
