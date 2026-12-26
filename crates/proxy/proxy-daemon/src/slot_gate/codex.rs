//! Port of `slotgate/codex.go`. ABI 1 loads the first usable account for each
//! inference: read the same file after dialing the slot, without forwarding
//! credentials over the tunnel.

use base64::Engine as _;
use base64::alphabet::URL_SAFE;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde_json::Value;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const LIMIT: u64 = 1 << 20;

/// Go's `base64.RawURLEncoding`: no padding, trailing bits not checked.
const JWT_BASE64: GeneralPurpose = GeneralPurpose::new(
    &URL_SAFE,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::RequireNone)
        .with_decode_allow_trailing_bits(true),
);

fn field<'a>(object: &'a Value, key: &str) -> &'a str {
    object
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
}

pub(super) fn workspace(slot: &Path) -> Option<String> {
    // O_NONBLOCK: a planted FIFO must not park the thread.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(slot.join("codex-credentials.json"))
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut raw = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut raw).ok()?;
    if raw.len() as u64 > LIMIT {
        return None;
    }
    let file: Value = serde_json::from_slice(&raw).ok()?;
    let account = file
        .get("accounts")?
        .as_array()?
        .iter()
        .find(|a| !field(a, "access_token").is_empty())?;
    let id = field(account, "chatgpt_account_id");
    if !id.is_empty() {
        return Some(id.to_owned());
    }
    [field(account, "id_token"), field(account, "access_token")]
        .into_iter()
        .find_map(claimed_account)
}

fn claimed_account(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?.replace('+', "-").replace('/', "_");
    let decoded = JWT_BASE64.decode(payload.trim_end_matches('=')).ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    let id = field(
        claims.get("https://api.openai.com/auth")?,
        "chatgpt_account_id",
    );
    (!id.is_empty()).then(|| id.to_owned())
}
