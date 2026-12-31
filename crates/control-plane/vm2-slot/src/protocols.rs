use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue};

pub const AGENT_MAX_LINE_BYTES: usize = 2 * 1024 * 1024;
pub const AGENT_MAX_CONTENT_BYTES: usize = 1024 * 1024;
pub const AGENT_DEFAULT_TIMEOUT_MS: u64 = 10_000;
pub const GATE_DEFAULT_PORT: u16 = 7790;
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("invalid_token")]
    InvalidToken,
    #[error("invalid_request")]
    InvalidRequest,
    #[error("payload_too_large")]
    TooLarge,
    #[error("gate_bad_request")]
    GateBadRequest,
}

fn is_agent_token(t: &str) -> bool {
    t.len() == 64
        && t.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn agent_request_line(
    id: &str,
    token: &str,
    op: &str,
    params: &JsObject,
) -> Result<String, FrameError> {
    let token = jsjson::js_trim(token).to_lowercase();
    let op = jsjson::js_trim(op);
    let id = jsjson::js_trim(id);
    if !is_agent_token(&token) {
        return Err(FrameError::InvalidToken);
    }
    if op.is_empty() || id.is_empty() {
        return Err(FrameError::InvalidRequest);
    }
    let mut o = JsObject::new();
    o.set("id", id);
    o.set("token", token);
    o.set("op", op);
    o.set("params", params.clone());
    let line = format!("{}\n", jsjson::stringify(&JsValue::Object(o)));
    if line.len() > AGENT_MAX_LINE_BYTES {
        return Err(FrameError::TooLarge);
    }
    Ok(line)
}

pub fn write_guest_machine_id(path: &str, machine_id: &str) -> std::io::Result<()> {
    let id = jsjson::js_trim(machine_id).to_lowercase();
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid guest machine-id",
        ));
    }
    if let Some(parent) = std::path::Path::new(path).parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path)?,
        Ok(_) => fs::remove_file(path)?,
        Err(_) => {}
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .open(path)?;
    f.write_all(format!("{id}\n").as_bytes())
}

/// Check consistency across `vm.fingerprint.guest_machine_id`, `vms/<id>/machine-id`, and guest `/etc/machine-id`.
pub fn machine_id_mismatches(
    record: &str,
    host_file: Option<&str>,
    guest: Option<&str>,
) -> Vec<&'static str> {
    let norm = |s: &str| jsjson::js_trim(s).to_lowercase();
    let want = norm(record);
    let mut bad = Vec::new();
    if want.len() != 32
        || !want.bytes().all(|b| b.is_ascii_hexdigit())
        || want.bytes().all(|b| b == b'0')
    {
        bad.push("record");
    }
    if host_file.map(norm).as_deref() != Some(want.as_str()) {
        bad.push("host_file");
    }
    if let Some(g) = guest {
        if norm(g) != want {
            bad.push("guest");
        }
    }
    bad
}
