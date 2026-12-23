//! The panel API as the ops subcommands reach it from inside the control-plane container.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use vm2_slot::env::SlotEnv;

use crate::cp_wire::gemini_loopback::self_loopback_base_url;

/// `<root>/.env` fills what the process environment leaves unset.
pub(super) fn with_dotenv(mut env: SlotEnv, root: &str) -> SlotEnv {
    let Ok(text) = std::fs::read_to_string(Path::new(root).join(".env")) else {
        return env;
    };
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.strip_prefix(['"', '\'']).unwrap_or(value);
        let value = value.strip_suffix(['"', '\'']).unwrap_or(value).trim();
        if !key.is_empty() && env.get_or_empty(key).is_empty() {
            env = env.with(key, value);
        }
    }
    env
}

pub(super) fn millis(env: &SlotEnv, key: &str, default: u64) -> Duration {
    Duration::from_millis(env.trimmed(key).parse().unwrap_or(default))
}

pub(super) struct Gateway {
    http: reqwest::Client,
    pub(super) base: String,
    pub(super) key: String,
}

pub(super) enum ApiError {
    /// No answer: the gateway may or may not have done the work.
    Unanswered(String),
    Refused {
        status: u16,
        code: String,
        message: String,
        /// Some refusals carry the report of what was done (a kernel sync with a failed slot).
        data: Value,
    },
}

impl Gateway {
    pub(super) fn new(env: &SlotEnv) -> Result<Self, String> {
        let base = env.trimmed("KIN_AUTO_SYNC_BASE");
        let base = if base.is_empty() {
            let port = env.trimmed("PORT").parse().unwrap_or(8787);
            self_loopback_base_url(&env.trimmed("HOST"), port)
        } else {
            base.trim_end_matches('/').to_owned()
        };
        let key = [env.trimmed("VM2API_API_KEY"), env.trimmed("KIN_API_KEY")]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { http, base, key })
    }

    /// A redirect is already an answer, even if its destination refuses connections.
    pub(super) async fn ensure_offline(&self) -> Result<(), String> {
        let result = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?
            .get(format!("{}/health", self.base))
            .timeout(Duration::from_secs(2))
            .send()
            .await;
        let Err(error) = result else {
            return Err("a control plane is answering; run without --offline so that only it writes slot records".into());
        };
        if error.is_timeout() {
            return Err("control plane health check timed out; refusing offline writes".into());
        }
        let cause = std::iter::successors(std::error::Error::source(&error), |e| e.source())
            .find_map(|e| e.downcast_ref::<std::io::Error>());
        if error.is_connect()
            && cause.is_some_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused)
        {
            return Ok(());
        }
        let reason = match cause {
            Some(io) => io.to_string(),
            None => error.without_url().to_string(),
        };
        Err(format!(
            "cannot confirm control plane is offline ({reason}); refusing offline writes"
        ))
    }

    /// `/health`: `Ok(status)` when something answered.
    pub(super) async fn health(&self, timeout: Duration) -> Result<u16, String> {
        self.http
            .get(format!("{}/health", self.base))
            .timeout(timeout)
            .send()
            .await
            .map(|r| r.status().as_u16())
            .map_err(|e| e.to_string())
    }

    /// 200 only: a draining or starting gateway answers 503.
    pub(super) async fn wait_ready(&self, wait: Duration, poll: Duration) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let reason = match self.health(Duration::from_secs(2)).await {
                Ok(200) => return Ok(()),
                Ok(status) => format!("HTTP {status}"),
                Err(e) => e,
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(reason);
            }
            tokio::time::sleep(poll).await;
        }
    }

    /// A read whose caller looks at the status and headers itself.
    pub(super) async fn read(
        &self,
        path: &str,
        timeout: Duration,
    ) -> Result<reqwest::Response, String> {
        self.http
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.key)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| format!("request failed: {e}"))
    }

    /// Status and body of a read, whatever the status.
    pub(super) async fn get(&self, path: &str, timeout: Duration) -> Result<(u16, Value), String> {
        let response = self.read(path, timeout).await?;
        let status = response.status().as_u16();
        Ok((status, response.json().await.unwrap_or(Value::Null)))
    }

    pub(super) async fn post(
        &self,
        path: &str,
        body: &Value,
        timeout: Duration,
    ) -> Result<Value, ApiError> {
        let response = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.key)
            .timeout(timeout)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                ApiError::Unanswered(if e.is_timeout() {
                    format!("no answer after {} s", timeout.as_secs())
                } else {
                    format!("request failed: {e}")
                })
            })?;
        let status = response.status().as_u16();
        let mut reply: Value = response
            .json()
            .await
            .map_err(|e| ApiError::Unanswered(format!("unreadable reply (HTTP {status}): {e}")))?;
        // Any 2xx, as Node's `response.ok`: a background job is receipted with 202.
        if (200..300).contains(&status) && reply.get("data").is_some_and(Value::is_object) {
            return Ok(reply["data"].take());
        }
        let text = |k: &str| reply["error"][k].as_str().unwrap_or("").to_owned();
        let (code, message) = (text("code"), text("message"));
        Err(ApiError::Refused {
            status,
            code,
            message,
            data: reply["data"].take(),
        })
    }
}
