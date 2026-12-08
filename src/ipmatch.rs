//! Pure helpers ported from `lib/ip-match.sh`: IP parsing, Cloudflare range
//! membership, neighbour-block matching against the hayahora feed, text
//! helpers for Telegram, numeric and date parsing, and DNS name canonical form.
//! No I/O here; every function has a 1:1 unit test port in this file.

/// Published Cloudflare ranges (https://www.cloudflare.com/ips/) as text; the
/// tests check them against the numeric tables used at run time.
#[cfg(test)]
pub const CF_IPV4_RANGES: [&str; 15] = [
    "173.245.48.0/20",
    "103.21.244.0/22",
    "103.22.200.0/22",
    "103.31.4.0/22",
    "141.101.64.0/18",
    "108.162.192.0/18",
    "190.93.240.0/20",
    "188.114.96.0/20",
    "197.234.240.0/22",
    "198.41.128.0/17",
    "162.158.0.0/15",
    "104.16.0.0/13",
    "104.24.0.0/14",
    "172.64.0.0/13",
    "131.0.72.0/22",
];
#[cfg(test)]
pub const CF_IPV6_RANGES: [&str; 7] = [
    "2400:cb00::/32",
    "2606:4700::/32",
    "2803:f800::/32",
    "2405:b500::/32",
    "2405:8100::/32",
    "2a06:98c0::/29",
    "2c0f:f248::/32",
];

// The ranges as (network, prefix length); built at compile time from the
// literal tables above so a typo there fails the unit tests, not production.
const CF_V4: [(u32, u32); 15] = [
    (ip4(173, 245, 48, 0), 20),
    (ip4(103, 21, 244, 0), 22),
    (ip4(103, 22, 200, 0), 22),
    (ip4(103, 31, 4, 0), 22),
    (ip4(141, 101, 64, 0), 18),
    (ip4(108, 162, 192, 0), 18),
    (ip4(190, 93, 240, 0), 20),
    (ip4(188, 114, 96, 0), 20),
    (ip4(197, 234, 240, 0), 22),
    (ip4(198, 41, 128, 0), 17),
    (ip4(162, 158, 0, 0), 15),
    (ip4(104, 16, 0, 0), 13),
    (ip4(104, 24, 0, 0), 14),
    (ip4(172, 64, 0, 0), 13),
    (ip4(131, 0, 72, 0), 22),
];
const CF_V6: [([u16; 8], u32); 7] = [
    ([0x2400, 0xcb00, 0, 0, 0, 0, 0, 0], 32),
    ([0x2606, 0x4700, 0, 0, 0, 0, 0, 0], 32),
    ([0x2803, 0xf800, 0, 0, 0, 0, 0, 0], 32),
    ([0x2405, 0xb500, 0, 0, 0, 0, 0, 0], 32),
    ([0x2405, 0x8100, 0, 0, 0, 0, 0, 0], 32),
    ([0x2a06, 0x98c0, 0, 0, 0, 0, 0, 0], 29),
    ([0x2c0f, 0xf248, 0, 0, 0, 0, 0, 0], 32),
];

const fn ip4(a: u32, b: u32, c: u32, d: u32) -> u32 {
    (a << 24) | (b << 16) | (c << 8) | d
}

/// Strict dotted quad: four 1-3 digit octets, no leading zeros, <= 255.
pub fn ipv4_parse(s: &str) -> Option<u32> {
    let mut parts = s.split('.');
    let mut value: u32 = 0;
    for _ in 0..4 {
        let o = parts.next()?;
        if o.is_empty() || o.len() > 3 || !o.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if o.len() > 1 && o.starts_with('0') {
            return None;
        }
        let n: u32 = o.parse().ok()?;
        if n > 255 {
            return None;
        }
        value = (value << 8) | n;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(value)
}

/// IPv6 with at most one "::", any case and an optional zone (%eth0).
/// No embedded IPv4, like the Bash version.
pub fn ipv6_parse(s: &str) -> Option<[u16; 8]> {
    let ip = match s.find('%') {
        Some(i) => &s[..i],
        None => s,
    };
    if ip.is_empty() || !ip.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
        return None;
    }
    let (head, tail, compressed) = match ip.find("::") {
        Some(i) => {
            let tail = &ip[i + 2..];
            if tail.contains("::") {
                return None;
            }
            (&ip[..i], tail, true)
        }
        None => (ip, "", false),
    };
    if head.starts_with(':') || head.ends_with(':') || tail.starts_with(':') || tail.ends_with(':')
    {
        return None;
    }
    let h: Vec<&str> = if head.is_empty() {
        Vec::new()
    } else {
        head.split(':').collect()
    };
    let t: Vec<&str> = if tail.is_empty() {
        Vec::new()
    } else {
        tail.split(':').collect()
    };
    let fill = if compressed {
        let n = 8i32 - h.len() as i32 - t.len() as i32;
        if n < 1 {
            return None;
        }
        n as usize
    } else {
        if h.len() != 8 {
            return None;
        }
        0
    };
    let mut out = [0u16; 8];
    let mut i = 0;
    let group = |g: &str| -> Option<u16> {
        if g.is_empty() || g.len() > 4 {
            return None;
        }
        u16::from_str_radix(g, 16).ok()
    };
    for g in &h {
        out[i] = group(g)?;
        i += 1;
    }
    i += fill;
    for g in &t {
        out[i] = group(g)?;
        i += 1;
    }
    Some(out)
}

