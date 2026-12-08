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
