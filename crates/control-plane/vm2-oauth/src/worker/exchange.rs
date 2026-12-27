//! The credential flock covers the re-read, durable journal, exchange and commit.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout_at};
use uuid::Uuid;

use super::credential::Credential;
use super::transport::{Client, Response};
use super::{AttemptTracker, error};
use crate::journal::{self, JournalState};
use crate::refresh::{FileLock, go_lock_path};
use crate::{js, mode};

const UNKNOWN: &str = "refresh_outcome_unknown";
const FAILED: &str = "refresh_failed";

#[derive(Deserialize)]
struct Rotation {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    scope: Option<String>,
}

struct Failure {
    code: &'static str,
    status: u16,
    retry: bool,
    rejected: bool,
    event: &'static str,
}

impl Failure {
    fn new(code: &'static str) -> Self {
        Self {
            code,
            status: 0,
            retry: false,
            rejected: false,
            event: if code == UNKNOWN { UNKNOWN } else { FAILED },
        }
    }

    fn upstream(response: Response) -> Self {
        let status = response.status;
        let data = serde_json::from_slice::<Value>(&response.body).ok();
        let field = |key: &str| {
            data.as_ref()
                .and_then(|v| v[key].as_str())
                .map(str::trim)
                .unwrap_or_default()
        };
        let code = field("error").to_ascii_lowercase();
        let event = match code.as_str() {
            "invalid_grant" => "invalid_grant",
            "invalid_refresh_token" => "invalid_refresh_token",
            _ => FAILED,
        };
        let message = field("error_description");
        let raw = String::from_utf8_lossy(&response.body);
        let message = if message.is_empty() {
            raw.trim()
        } else {
            message
        };
        let message = message[..message.floor_char_boundary(300)].to_ascii_lowercase();
        let rejected = matches!(status, 400 | 401 | 403)
            && (event != FAILED
                || matches!(code.as_str(), "oauth_revoked" | "token_revoked" | "revoked")
                || message.contains("token has been revoked")
                || message.contains("grant has been revoked"));
        Self {
            code: FAILED,
            status,
            retry: event == FAILED && (status == 429 || status >= 500),
            rejected,
            event,
        }
    }
}

async fn request(client: &Client, token: &str, deadline: Instant) -> Result<Rotation, Failure> {
    for attempt in 0..3 {
        if attempt != 0 {
            let jitter = Uuid::new_v4().as_u128() % 151;
            let delay = Duration::from_millis((300 << (attempt - 1)) + jitter as u64);
            if timeout_at(deadline, sleep(delay)).await.is_err() {
                return Err(Failure::new("worker_timeout"));
            }
        }
        if Instant::now() >= deadline {
            return Err(Failure::new("worker_timeout"));
        }
        let failure = match client.token(token, deadline).await {
            Ok(response) if (200..300).contains(&response.status) => {
                return serde_json::from_slice::<Rotation>(&response.body)
                    .ok()
                    .filter(|r| !r.access_token.trim().is_empty())
                    .ok_or_else(|| Failure::new(UNKNOWN));
            }
            Ok(response) => Failure::upstream(response),
            // A non-2xx response rules out rotation even if reading its body failed.
            Err(e) if e.submitted && (e.status == 0 || (200..300).contains(&e.status)) => {
                return Err(Failure::new(UNKNOWN));
            }
            Err(e) => Failure {
                retry: e.code != "worker_timeout",
                ..Failure::new(e.code)
            },
        };
        if !failure.retry || attempt == 2 {
            return Err(failure);
        }
    }
    Err(Failure::new(FAILED))
}

pub(super) async fn refresh(
    client: &Client,
    force: bool,
    deadline: Instant,
    tracker: &mut AttemptTracker,
) -> Value {
    let file = &client.file;
    let lock = go_lock_path(file);
    let _guard = match timeout_at(
        deadline,
        FileLock::acquire(&lock, deadline.saturating_duration_since(Instant::now())),
    )
    .await
    {
        Ok(Ok(Some(guard))) => guard,
        Ok(Err(_)) => return error("upstream_transport_error", 0),
        _ => return error("worker_timeout", 0),
    };
    let Some(mut cred) = Credential::load(file) else {
        return error("credential_required", 0);
    };
    if cred.kind == mode::CREDENTIAL_APIKEY && cred.access.is_empty() {
        return error("credential_required", 0);
    }
    if cred.kind == mode::CREDENTIAL_APIKEY || (!force && !cred.due(client.skew_ms)) {
        return cred.summary(false);
    }
    if cred.refresh.is_empty() {
        return error(FAILED, 0);
    }
    match journal::journal_state(file, &cred.refresh) {
        Ok(JournalState::Clear) => {}
        Ok(JournalState::Stale) => {
            if journal::clear(file).is_err() {
                return error(FAILED, 0);
            }
        }
        Ok(JournalState::Pending { .. } | JournalState::Unreadable) => return error(UNKNOWN, 0),
        Err(_) => return error(FAILED, 0),
    }
    let id = Uuid::new_v4().to_string();
    if journal::write(file, &cred.refresh, &id).is_err() {
        return error(FAILED, 0);
    }
    tracker.start(id);
    let rotation = match request(client, &cred.refresh, deadline).await {
        Ok(rotation) => rotation,
        Err(e) => {
            tracker.finish(Some(e.event));
            if e.code != UNKNOWN && journal::clear(file).is_err() {
                return error(FAILED, 0);
            }
            if Instant::now() < deadline
                && let Some(latest) = Credential::load(file)
                && latest.generation != cred.generation
                && !latest.due(client.skew_ms)
            {
                return latest.summary(false);
            }
            let mut result = error(e.code, e.status);
            if e.rejected {
                result["body"]["grant_rejected"] = json!(true);
                result["body"]["upstream_error"] = json!(e.event);
            }
            return result;
        }
    };
    cred.access = rotation.access_token.trim().to_owned();
    if let Some(token) = rotation.refresh_token.filter(|s| !s.trim().is_empty()) {
        cred.refresh = token.trim().to_owned();
    }
    if let Some(scope) = rotation.scope.filter(|s| !s.is_empty()) {
        cred.scopes = scope.split_whitespace().map(str::to_owned).collect();
    }
    let lifetime = rotation.expires_in.filter(|n| *n > 0).unwrap_or(8 * 3600);
    cred.expires = js::now_ms().saturating_add(lifetime.saturating_mul(1000));
    if Instant::now() >= deadline || cred.save(file).is_err() {
        return error(UNKNOWN, 0);
    }
    if journal::clear(file).is_err() {
        return error(UNKNOWN, 0);
    }
    tracker.finish(None);
    cred.summary(true)
}