#[cfg(test)]
thread_local! {
    pub static CF_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Exact numeric membership in the published Cloudflare ranges. A name (a
/// CNAME line from DNS) is never an IP.
pub fn is_cloudflare_ip(ip: &str) -> bool {
    #[cfg(test)]
    CF_CHECKS.with(|c| c.set(c.get() + 1));
    if ip.contains(':') {
        let Some(g) = ipv6_parse(ip) else {
            return false;
        };
        return CF_V6.iter().any(|(net, len)| {
            for (i, (a, b)) in g.iter().zip(net.iter()).enumerate() {
                let bits = *len as i32 - 16 * i as i32;
                if bits <= 0 {
                    break;
                }
                let shift = 16 - bits.min(16) as u32;
                if (u32::from(*a) >> shift) != (u32::from(*b) >> shift) {
                    return false;
                }
            }
            true
        });
    }
    let Some(x) = ipv4_parse(ip) else {
        return false;
    };
    CF_V4.iter().any(|(net, len)| {
        let shift = 32 - len;
        (x >> shift) == (net >> shift)
    })
}

/// Normalised /48 prefix of an IPv6 (first three groups, lowercase, no
/// leading zeros).
pub fn ipv6_prefix48(ip: &str) -> Option<String> {
    let g = ipv6_parse(ip)?;
    Some(format!("{:x}:{:x}:{:x}", g[0], g[1], g[2]))
}

/// Neighbour block key: /24 for IPv4 ("a.b.c", no validation, like
/// `${ip%.*}`), /48 for IPv6.
pub fn ip_block_key(ip: &str) -> Option<String> {
    if ip.contains(':') {
        ipv6_prefix48(ip)
    } else {
        Some(match ip.rfind('.') {
            Some(i) => ip[..i].to_string(),
            None => ip.to_string(),
        })
    }
}

/// Lowercase only the hex letters A-F (what `_lower_hex` does).
fn lower_hex(s: &str) -> String {
    s.chars()
        .map(|c| {
            if ('A'..='F').contains(&c) {
                c.to_ascii_lowercase()
            } else {
                c
            }
        })
        .collect()
}

/// Match rule of a blocked IP against our candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    Exact,
    Same24,
    Same48,
}

impl Rule {
    pub fn as_str(self) -> &'static str {
        match self {
            Rule::Exact => "exact",
            Rule::Same24 => "same24",
            Rule::Same48 => "same48",
        }
    }
}

/// Candidates prepared once per domain: lowercase form and block key (empty
/// when the candidate is not a Cloudflare IP and so admits no neighbours).
pub struct Prepared {
    cands: Vec<(String, String, String, bool)>, // (original, lower, key, is_v6)
}

impl Prepared {
    pub fn new<S: AsRef<str>>(cands: &[S]) -> Self {
        let cands = cands
            .iter()
            .map(|c| {
                let c = c.as_ref();
                let key = if is_cloudflare_ip(c) {
                    ip_block_key(c).unwrap_or_default()
                } else {
                    String::new()
                };
                (c.to_string(), lower_hex(c), key, c.contains(':'))
            })
            .collect();
        Prepared { cands }
    }

    /// Exact match first; otherwise the same /24 (v4) or /48 (v6) as a
    /// candidate, and then only if the blocked IP is itself Cloudflare's.
    pub fn matches(&self, blocked: &str) -> Option<(Rule, &str)> {
        if blocked.is_empty() {
            return None;
        }
        let low = lower_hex(blocked);
        if let Some(c) = self.cands.iter().find(|c| c.1 == low) {
            return Some((Rule::Exact, &c.0));
        }
        let key = ip_block_key(blocked)?;
        let v6 = blocked.contains(':');
        for c in &self.cands {
            if c.3 != v6 {
                continue;
            }
            if !c.2.is_empty() && c.2 == key {
                if !is_cloudflare_ip(blocked) {
                    return None;
                }
                return Some((if v6 { Rule::Same48 } else { Rule::Same24 }, &c.0));
            }
        }
        None
    }
}

