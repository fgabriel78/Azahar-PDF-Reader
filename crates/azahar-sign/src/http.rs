//! Small blocking HTTP client (OCSP, CRL, AIA, RFC 3161). Always call from a
//! background thread.

use std::io::Read;
use std::time::Duration;

const USER_AGENT: &str = concat!("AzaharPDFReader/", env!("CARGO_PKG_VERSION"));

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(8))
        .timeout(Duration::from_secs(25))
        .user_agent(USER_AGENT)
        .build()
}

fn check_url(url: &str) -> Result<(), String> {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        Ok(())
    } else {
        Err(format!("unsupported URL scheme: {url}"))
    }
}

fn read_body(resp: ureq::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    resp.into_reader()
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > max_bytes {
        return Err(format!("response larger than {max_bytes} bytes"));
    }
    Ok(buf)
}

fn map_err(url: &str, e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, _) => format!("{url}: HTTP {code}"),
        ureq::Error::Transport(t) => format!("{url}: {t}"),
    }
}

pub(crate) fn get(url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    check_url(url)?;
    let resp = agent().get(url).call().map_err(|e| map_err(url, e))?;
    read_body(resp, max_bytes)
}

pub(crate) fn post(
    url: &str,
    content_type: &str,
    body: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    check_url(url)?;
    let resp = agent()
        .post(url)
        .set("Content-Type", content_type)
        .send_bytes(body)
        .map_err(|e| map_err(url, e))?;
    read_body(resp, max_bytes)
}
