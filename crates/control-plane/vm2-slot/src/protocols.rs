//! Wire framing of the slot-side helpers the control plane talks to (compat
//! point 6, framing only — transports are driver work):
//!
//! * kin-slot-agent request line (`vm/kvm-slot-agent-client.mjs:107-160`):
//!   `{"id","token","op","params"}\n`, token = 64 lower-case hex, line ≤ 2 MiB,
//!   decoded file content ≤ 1 MiB, default timeout 10 s;
//! * kin-slot-gate preface (`cluster/direct-link.mjs:38-114`):
//!   `KSG1 <token> <vm> <kernel|worker|ping>\n`, ≤ 512 bytes, printable ASCII
//!   tokens, reply `OK\n` / `ERR <code>\n` (≤ 64 bytes);
//! * kernel UDS auth headers (`x-kin-internal-token` + legacy `x-internal-token`);
//! * the guest machine-id file (`identity/workstation-fingerprint.mjs:108-122`).

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue};

pub const AGENT_MAX_LINE_BYTES: usize = 2 * 1024 * 1024;
pub const AGENT_MAX_CONTENT_BYTES: usize = 1024 * 1024;
pub const AGENT_DEFAULT_TIMEOUT_MS: u64 = 10_000;
pub const GATE_PREFACE: &str = "KSG1";
pub const GATE_PREFACE_MAX: usize = 512;
pub const GATE_REPLY_MAX: usize = 64;
pub const GATE_DEFAULT_PORT: u16 = 7790;
pub const KERNEL_TOKEN_HEADER: &str = "x-kin-internal-token";
pub const KERNEL_TOKEN_HEADER_LEGACY: &str = "x-internal-token";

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

/// The exact request line `callAgentRpc` writes (token lower-cased and trimmed).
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

/// `isSafePrefaceToken`: non-empty, every UTF-16 unit in 0x21..=0x7e.
pub fn is_safe_preface_token(v: &str) -> bool {
    !v.is_empty() && v.encode_utf16().all(|c| (0x21..0x7f).contains(&c))
}

/// `KSG1 <token> <vm> <kind>\n`.
pub fn gate_preface(token: &str, vm_id: &str, kind: &str) -> Result<String, FrameError> {
    let line = format!("{GATE_PREFACE} {token} {vm_id} {kind}\n");
    if !is_safe_preface_token(token)
        || !is_safe_preface_token(vm_id)
        || !is_safe_preface_token(kind)
        || line.len() > GATE_PREFACE_MAX
    {
        return Err(FrameError::GateBadRequest);
    }
    Ok(line)
}

/// Write `vms/<id>/machine-id` (`writeGuestMachineIdFile`): `<32 lower hex>\n`,
/// mode 0644, replacing whatever was there (a directory included).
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

/// Compat point 10: `vm.fingerprint.guest_machine_id`, `vms/<id>/machine-id`
/// and the guest's `/etc/machine-id` must agree (KVM S1 permits check it).
/// Returns the mismatching sources; an empty list means consistent.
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