/// One feed entry that blocks one of our candidates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockMatch {
    pub isp: String,
    pub ip: String,
    pub rule: Rule,
    pub cand: String,
}

/// `match_blocked_ip`: "<rule> <candidate>" or None.
#[cfg(test)]
pub fn match_blocked_ip(blocked: &str, cands: &[&str]) -> Option<String> {
    let p = Prepared::new(cands);
    p.matches(blocked)
        .map(|(r, c)| format!("{} {}", r.as_str(), c))
}

/// `find_blocks`: every active feed entry (ip, isp) that blocks a candidate.
pub fn find_blocks<'a, I>(cands: &[String], active: I) -> Vec<BlockMatch>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let cands: Vec<&str> = cands
        .iter()
        .map(String::as_str)
        .filter(|c| !c.is_empty())
        .collect();
    if cands.is_empty() {
        return Vec::new();
    }
    let p = Prepared::new(&cands);
    let mut out = Vec::new();
    for (ip, isp) in active {
        if ip.is_empty() {
            continue;
        }
        if let Some((rule, cand)) = p.matches(ip) {
            out.push(BlockMatch {
                isp: isp.to_string(),
                ip: ip.to_string(),
                rule,
                cand: cand.to_string(),
            });
        }
    }
    out
}

/// Escape for Telegram parse_mode=HTML. `&` first so nothing is re-escaped.
pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// JSON body for Telegram sendMessage (fields in jq's order).
pub fn telegram_payload(chat_id: &str, text: &str) -> String {
    let mut m = serde_json::Map::new();
    m.insert("chat_id".into(), chat_id.into());
    m.insert("text".into(), text.into());
    m.insert("parse_mode".into(), "HTML".into());
    serde_json::Value::Object(m).to_string()
}

pub const TRUNCATE_SUFFIX: &str = "\n… (truncado)";

/// Cut to `max` characters (Unicode scalar values, like jq), appending
/// "\n… (truncado)" within the limit when it does not fit.
pub fn truncate_text(s: &str, max: usize) -> String {
    let len = s.chars().count();
    if len <= max {
        return s.to_string();
    }
    let suffix_len = TRUNCATE_SUFFIX.chars().count();
    if suffix_len >= max {
        return s.chars().take(max).collect();
    }
    let mut out: String = s.chars().take(max - suffix_len).collect();
    out.push_str(TRUNCATE_SUFFIX);
    out
}

/// `$(...)` strips trailing newlines; the Telegram parts go through two of them.
pub fn strip_trailing_newlines(s: &str) -> &str {
    s.trim_end_matches('\n')
}

/// `$(html_escape "$(truncate_text "$s" max)")` exactly as the Bash messages
/// compose it: truncate the raw text, drop trailing newlines, escape, drop
/// trailing newlines again.
pub fn tg_part(s: &str, max: usize) -> String {
    let cut = truncate_text(s, max);
    let esc = html_escape(strip_trailing_newlines(&cut));
    strip_trailing_newlines(&esc).to_string()
}

/// Reason for one domain: "N coincidencias: ISP ip (rule), ... +M mas".
pub fn summarize_matches(max: usize, matches: &[BlockMatch]) -> String {
    let total = matches.iter().filter(|m| !m.ip.is_empty()).count();
    if total == 0 {
        return String::new();
    }
    let shown: Vec<String> = matches
        .iter()
        .filter(|m| !m.ip.is_empty())
        .take(max)
        .map(|m| format!("{} {} ({})", m.isp, m.ip, m.rule.as_str()))
        .collect();
    let mut out = if total == 1 {
        "1 coincidencia:".to_string()
    } else {
        format!("{total} coincidencias:")
    };
    if !shown.is_empty() {
        out.push(' ');
        out.push_str(&shown.join(", "));
    }
    if total > max {
        out.push_str(&format!(" +{} mas", total - max));
    }
    out
}

/// Hysteresis: true when the domain has been clear for at least
/// `min_seconds` (always with 0). No valid mark means "just cleared".
pub fn restore_due(clear_since: Option<i64>, now: i64, min_seconds: i64) -> bool {
    if min_seconds <= 0 {
        return true;
    }
    match clear_since {
        Some(c) => now - c >= min_seconds,
        None => false,
    }
}

