//! HTTP. Certificates are checked against Windows' own store (Microsoft's delivery servers chain to roots that are
//! only there), and every plain call has a hard time limit and a size cap.

use std::io::Read;
use std::sync::LazyLock;
use std::time::Duration;

use serde_json::Value;
use ureq::Agent;
use ureq::http::{Response, StatusCode, Uri};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use crate::error::{Error, Result};
use crate::paths::VERSION;

const MAX_ANSWER: u64 = 64 * 1024 * 1024;

fn agent(global: Option<u64>, redirects: u32) -> Agent {
    Agent::config_builder()
        .tls_config(TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build())
        .user_agent(format!("Storely/{VERSION}"))
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_global(global.map(Duration::from_secs))
        .max_redirects(redirects)
        .max_redirects_will_error(redirects > 0)
        .http_status_as_error(false)
        .max_idle_connections(12)
        .max_idle_connections_per_host(8)
        .max_idle_age(Duration::from_secs(20))
        .build()
        .new_agent()
}

/// Small answers: 60 s for the whole exchange.
static API: LazyLock<Agent> = LazyLock::new(|| agent(Some(60), 5));
/// Package downloads: no overall limit (they can take hours); the reader checks for stalls itself.
static BIG: LazyLock<Agent> = LazyLock::new(|| agent(None, 5));
/// Never follows redirects - the caller checks every hop.
static STRICT: LazyLock<Agent> = LazyLock::new(|| agent(None, 0));

pub fn host(url: &str) -> Option<String> {
    url.parse::<Uri>().ok()?.host().map(str::to_lowercase)
}

/// Percent-encode everything but unreserved characters (and `/`, like Python's quote).
pub fn quote(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn ok(r: Response<ureq::Body>) -> Result<Response<ureq::Body>> {
    if r.status().is_success() { Ok(r) } else { Err(Error::Http(r.status().as_u16())) }
}

fn text(mut r: Response<ureq::Body>) -> Result<Vec<u8>> {
    Ok(r.body_mut().with_config().limit(MAX_ANSWER).read_to_vec()?)
}

pub fn get_json(url: &str) -> Result<Value> {
    Ok(serde_json::from_slice(&text(ok(API.get(url).call()?)?)?)?)
}

pub fn get_bytes(url: &str, limit: u64) -> Result<Vec<u8>> {
    let mut r = ok(API.get(url).call()?)?;
    Ok(r.body_mut().with_config().limit(limit).read_to_vec()?)
}

pub fn post_xml(url: &str, body: &str) -> Result<String> {
    let r = API.post(url).header("Content-Type", "application/soap+xml; charset=utf-8").send(body)?;
    Ok(String::from_utf8_lossy(&text(ok(r)?)?).into_owned())
}

pub fn content_length(url: &str) -> u64 {
    BIG.head(url).call().ok().filter(|r| r.status().is_success()).map(|r| length(&r)).unwrap_or(0)
}

pub fn length(r: &Response<ureq::Body>) -> u64 {
    r.headers().get("content-length").and_then(|v| v.to_str().ok()?.parse().ok()).unwrap_or(0)
}

/// Bytes `from..=to` of a file. A server that ignores the range is refused unless we asked for the start.
pub fn get_range(url: &str, from: u64, to: u64) -> Result<impl Read + use<>> {
    let r = BIG
        .get(url)
        .header("Range", format!("bytes={from}-{to}"))
        .config()
        .timeout_recv_body(None)
        .build()
        .call()?;
    match r.status() {
        StatusCode::PARTIAL_CONTENT => {}
        StatusCode::OK if from == 0 => {}
        StatusCode::OK => return Err(Error::msg("server ignored the byte range")),
        s => return Err(Error::Http(s.as_u16())),
    }
    Ok(r.into_body().into_reader())
}

/// One request, no redirects followed, any status returned.
pub fn get_once(url: &str, accept: Option<&str>, timeout: u64) -> Result<Response<ureq::Body>> {
    let mut b = STRICT.get(url);
    if let Some(a) = accept {
        b = b.header("Accept", a).header("X-GitHub-Api-Version", "2022-11-28");
    }
    Ok(b.config().timeout_global(Some(Duration::from_secs(timeout))).build().call()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_quoting() {
        assert_eq!(host("https://A.Example.com:8443/x?y").as_deref(), Some("a.example.com"));
        assert_eq!(host("https://github.com@evil.example/a").as_deref(), Some("evil.example"));
        assert_eq!(host("nonsense"), Some("nonsense".into()));
        assert_eq!(quote("photo & video é/x"), "photo%20%26%20video%20%C3%A9/x");
    }
}
