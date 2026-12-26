//! Go-compatible refresh attempt journal `credentials.json.refresh-attempt`
//! (worker/internal/oauth/attempt_journal.go): `{"refresh_token_sha256","attempt_id"?,"started_at"}`, written
//! and fsync'd before the refresh request leaves, removed once the outcome is known. A journal that names the
//! current refresh token means an earlier send never resolved: that token may already be spent upstream and is
//! never sent again. Only the refresh writer may replace or clear it under `credentials.json.lock`.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::credfile;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalState {
    /// No journal: nothing unresolved.
    Clear,
    /// A journal for another token, removed by the next writer.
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

#[derive(serde::Deserialize)]
struct Attempt {
    refresh_token_sha256: String,
    attempt_id: Option<String>,
    started_at: Option<i64>,
}

pub(crate) fn write(file: &Path, token: &str, id: &str) -> std::io::Result<()> {
    let data = json!({"refresh_token_sha256": token_digest(token), "attempt_id": id,
                      "started_at": crate::js::now_ms()});
    credfile::write_refresh_file(&journal_path(file), &serde_json::to_vec(&data)?)
}

pub(crate) fn clear(file: &Path) -> std::io::Result<()> {
    match fs::remove_file(journal_path(file)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Startup inspection is read-only. Stale attempts are cleared only under the credential lock.
pub fn journal_state(credential_file: &Path, refresh_token: &str) -> std::io::Result<JournalState> {
    let data = match fs::read(journal_path(credential_file)) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(JournalState::Clear),
        Err(e) => return Err(e),
    };
    let Ok(attempt) = serde_json::from_slice::<Attempt>(&data) else {
        return Ok(JournalState::Unreadable);
    };
    if attempt.refresh_token_sha256.is_empty() {
        return Ok(JournalState::Unreadable);
    }
    if attempt.refresh_token_sha256 != token_digest(refresh_token) {
        return Ok(JournalState::Stale);
    }
    Ok(JournalState::Pending {
        attempt_id: attempt.attempt_id.filter(|s| !s.is_empty()),
        started_at: attempt.started_at,
    })
}

/// The journal state of a slot home's current credential (`None` when there is no refresh token to guard).
pub fn slot_journal_state(home_dir: &Path) -> std::io::Result<Option<JournalState>> {
    let file = credfile::slot_worker_credential_path(home_dir);
    // A re-import brings a new token, making the old journal stale.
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
    journal_state(&file, rt.trim()).map(Some)
}
