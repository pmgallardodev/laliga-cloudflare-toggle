//! Blocking HTTPS client (ureq + rustls/ring, bundled webpki roots), with
//! curl's semantics where the Bash script relied on them: redirects are not
//! followed, any HTTP status is returned (no error on 4xx/5xx), and "no
//! response" (DNS, connect, TLS, timeout, truncated body) is a distinct case.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// The feed is ~5.8 MB uncompressed; leave plenty of headroom.
const BODY_LIMIT: u64 = 64 * 1024 * 1024;

pub struct Http {
    agent: ureq::Agent,
}

pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Http {
    pub fn new() -> Self {
        static PROVIDER: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
        // ring lacks the post-quantum hybrid key exchange (hence the
        // deprecation), which aws-lc-rs has; not worth a cmake build and a
        // larger binary for an API client.
        #[allow(deprecated)]
        let provider = PROVIDER
            .get_or_init(|| Arc::new(rustls::crypto::ring::default_provider()))
            .clone();
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(provider)
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .max_redirects(0)
            // Connections are not reused across runs
            .max_idle_connections(4)
            .build()
            .new_agent();
        Http { agent }
    }

    /// GET whose body is consumed as a stream by `f` (the feed: never held
    /// in memory as a whole). `None` = no response at all.
    pub fn get_streamed<T>(
        &self,
        url: &str,
        timeout: Duration,
        f: impl FnOnce(u16, &mut dyn std::io::Read) -> T,
    ) -> Option<T> {
        let mut resp = self
            .agent
            .get(url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .call()
            .ok()?;
        let status = resp.status().as_u16();
        let mut reader = resp.body_mut().with_config().limit(BODY_LIMIT).reader();
        Some(f(status, &mut reader))
    }

    /// One request. `None` = no complete response (curl exit != 0).
    pub fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
        timeout: Duration,
    ) -> Option<Reply> {
        let result = match method {
            "GET" => {
                let mut rb = self.agent.get(url);
                for (k, v) in headers {
                    rb = rb.header(*k, *v);
                }
                rb.config().timeout_global(Some(timeout)).build().call()
            }
            "POST" | "PATCH" | "PUT" => {
                let mut rb = match method {
                    "POST" => self.agent.post(url),
                    "PATCH" => self.agent.patch(url),
                    _ => self.agent.put(url),
                };
                for (k, v) in headers {
                    rb = rb.header(*k, *v);
                }
                let rb = rb.config().timeout_global(Some(timeout)).build();
                match body {
                    Some(b) => rb.send(b),
                    None => rb.send_empty(),
                }
            }
            _ => return None,
        };
        let mut resp = result.ok()?;
        let status = resp.status().as_u16();
        let body = resp
            .body_mut()
            .with_config()
            .limit(BODY_LIMIT)
            .read_to_vec()
            .ok()?;
        Some(Reply { status, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Instant;

    /// One-connection HTTP server: reads the request head, then writes
    /// `response` (and keeps the socket open for `hold`).
    fn serve(response: &'static [u8], hold: Duration) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut c, _)) = l.accept() {
                let mut buf = [0u8; 4096];
                let _ = c.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = c.read(&mut buf);
                let _ = c.write_all(response);
                std::thread::sleep(hold);
            }
        });
        format!("127.0.0.1:{}", addr.port())
    }

    fn get(url: &str, ms: u64) -> Option<Reply> {
        Http::new().request("GET", url, &[], None, Duration::from_millis(ms))
    }

    #[test]
    fn status_codes_are_returned_not_errors() {
        let a = serve(
            b"HTTP/1.1 500 Internal\r\nContent-Length: 4\r\n\r\noops",
            Duration::ZERO,
        );
        let r = get(&format!("http://{a}/x"), 2000).expect("a response");
        assert_eq!((r.status, r.body.as_slice()), (500, &b"oops"[..]));
        let a = serve(
            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n",
            Duration::ZERO,
        );
        assert_eq!(
            get(&format!("http://{a}/x"), 2000).unwrap().status,
            302,
            "redirects are not followed"
        );
    }

    #[test]
    fn no_response_cases_are_none() {
        // Connection refused
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        assert!(get(&format!("http://127.0.0.1:{port}/"), 1000).is_none());
        // Body shorter than Content-Length, then close (curl exit 18)
        let a = serve(
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nshort",
            Duration::ZERO,
        );
        assert!(get(&format!("http://{a}/"), 2000).is_none());
        // https against a server that does not speak TLS
        let a = serve(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
            Duration::ZERO,
        );
        assert!(get(&format!("https://{a}/"), 2000).is_none());
    }

    #[test]
    fn silent_servers_hit_the_timeout() {
        // Accepts and never answers: plain and during the TLS handshake
        for scheme in ["http", "https"] {
            let a = serve(b"", Duration::from_secs(5));
            let t = Instant::now();
            assert!(get(&format!("{scheme}://{a}/"), 300).is_none());
            assert!(
                t.elapsed() < Duration::from_millis(1500),
                "{scheme}: {:?}",
                t.elapsed()
            );
        }
    }

    #[test]
    fn streamed_feed_tells_broken_from_invalid() {
        use crate::feed::{parse_stream, Fetched};
        let a = serve(
            b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n{\"data\":[{\"ip\":\"1.2.3.4\"",
            Duration::ZERO,
        );
        let r =
            Http::new().get_streamed(&format!("http://{a}/"), Duration::from_secs(2), |_, b| {
                parse_stream(b)
            });
        assert!(
            matches!(r, Some(Fetched::Broken)),
            "a cut body is a failed download"
        );
        let a = serve(
            b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n<html>502</html>",
            Duration::ZERO,
        );
        let r =
            Http::new().get_streamed(&format!("http://{a}/"), Duration::from_secs(2), |_, b| {
                parse_stream(b)
            });
        assert!(matches!(r, Some(Fetched::Invalid(ref s)) if s == "<html>502</html>"));
    }
}
