//! hayahora feed: validation and extraction in one streaming pass.
//!
//! Replaces `feed_is_valid`, `HAYAHORA_ACTIVE_JQ` and the `cf_blocked_count`
//! jq filter. The ~5.8 MB document is never materialised as a JSON tree: each
//! entry keeps only its ip/isp (when active) and two flags.
//!
//! Valid means exactly one JSON object whose `.data` is an array of objects
//! with string `ip` and `isp`, a `description` that is a string, null or
//! missing, and `stateChanges` as an array of objects. Anything else is
//! "feed unavailable".

use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;
use std::io::{BufReader, Read};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Active {
    pub ip: String,
    pub isp: String,
}

#[derive(Debug, Default)]
pub struct Feed {
    /// Entries whose last state change is `state == true`, in feed order.
    pub active: Vec<Active>,
    /// Active entries whose description starts with "Cloudflare" (legacy
    /// broad check for state files without saved IPs).
    pub cf_blocked_count: usize,
}

/// Parse and validate a feed body. None means invalid.
#[cfg(test)]
pub fn parse(body: &[u8]) -> Option<Feed> {
    let mut de = serde_json::Deserializer::from_slice(body);
    let feed = FeedSeed.deserialize(&mut de).ok()?;
    de.end().ok()?;
    Some(feed)
}

/// Outcome of reading the feed from the network.
pub enum Fetched {
    Valid(Feed),
    /// Complete response that is not a valid feed; holds the start of the
    /// body for the WARN line.
    Invalid(String),
    /// The body could not be read to the end (timeout, reset): like a curl
    /// failure, no WARN about the format.
    Broken,
}

/// Bytes of the body kept for the WARN line (it shows 200 characters).
const PREFIX: usize = 4096;

struct Tee<'a> {
    inner: &'a mut dyn Read,
    prefix: Vec<u8>,
}

impl Read for Tee<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        let room = PREFIX.saturating_sub(self.prefix.len());
        self.prefix.extend_from_slice(&buf[..n.min(room)]);
        Ok(n)
    }
}

/// Validate and parse a feed body as it streams in.
pub fn parse_stream(body: &mut dyn Read) -> Fetched {
    let mut tee = Tee {
        inner: body,
        prefix: Vec::new(),
    };
    let result = {
        let mut de =
            serde_json::Deserializer::from_reader(BufReader::with_capacity(64 * 1024, &mut tee));
        FeedSeed
            .deserialize(&mut de)
            .and_then(|f| de.end().map(|()| f))
    };
    match result {
        Ok(f) => Fetched::Valid(f),
        Err(e) if e.is_io() => Fetched::Broken,
        Err(_) => {
            // Drain (bounded by the HTTP body limit) so a body read error is
            // still told apart from a format error, then show its start.
            let mut sink = [0u8; 8192];
            loop {
                match tee.read(&mut sink) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => return Fetched::Broken,
                }
            }
            let text = String::from_utf8_lossy(&tee.prefix);
            Fetched::Invalid(text.trim_end_matches('\n').chars().take(200).collect())
        }
    }
}

struct FeedSeed;

impl<'de> DeserializeSeed<'de> for FeedSeed {
    type Value = Feed;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Feed, D::Error> {
        d.deserialize_map(FeedVisitor)
    }
}

struct FeedVisitor;

impl<'de> Visitor<'de> for FeedVisitor {
    type Value = Feed;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an object with a data array")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Feed, A::Error> {
        // jq keeps the last duplicate key; so do we.
        let mut data: Option<Feed> = None;
        while let Some(key) = map.next_key::<String>()? {
            if key == "data" {
                data = Some(map.next_value_seed(DataSeed)?);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        data.ok_or_else(|| de::Error::custom("missing data"))
    }
}

struct DataSeed;

impl<'de> DeserializeSeed<'de> for DataSeed {
    type Value = Feed;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Feed, D::Error> {
        d.deserialize_seq(DataVisitor)
    }
}

struct DataVisitor;

impl<'de> Visitor<'de> for DataVisitor {
    type Value = Feed;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an array of entries")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Feed, A::Error> {
        let mut feed = Feed::default();
        while let Some(e) = seq.next_element_seed(EntrySeed)? {
            if e.active {
                if e.cloudflare {
                    feed.cf_blocked_count += 1;
                }
                feed.active.push(Active {
                    ip: e.ip,
                    isp: e.isp,
                });
            }
        }
        Ok(feed)
    }
}

struct Entry {
    ip: String,
    isp: String,
    cloudflare: bool,
    active: bool,
}

struct EntrySeed;

impl<'de> DeserializeSeed<'de> for EntrySeed {
    type Value = Entry;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Entry, D::Error> {
        d.deserialize_map(EntryVisitor)
    }
}

struct EntryVisitor;

impl<'de> Visitor<'de> for EntryVisitor {
    type Value = Entry;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an entry object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Entry, A::Error> {
        let mut ip = None;
        let mut isp = None;
        let mut cloudflare = false;
        let mut changes: Option<Option<bool>> = None; // Some(last_state_is_true) when present
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "ip" => ip = Some(map.next_value::<String>()?),
                "isp" => isp = Some(map.next_value::<String>()?),
                "description" => {
                    let d: Option<String> = map.next_value()?;
                    cloudflare = d.is_some_and(|d| d.starts_with("Cloudflare"));
                }
                "stateChanges" => changes = Some(map.next_value_seed(ChangesSeed)?),
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        let (Some(ip), Some(isp), Some(last)) = (ip, isp, changes) else {
            return Err(de::Error::custom("missing ip, isp or stateChanges"));
        };
        Ok(Entry {
            ip,
            isp,
            cloudflare,
            active: last == Some(true),
        })
    }
}

