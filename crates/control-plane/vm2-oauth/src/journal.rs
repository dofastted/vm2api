//! The Go worker's refresh attempt journal `credentials.json.refresh-attempt`
//! (worker/internal/oauth/attempt_journal.go): `{"refresh_token_sha256","attempt_id"?,"started_at"}`, written
//! and fsync'd before the refresh request leaves, removed once the outcome is known. A journal that names the
//! current refresh token means an earlier send never resolved: that token may already be spent upstream and is
//! never sent again — only re-authorization clears it. vm2d only reads it (startup self-check); Go owns it.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::credfile;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalState {
    /// No journal: nothing unresolved.
    Clear,
    /// A journal for another token (rotated since): Go deletes it on its next run.
    Stale,
    /// A send with the current refresh token never resolved.
    Pending {
        attempt_id: Option<String>,
        started_at: Option<i64>,
    },
    /// Present but unparsable (a cut-short write): Go treats it as unresolved, so do we.
    Unreadable,
}

impl JournalState {
    pub fn blocks_refresh(&self) -> bool {
        matches!(
            self,
            JournalState::Pending { .. } | JournalState::Unreadable
        )
    }
}

pub fn journal_path(credential_file: &Path) -> PathBuf {
    let mut s = credential_file.as_os_str().to_os_string();
    s.push(credfile::ATTEMPT_SUFFIX);
    PathBuf::from(s)
}

pub fn token_digest(refresh_token: &str) -> String {
    hex::encode(Sha256::digest(refresh_token.as_bytes()))
}

/// `pendingAttempt` without the side effect (Go removes a stale journal; we leave that to Go).
pub fn journal_state(credential_file: &Path, refresh_token: &str) -> std::io::Result<JournalState> {
    let data = match fs::read(journal_path(credential_file)) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(JournalState::Clear),
        Err(e) => return Err(e),
    };
    let parsed: Option<Value> = serde_json::from_slice(&data).ok();
    let token = parsed
        .as_ref()
        .and_then(|v| v.get("refresh_token_sha256"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if token.is_empty() {
        return Ok(JournalState::Unreadable);
    }
    if token != token_digest(refresh_token) {
        return Ok(JournalState::Stale);
    }
    let v = parsed.unwrap_or(Value::Null);
    Ok(JournalState::Pending {
        attempt_id: v
            .get("attempt_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        started_at: v.get("started_at").and_then(Value::as_i64),
    })
}

/// The journal state of a slot home's current credential (`None` when there is no refresh token to guard).
pub fn slot_journal_state(home_dir: &Path) -> std::io::Result<Option<JournalState>> {
    let file = credfile::slot_worker_credential_path(home_dir);
    // No credential: nothing can be refreshed; a re-import brings a new token and Go drops the stale journal.
    let Some(cred) = credfile::read_worker_credential_file(home_dir) else {
        return Ok(None);
    };
    let rt = cred
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    if rt.is_empty() {
        return Ok(None);
    }
    journal_state(&file, rt).map(Some)
}
