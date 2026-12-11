//! HTTPS downloads and signature checks of the update, shared by the macOS
//! install and the Windows install.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use base64::Engine;
use ed25519_dalek::VerifyingKey;
use ureq::Body;
use ureq::http::Response as HttpResponse;

use super::machine::{self, MAX_DOWNLOAD, follow_redirect};
use super::{BAD_SIGNATURE, CHECK_FAILED, PlainError};

pub(super) const ASSET_BYTES: &str = "application/octet-stream";
/// The GitHub API refuses a request without a User-Agent.
const USER_AGENT: &str = concat!("thinwire/", env!("CARGO_PKG_VERSION"));

pub(super) fn bundled_key() -> Result<VerifyingKey, PlainError> {
    let text = include_str!("../../update-public-key.txt");
    let bytes = raw_public_key(text).ok_or(BAD_SIGNATURE)?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| BAD_SIGNATURE)
}

fn raw_public_key(text: &str) -> Option<[u8; 32]> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .ok()?;
    bytes.try_into().ok()
}

/// One HTTP response with its body.
type Response = HttpResponse<Body>;

fn agent(total: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .proxy(None)
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_global(Some(total))
        .build()
        .into()
}

/// The value of one header of a response, when it is text.
fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response.headers().get(name)?.to_str().ok()
}

pub(super) fn https_bytes(
    start: &str,
    accept: &str,
    cap: u64,
    total: Duration,
) -> Result<Vec<u8>, PlainError> {
    let response = fetch(start, accept, total)?;
    if let Some(header) = header(&response, "content-length") {
        let len: u64 = header.trim().parse().map_err(|_| CHECK_FAILED)?;
        if len > cap {
            return Err(CHECK_FAILED);
        }
    }
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(cap + 1)
        .read_to_end(&mut body)
        .map_err(|_| CHECK_FAILED)?;
    if body.len() as u64 > cap {
        return Err(CHECK_FAILED);
    }
    Ok(body)
}

pub(super) fn stream_to(start: &str, declared: u64, dest: &Path) -> Result<u64, PlainError> {
    if declared == 0 || declared > MAX_DOWNLOAD {
        return Err(CHECK_FAILED);
    }
    let response = fetch(start, ASSET_BYTES, Duration::from_secs(15 * 60))?;
    if let Some(header) = header(&response, "content-length") {
        let len: u64 = header.trim().parse().map_err(|_| CHECK_FAILED)?;
        if len != declared {
            return Err(CHECK_FAILED);
        }
    }
    let mut file = File::create(dest).map_err(|_| CHECK_FAILED)?;
    let mut reader = response.into_body().into_reader();
    let mut buf = [0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|_| CHECK_FAILED)?;
        if n == 0 {
            break;
        }
        written = written.saturating_add(n as u64);
        if written > declared {
            return Err(CHECK_FAILED);
        }
        file.write_all(&buf[..n]).map_err(|_| CHECK_FAILED)?;
    }
    file.sync_all().map_err(|_| CHECK_FAILED)?;
    Ok(written)
}

fn fetch(start: &str, accept: &str, total: Duration) -> Result<Response, PlainError> {
    if !start.starts_with("https://") {
        return Err(CHECK_FAILED);
    }
    let agent = agent(total);
    let mut current = start.to_string();
    let mut hops = 0u32;
    loop {
        let response = agent
            .get(&current)
            .header("accept", accept)
            .header("user-agent", USER_AGENT)
            .call()
            .map_err(|_| CHECK_FAILED)?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let location = header(&response, "location")
                .ok_or(CHECK_FAILED)?
                .to_string();
            current = follow_redirect(&current, &location, hops)?;
            hops += 1;
            continue;
        }
        if status != 200 {
            return Err(CHECK_FAILED);
        }
        return Ok(response);
    }
}

pub(super) fn verify_file(path: &Path, signature: &[u8; 64]) -> Result<(), PlainError> {
    let bytes = fs::read(path).map_err(|_| CHECK_FAILED)?;
    let key = bundled_key()?;
    machine::verify_detached(&bytes, signature, &key)
}