/// Array of objects; yields whether the last element has `"state": true`
/// (None for an empty array).
struct ChangesSeed;

impl<'de> DeserializeSeed<'de> for ChangesSeed {
    type Value = Option<bool>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Option<bool>, D::Error> {
        d.deserialize_seq(ChangesVisitor)
    }
}

struct ChangesVisitor;

impl<'de> Visitor<'de> for ChangesVisitor {
    type Value = Option<bool>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an array of objects")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Option<bool>, A::Error> {
        let mut last = None;
        while let Some(is_true) = seq.next_element_seed(ChangeSeed)? {
            last = Some(is_true);
        }
        Ok(last)
    }
}

struct ChangeSeed;

impl<'de> DeserializeSeed<'de> for ChangeSeed {
    type Value = bool;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> {
        d.deserialize_map(ChangeVisitor)
    }
}

struct ChangeVisitor;

impl<'de> Visitor<'de> for ChangeVisitor {
    type Value = bool;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a state change object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        let mut state_true = false;
        while let Some(key) = map.next_key::<String>()? {
            if key == "state" {
                // `== true` in jq: only the JSON literal true counts
                let v: serde_json::Value = map.next_value()?;
                state_true = v == serde_json::Value::Bool(true);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(state_true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid(s: &str) -> &'static str {
        if parse(s.as_bytes()).is_some() {
            "valid"
        } else {
            "invalid"
        }
    }

    const FIXTURE: &str = r#"{"data":[
 {"ip":"188.114.96.5","isp":"DIGI","stateChanges":[{"state":false},{"state":true}]},
 {"ip":"188.114.97.5","isp":"Movistar","stateChanges":[{"state":true}]},
 {"ip":"188.114.97.5","isp":"Orange","stateChanges":[{"state":true},{"state":false}]},
 {"ip":"104.16.1.1","isp":"Vodafone","stateChanges":[{"state":true}]},
 {"ip":"2606:4700:3030::1","isp":"Masmovil","stateChanges":[{"state":true}]},
 {"ip":"172.67.1.1","isp":"DIGI","stateChanges":[]}
]}"#;

    #[test]
    fn feed_is_valid_cases() {
        assert_eq!(valid(FIXTURE), "valid");
        assert_eq!(valid(r#"{"data":[]}"#), "valid");
        assert_eq!(
            valid(r#"{"data":[{"ip":"1.2.3.4","isp":"X","description":null,"stateChanges":[]}]}"#),
            "valid"
        );
        assert_eq!(
            valid(r#"{"data":[{"ip":"1.2.3.4","isp":"X","stateChanges":[]}]}"#),
            "valid"
        );
        assert_eq!(valid(""), "invalid");
        assert_eq!(valid("not json"), "invalid");
        assert_eq!(valid(r#"{"error":"maintenance"}"#), "invalid");
        assert_eq!(valid(r#"{"data":null}"#), "invalid");
        assert_eq!(valid(r#"{"data":"unavailable"}"#), "invalid");
        assert_eq!(valid("[]"), "invalid");
        assert_eq!(valid(r#"{"data":[]}{"data":[]}"#), "invalid");
        assert_eq!(
            valid(r#"{"data":[{"ip":"1.2.3.4","isp":"X","stateChanges":{"state":true}}]}"#),
            "invalid"
        );
        assert_eq!(
            valid(r#"{"data":[{"ip":"1.2.3.4","isp":"X","stateChanges":[true]}]}"#),
            "invalid"
        );
        assert_eq!(
            valid(r#"{"data":[{"ip":1,"isp":"X","stateChanges":[]}]}"#),
            "invalid"
        );
        assert_eq!(
            valid(r#"{"data":[{"ip":"1.2.3.4","stateChanges":[]}]}"#),
            "invalid"
        );
        assert_eq!(
            valid(r#"{"data":[{"ip":"1.2.3.4","isp":"X","description":5,"stateChanges":[]}]}"#),
            "invalid"
        );
        assert_eq!(valid(r#"{"data":["1.2.3.4"]}"#), "invalid");
        // A positional array is not an object, even with the right arity
        assert_eq!(valid(r#"{"data":[["1.2.3.4","X",null,[]]]}"#), "invalid");
        // Trailing whitespace is fine (jq -s reads one document)
        assert_eq!(valid("{\"data\":[]}\n"), "valid");
    }

    #[test]
    fn active_entries_and_cloudflare_count() {
        let f = parse(FIXTURE.as_bytes()).unwrap();
        let ips: Vec<String> = f
            .active
            .iter()
            .map(|a| format!("{}\t{}", a.ip, a.isp))
            .collect();
        assert_eq!(
            ips,
            [
                "188.114.96.5\tDIGI",
                "188.114.97.5\tMovistar",
                "104.16.1.1\tVodafone",
                "2606:4700:3030::1\tMasmovil"
            ]
        );
        assert_eq!(f.cf_blocked_count, 0);
        let f = parse(
            br#"{"data":[
            {"ip":"1.1.1.1","isp":"A","description":"Cloudflare, Inc.","stateChanges":[{"state":true}]},
            {"ip":"1.1.1.2","isp":"A","description":"Cloudflare","stateChanges":[{"state":false}]},
            {"ip":"1.1.1.3","isp":"A","description":"Not Cloudflare","stateChanges":[{"state":true}]},
            {"ip":"1.1.1.4","isp":"A","description":null,"stateChanges":[{"state":"true"}]}]}"#,
        )
        .unwrap();
        assert_eq!(f.cf_blocked_count, 1);
        assert_eq!(f.active.len(), 2);
    }
}