/// Unsigned base-10 integer with bounds ("08" is 8). At most 15 significant
/// digits. Returns the normalised value.
pub fn parse_uint(v: &str, min: u64, max: u64) -> Option<u64> {
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let trimmed = v.trim_start_matches('0');
    let digits = if trimmed.is_empty() { "0" } else { trimmed };
    if digits.len() > 15 {
        return None;
    }
    let n: u64 = digits.parse().ok()?;
    (n >= min && n <= max).then_some(n)
}

/// ISO 8601 to epoch without `date` (always UTC unless an offset is given).
pub fn iso_to_epoch(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let part = b.get(r)?;
        if !part.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(part).ok()?.parse().ok()
    };
    if b.len() < 19
        || b[4] != b'-'
        || b[7] != b'-'
        || !(b[10] == b'T' || b[10] == b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mi, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut rest = &s[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let n = frac.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 {
            return None;
        }
        rest = &frac[n..];
    }
    let offset = match rest {
        "" | "Z" => 0,
        z => {
            let sign = match z.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let body = &z[1..];
            let digits: String = match body.len() {
                5 if body.as_bytes()[2] == b':' => format!("{}{}", &body[..2], &body[3..]),
                4 => body.to_string(),
                _ => return None,
            };
            if !digits.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let oh: i64 = digits[..2].parse().ok()?;
            let om: i64 = digits[2..].parse().ok()?;
            sign * (oh * 3600 + om * 60)
        }
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mi > 59 || ss > 60 {
        return None;
    }
    // days_from_civil (H. Hinnant); Bash integer division truncates toward
    // zero, which for years >= 0 is the same as Rust's.
    let yy = if m <= 2 { y - 1 } else { y };
    let era = yy / 400;
    let yoe = yy - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146097 + doe - 719468) * 86400 + hh * 3600 + mi * 60 + ss - offset)
}

/// Epoch of a stored disabled_at: numeric (current) or ISO 8601 (legacy).
pub fn epoch_of(s: &str) -> Option<i64> {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        parse_uint(s, 0, 9_999_999_999).map(|n| n as i64)
    } else {
        iso_to_epoch(s)
    }
}

/// Canonical DNS name: ASCII lowercase, trimmed, no trailing dots.
pub fn canon_name(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let trimmed = lower.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\u{0b}');
    trimmed.trim_end_matches('.').to_string()
}

/// Is `name` the domain itself or one of its subdomains (canonical inputs)?
pub fn in_scope(name: &str, domain: &str) -> bool {
    name == domain
        || (name.len() > domain.len()
            && name.ends_with(domain)
            && name.as_bytes()[name.len() - domain.len() - 1] == b'.')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(blocked: &str, cands: &[&str]) -> String {
        match_blocked_ip(blocked, cands).unwrap_or_else(|| "NOMATCH".into())
    }
    fn cf(ip: &str) -> &'static str {
        if is_cloudflare_ip(ip) {
            "si"
        } else {
            "no"
        }
    }

    // --- Real case 1-nov-2026 ---
    #[test]
    fn match_rules_ipv4() {
        assert_eq!(
            m("188.114.96.5", &["188.114.96.2", "188.114.96.5"]),
            "exact 188.114.96.5"
        );
        assert_eq!(
            m(
                "188.114.97.5",
                &["188.114.96.2", "188.114.97.2", "188.114.97.3"]
            ),
            "same24 188.114.97.2"
        );
        assert_eq!(
            m("188.114.97.5", &["188.114.97.2", "188.114.97.5"]),
            "exact 188.114.97.5"
        );
        assert_eq!(
            m("188.114.98.5", &["188.114.96.2", "188.114.97.2"]),
            "NOMATCH"
        );
        assert_eq!(m("203.0.113.9", &["203.0.113.10"]), "NOMATCH");
        assert_eq!(m("188.114.96.5", &[]), "NOMATCH");
    }

    #[test]
    fn match_rules_ipv6() {
        assert_eq!(
            m("2606:4700:3030::6815:1", &["2606:4700:3030::6815:1"]),
            "exact 2606:4700:3030::6815:1"
        );
        assert_eq!(
            m("2606:4700:3030::ac43:1", &["2606:4700:3030::AC43:1"]),
            "exact 2606:4700:3030::AC43:1"
        );
        assert_eq!(
            m("2606:4700:3030::ac43:2b1", &["2606:4700:3030::6815:1"]),
            "same48 2606:4700:3030::6815:1"
        );
        assert_eq!(
            m("2606:4700:10::1", &["2606:4700:0010::6814:183a"]),
            "same48 2606:4700:0010::6814:183a"
        );
        assert_eq!(
            m("2606:4700:3031::1", &["2606:4700:3030::6815:1"]),
            "NOMATCH"
        );
        assert_eq!(m("188.114.96.5", &["2606:4700:3030::6815:1"]), "NOMATCH");
    }

    #[test]
    fn prefix_helpers() {
        assert_eq!(ipv6_prefix48("2606:4700::1").unwrap(), "2606:4700:0");
        assert_eq!(
            ipv6_prefix48("2A06:98C1:3120:0:0:0:0:5").unwrap(),
            "2a06:98c1:3120"
        );
        assert_eq!(ip_block_key("188.114.96.5").unwrap(), "188.114.96");
        assert_eq!(cf("foo.cdn.cloudflare.net."), "no");
    }

    fn int2ip(n: i64) -> String {
        format!(
            "{}.{}.{}.{}",
            (n >> 24) & 255,
            (n >> 16) & 255,
            (n >> 8) & 255,
            n & 255
        )
    }

    #[test]
    fn cf4_boundaries() {
        let adjacent = ["104.24.0.0", "104.23.255.255"];
        for range in CF_IPV4_RANGES {
            let (net, len) = range.split_once('/').unwrap();
            let first = i64::from(ipv4_parse(net).unwrap());
            let len: u32 = len.parse().unwrap();
            let last = first + (1i64 << (32 - len)) - 1;
            assert_eq!(cf(&int2ip(first)), "si", "cf4 {range} primera");
            assert_eq!(cf(&int2ip(last)), "si", "cf4 {range} ultima");
            for out in [int2ip(first - 1), int2ip(last + 1)] {
                let expected = if adjacent.contains(&out.as_str()) {
                    "si"
                } else {
                    "no"
                };
                assert_eq!(cf(&out), expected, "cf4 {range} justo fuera ({out})");
            }
        }
        assert_eq!(CF_IPV4_RANGES.len(), 15);
        // The compiled table matches the published text table
        for (i, range) in CF_IPV4_RANGES.iter().enumerate() {
            let (net, len) = range.split_once('/').unwrap();
            assert_eq!((ipv4_parse(net).unwrap(), len.parse().unwrap()), CF_V4[i]);
        }
        assert_eq!(cf("108.162.1.2"), "no");
        assert_eq!(cf("131.0.76.1"), "no");
        assert_eq!(cf("104.16.0.256"), "no");
        assert_eq!(cf("104.016.0.1"), "no");
        assert_eq!(cf("104.16.0"), "no");
    }

    #[test]
    fn cf6_boundaries() {
        let f6 = "ffff:ffff:ffff:ffff:ffff:ffff";
        let cases = [
            (
                "2400:cb00::/32",
                "2400:cb00::",
                format!("2400:cb00:{f6}"),
                format!("2400:caff:{f6}"),
                "2400:cb01::",
            ),
            (
                "2606:4700::/32",
                "2606:4700::",
                format!("2606:4700:{f6}"),
                format!("2606:46ff:{f6}"),
                "2606:4701::",
            ),
            (
                "2803:f800::/32",
                "2803:f800::",
                format!("2803:f800:{f6}"),
                format!("2803:f7ff:{f6}"),
                "2803:f801::",
            ),
            (
                "2405:b500::/32",
                "2405:b500::",
                format!("2405:b500:{f6}"),
                format!("2405:b4ff:{f6}"),
                "2405:b501::",
            ),
            (
                "2405:8100::/32",
                "2405:8100::",
                format!("2405:8100:{f6}"),
                format!("2405:80ff:{f6}"),
                "2405:8101::",
            ),
            (
                "2a06:98c0::/29",
                "2a06:98c0::",
                format!("2a06:98c7:{f6}"),
                format!("2a06:98bf:{f6}"),
                "2a06:98c8::",
            ),
            (
                "2c0f:f248::/32",
                "2c0f:f248::",
                format!("2c0f:f248:{f6}"),
                format!("2c0f:f247:{f6}"),
                "2c0f:f249::",
            ),
        ];
        for (range, first, last, below, above) in &cases {
            assert!(
                CF_IPV6_RANGES.contains(range),
                "cf6 {range} esta en CF_IPV6_RANGES"
            );
            assert_eq!(cf(first), "si", "cf6 {range} primera");
            assert_eq!(cf(last), "si", "cf6 {range} ultima");
            assert_eq!(cf(below), "no", "cf6 {range} justo antes");
            assert_eq!(cf(above), "no", "cf6 {range} justo despues");
        }
        assert_eq!(CF_IPV6_RANGES.len(), 7);
        for (i, range) in CF_IPV6_RANGES.iter().enumerate() {
            let (net, len) = range.split_once('/').unwrap();
            assert_eq!((ipv6_parse(net).unwrap(), len.parse().unwrap()), CF_V6[i]);
        }
        assert_eq!(cf("2a06:98cf::1"), "no");
        assert_eq!(cf("2606:4700:3030::AC43:1"), "si");
        assert_eq!(cf("2606:4700::1::2"), "no");
        assert_eq!(cf("2606:4700:gggg::1"), "no");
        assert_eq!(cf("2606:4700:0:0:0:0:0:0:1"), "no");
        assert_eq!(cf("2606:4700:0:0:0:0:1"), "no");
        assert_eq!(cf("2606:4700::1:"), "no");
    }

    fn fixture_active() -> Vec<(String, String)> {
        let fixture = r#"{"data":[
 {"ip":"188.114.96.5","isp":"DIGI","stateChanges":[{"state":false},{"state":true}]},
 {"ip":"188.114.97.5","isp":"Movistar","stateChanges":[{"state":true}]},
 {"ip":"188.114.97.5","isp":"Orange","stateChanges":[{"state":true},{"state":false}]},
 {"ip":"104.16.1.1","isp":"Vodafone","stateChanges":[{"state":true}]},
 {"ip":"2606:4700:3030::1","isp":"Masmovil","stateChanges":[{"state":true}]},
 {"ip":"172.67.1.1","isp":"DIGI","stateChanges":[]}
]}"#;
        let feed = crate::feed::parse(fixture.as_bytes()).expect("valid fixture");
        feed.active
            .iter()
            .map(|e| (e.ip.clone(), e.isp.clone()))
            .collect()
    }

    fn lines(ms: &[BlockMatch]) -> String {
        ms.iter()
            .map(|m| format!("{}\t{}\t{}\t{}", m.isp, m.ip, m.rule.as_str(), m.cand))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn fb(cands: &[&str], active: &[(String, String)]) -> Vec<BlockMatch> {
        let cands: Vec<String> = cands.iter().map(|s| s.to_string()).collect();
        find_blocks(&cands, active.iter().map(|(a, b)| (a.as_str(), b.as_str())))
    }

    #[test]
    fn find_blocks_fixture() {
        let active = fixture_active();
        let expected = "DIGI\t188.114.96.5\tsame24\t188.114.96.2\n\
                        Movistar\t188.114.97.5\tsame24\t188.114.97.2\n\
                        Masmovil\t2606:4700:3030::1\tsame48\t2606:4700:3030::6815:1";
        assert_eq!(
            lines(&fb(
                &["188.114.96.2", "188.114.97.2", "2606:4700:3030::6815:1"],
                &active
            )),
            expected
        );
        assert_eq!(lines(&fb(&["172.67.1.1"], &active)), "");
        let up = vec![("2606:4700:3030::6815:AB1".to_string(), "DIGI".to_string())];
        assert_eq!(
            lines(&fb(&["2606:4700:3030::6815:ab1"], &up)),
            "DIGI\t2606:4700:3030::6815:AB1\texact\t2606:4700:3030::6815:ab1"
        );
    }

    fn big_feed() -> Vec<(String, String)> {
        (0..2000)
            .map(|i: u32| match i % 4 {
                0 => (
                    format!("188.114.{}.{}", 96 + i % 2, i % 250),
                    "DIGI".to_string(),
                ),
                1 => (
                    format!("104.21.{}.{}", i % 200, i % 250),
                    "Movistar".to_string(),
                ),
                2 => (format!("2A06:98C1:3120::{i:x}"), "Orange".to_string()),
                _ => (
                    format!("2606:4700:{:x}::{i:x}", i % 64),
                    "Vodafone".to_string(),
                ),
            })
            .collect()
    }
    const BIG_CANDS: [&str; 12] = [
        "104.21.26.176",
        "172.67.138.59",
        "188.114.96.2",
        "188.114.96.3",
        "188.114.97.2",
        "188.114.97.3",
        "2606:4700:3036::ac43:8a3b",
        "2606:4700:3037::6815:1ab0",
        "2a06:98c1:3120::2",
        "2a06:98c1:3120::3",
        "2a06:98c1:3121::2",
        "2a06:98c1:3121::3",
    ];

    #[test]
    fn find_blocks_big_feed_fast_and_bounded() {
        let feed = big_feed();
        let start = std::time::Instant::now();
        CF_CHECKS.with(|c| c.set(0));
        let n = fb(&BIG_CANDS, &feed).len();
        let calls = CF_CHECKS.with(|c| c.get());
        assert_eq!(n, 1000, "2.000 entradas x 12 candidatas, coincidencias");
        assert!(start.elapsed().as_secs() < 15, "en menos de 15 s");
        // 12 while preparing + at most one per neighbour match
        assert!(
            calls <= 12 + n,
            "rango de Cloudflare solo en coincidencias de bloque ({calls})"
        );
    }

    #[test]
    fn html_escape_cases() {
        assert_eq!(
            html_escape("<b>DIGI</b> & Co"),
            "&lt;b&gt;DIGI&lt;/b&gt; &amp; Co"
        );
        assert_eq!(html_escape("&amp;"), "&amp;amp;");
        assert_eq!(
            html_escape("DIGI bloqueando 188.114.96.5 (same24)"),
            "DIGI bloqueando 188.114.96.5 (same24)"
        );
        assert_eq!(html_escape("a <x>\nb"), "a &lt;x&gt;\nb");
        let evil = r#"<a href="https://evil">x</a>"#;
        let active = vec![("188.114.96.5".to_string(), evil.to_string())];
        let isp = fb(&["188.114.96.2"], &active)[0].isp.clone();
        assert_eq!(
            html_escape(&isp),
            r#"&lt;a href="https://evil"&gt;x&lt;/a&gt;"#
        );
    }

    #[test]
    fn telegram_payload_cases() {
        let evil = "a & parse_mode=Markdown&chat_id=666 \"q\" \\ <b>\nlinea2";
        let payload = telegram_payload("-1001", evil);
        let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(sorted, ["chat_id", "parse_mode", "text"]);
        assert_eq!(v["text"], evil);
        assert_eq!(
            format!(
                "{} {}",
                v["chat_id"].as_str().unwrap(),
                v["parse_mode"].as_str().unwrap()
            ),
            "-1001 HTML"
        );
        assert!(!payload.contains('\n'), "una sola linea");
        // Same bytes as `jq -nc '{chat_id, text, parse_mode}'`
        assert_eq!(
            telegram_payload("1", "hola"),
            r#"{"chat_id":"1","text":"hola","parse_mode":"HTML"}"#
        );
    }

    #[test]
    fn truncate_text_cases() {
        assert_eq!(truncate_text("hola", 10), "hola");
        assert_eq!(truncate_text("0123456789", 10), "0123456789");
        assert_eq!(truncate_text("a\nb\n", 10), "a\nb\n");
        let long = "x".repeat(200);
        let cut = truncate_text(&long, 50);
        assert_eq!(cut.chars().count(), 50);
        assert!(cut.ends_with("(truncado)"));
        assert!(cut.starts_with("xxxx"));
        let multi = "→🙂ñ".repeat(100);
        let cut = truncate_text(&multi, 40);
        assert_eq!(cut.chars().count(), 40);
        assert!(std::str::from_utf8(cut.as_bytes()).is_ok());
        assert_eq!(truncate_text("→🙂ñ", 3), "→🙂ñ");
        // Suffix longer than the limit: plain cut
        assert_eq!(truncate_text("abcdefghijklmnop", 5), "abcde");
    }

    fn five() -> Vec<BlockMatch> {
        [
            ("DIGI", "188.114.96.5", Rule::Same24, "188.114.96.2"),
            ("Movistar", "188.114.97.5", Rule::Exact, "188.114.97.5"),
            ("Orange", "188.114.96.7", Rule::Same24, "188.114.96.2"),
            ("Vodafone", "188.114.96.8", Rule::Same24, "188.114.96.2"),
            ("Masmovil", "188.114.96.9", Rule::Same24, "188.114.96.2"),
        ]
        .iter()
        .map(|(isp, ip, rule, cand)| BlockMatch {
            isp: isp.to_string(),
            ip: ip.to_string(),
            rule: *rule,
            cand: cand.to_string(),
        })
        .collect()
    }

    #[test]
    fn summarize_matches_cases() {
        let f = five();
        assert_eq!(
            summarize_matches(3, &f),
            "5 coincidencias: DIGI 188.114.96.5 (same24), Movistar 188.114.97.5 (exact), Orange 188.114.96.7 (same24) +2 mas"
        );
        assert_eq!(
            summarize_matches(3, &f[..3]),
            "3 coincidencias: DIGI 188.114.96.5 (same24), Movistar 188.114.97.5 (exact), Orange 188.114.96.7 (same24)"
        );
        assert_eq!(
            summarize_matches(3, &f[..1]),
            "1 coincidencia: DIGI 188.114.96.5 (same24)"
        );
        assert_eq!(summarize_matches(3, &[]), "");
        let mut with_empty = vec![BlockMatch {
            isp: String::new(),
            ip: String::new(),
            rule: Rule::Exact,
            cand: String::new(),
        }];
        with_empty.push(f[0].clone());
        assert_eq!(
            summarize_matches(3, &with_empty),
            "1 coincidencia: DIGI 188.114.96.5 (same24)"
        );
        assert_eq!(summarize_matches(0, &f), "5 coincidencias: +5 mas");
    }

    #[test]
    fn restore_due_cases() {
        let due = |c: &str, now, min| {
            if restore_due(parse_uint(c, 0, 9_999_999_999).map(|n| n as i64), now, min) {
                "due"
            } else {
                "wait"
            }
        };
        assert_eq!(due("", 1000, 900), "wait");
        assert_eq!(due("", 1000, 0), "due");
        assert_eq!(due("1000", 1000, 0), "due");
        assert_eq!(due("1000", 1899, 900), "wait");
        assert_eq!(due("1000", 1900, 900), "due");
        assert_eq!(due("1000", 5000, 900), "due");
        assert_eq!(due("abc", 5000, 900), "wait");
        assert_eq!(due("6000", 5000, 900), "wait");
    }

    #[test]
    fn parse_uint_cases() {
        let pu = |v: &str, min, max| {
            parse_uint(v, min, max)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "invalid".into())
        };
        assert_eq!(pu("08", 0, 100), "8");
        assert_eq!(pu("010", 0, 100), "10");
        assert_eq!(pu("0", 0, 100), "0");
        assert_eq!(pu("0000", 0, 100), "0");
        assert_eq!(pu("100", 0, 100), "100");
        assert_eq!(pu("101", 0, 100), "invalid");
        assert_eq!(pu("0", 1, 100), "invalid");
        assert_eq!(pu("", 0, 100), "invalid");
        assert_eq!(pu("-1", 0, 100), "invalid");
        assert_eq!(pu("1.5", 0, 100), "invalid");
        assert_eq!(pu(" 5", 0, 100), "invalid");
        assert_eq!(pu("99999999999999999999999", 0, 100), "invalid");
        assert_eq!(pu("abc", 0, 100), "invalid");
    }

    #[test]
    fn iso_to_epoch_cases() {
        let iso = |s: &str| {
            iso_to_epoch(s)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "invalid".into())
        };
        assert_eq!(iso("2026-11-07T12:00:00Z"), "1794052800");
        // No TZ dependency at all: same input, same output
        assert_eq!(iso("1970-01-01T00:00:00Z"), "0");
        assert_eq!(iso("2024-02-29T23:59:59Z"), "1709251199");
        assert_eq!(iso("2026-11-07T13:00:00+01:00"), "1794052800");
        assert_eq!(iso("2026-11-07T12:00:00-0230"), "1794061800");
        assert_eq!(iso("2026-11-07T12:00:00.123Z"), "1794052800");
        assert_eq!(iso("2026-07-07T12:00:00Z"), "1783425600");
        assert_eq!(iso("garbage"), "invalid");
        assert_eq!(iso("2026-13-07T12:00:00Z"), "invalid");
        assert_eq!(iso("2026-11-07T24:00:00Z"), "invalid");
        assert_eq!(iso("2026-11-07 12:00:00"), "1794052800");
    }

    #[test]
    fn epoch_of_cases() {
        let eo = |s: &str| {
            epoch_of(s)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "invalid".into())
        };
        assert_eq!(eo("1794052800"), "1794052800");
        assert_eq!(eo("08"), "8");
        assert_eq!(eo("2026-11-07T12:00:00Z"), "1794052800");
        assert_eq!(eo("null"), "invalid");
        assert_eq!(eo(""), "invalid");
    }

    #[test]
    fn canon_name_cases() {
        assert_eq!(canon_name("EXAMPLE.Test."), "example.test");
        assert_eq!(canon_name("www.example.test"), "www.example.test");
        assert_eq!(canon_name("  Example.test "), "example.test");
        assert_eq!(canon_name(""), "");
        assert!(in_scope("www.example.test", "example.test"));
        assert!(in_scope("example.test", "example.test"));
        assert!(!in_scope("badexample.test", "example.test"));
    }
}
