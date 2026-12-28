//! Background upstream release tracker for `routing.compatibility.client_version_gate`.
//!
//! Periodically polls the official Claude Code CLI (GCS primary, npm fallback) and Claude Desktop
//! (macOS `RELEASES.json` primary, Windows `RELEASES` fallback) feeds off the request hot path and
//! updates the shared [`vm2_admission::ClientReleaseStore`] read by `Vm2RiskEngine` and the panel
//! `/api/panel/client-releases*` endpoints.

use gateway_risk::client_release_guard::{
    CLAUDE_CLI_GCS_URL, CLAUDE_CLI_NPM_URL, CLAUDE_DESKTOP_DARWIN_URL, CLAUDE_DESKTOP_WIN_URL,
    ClientReleaseStore, ClientVersionGateConfig, DEFAULT_REFRESH_MINUTES, ReleaseSnapshot,
    build_client_releases_payload, parse_claude_cli_gcs_body, parse_claude_cli_npm_body,
    parse_claude_desktop_darwin_body, parse_claude_desktop_win_body,
};
use reqwest::Client;
use serde_json::Value;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tracing::warn;

const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
const TRACKER_USER_AGENT: &str = "vm2api-client-release-tracker/1.0";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Shared release tracker coordinating single-flight upstream fetches and background schedule state.
pub struct ClientReleaseTracker {
    store: Arc<ClientReleaseStore>,
    client: Client,
    refresh_lock: Mutex<()>,
    refresh_minutes: AtomicU64,
    last_refresh_attempt_ms: AtomicI64,
}

impl ClientReleaseTracker {
    pub fn new(store: Arc<ClientReleaseStore>) -> Self {
        let client = Client::builder()
            .timeout(FETCH_TIMEOUT)
            .user_agent(TRACKER_USER_AGENT)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            store,
            client,
            refresh_lock: Mutex::new(()),
            refresh_minutes: AtomicU64::new(DEFAULT_REFRESH_MINUTES),
            last_refresh_attempt_ms: AtomicI64::new(0),
        }
    }

    pub fn store(&self) -> &Arc<ClientReleaseStore> {
        &self.store
    }

    pub fn snapshot(&self) -> ReleaseSnapshot {
        self.store.snapshot()
    }

    pub fn panel_payload(&self, routing: &Value) -> Value {
        let snap = self.store.snapshot();
        build_client_releases_payload(Some(&snap), routing, now_ms())
    }

    pub fn set_refresh_minutes(&self, minutes: u64) {
        self.refresh_minutes
            .store(minutes.clamp(1, 1440), Ordering::Relaxed);
    }

    /// Triggered by `ProcessRoutingHooks::client_version_gate` on routing save.
    pub fn on_config_saved(self: &Arc<Self>, gate_cfg: &Value) {
        let parsed = ClientVersionGateConfig::from_value(Some(gate_cfg));
        self.set_refresh_minutes(parsed.refresh_minutes);
        if parsed.enabled && self.last_refresh_attempt_ms.load(Ordering::Relaxed) == 0 {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let this = Arc::clone(self);
                handle.spawn(async move {
                    let _ = this.refresh().await;
                });
            }
        }
    }

    /// Periodic tick called by the `client-release-tracker` leader job. Refreshes only when the
    /// configured interval (from `routing.compatibility.client_version_gate.refresh_minutes`) has
    /// elapsed or no refresh has been attempted yet.
    pub async fn maybe_refresh(&self, routing: &Value) -> bool {
        let cfg = ClientVersionGateConfig::from_routing(Some(routing));
        if !cfg.enabled {
            return false;
        }
        self.set_refresh_minutes(cfg.refresh_minutes);
        let interval_ms = (cfg.refresh_minutes as i64).saturating_mul(60_000);
        let last = self.last_refresh_attempt_ms.load(Ordering::Relaxed);
        let now = now_ms();
        if last > 0 && now.saturating_sub(last) < interval_ms {
            return false;
        }
        let _ = self.refresh().await;
        true
    }

    /// Single-flight immediate refresh of both official Claude CLI and Claude Desktop feeds.
    pub async fn refresh(&self) -> ReleaseSnapshot {
        let _guard = self.refresh_lock.lock().await;
        let client = self.client.clone();
        self.refresh_with(now_ms(), move |url: String| {
            let client = client.clone();
            async move {
                let resp = client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| format!("request failed: {e}"))?;
                let status = resp.status();
                if !status.is_success() {
                    return Err(format!("HTTP {}", status.as_u16()));
                }
                resp.text()
                    .await
                    .map_err(|e| format!("body read failed: {e}"))
            }
        })
        .await
    }

    /// Fetch both channels using an injected async HTTP fetcher (used directly by unit tests).
    pub async fn refresh_with<F, Fut>(&self, now_ms: i64, fetch_text: F) -> ReleaseSnapshot
    where
        F: Fn(String) -> Fut + Clone,
        Fut: Future<Output = Result<String, String>>,
    {
        self.last_refresh_attempt_ms
            .store(now_ms, Ordering::Relaxed);
        let (cli_res, desktop_res) = tokio::join!(
            fetch_claude_cli(fetch_text.clone()),
            fetch_claude_desktop(fetch_text),
        );

        match cli_res {
            Ok((version, source)) => self.store.apply_cli_ok(&version, source, now_ms),
            Err(err) => {
                warn!(error = %err, "[client-release-tracker] failed to fetch Claude CLI latest release");
                self.store.apply_cli_err(err, now_ms);
            }
        }

        match desktop_res {
            Ok((version, pub_date_ms, source)) => {
                self.store
                    .apply_desktop_ok(&version, pub_date_ms, source, now_ms);
            }
            Err(err) => {
                warn!(error = %err, "[client-release-tracker] failed to fetch Claude Desktop latest release");
                self.store.apply_desktop_err(err, now_ms);
            }
        }

        self.store.snapshot()
    }
}

async fn fetch_claude_cli<F, Fut>(fetch_text: F) -> Result<(String, &'static str), String>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let gcs_err = match fetch_text(CLAUDE_CLI_GCS_URL.to_owned()).await {
        Ok(body) => match parse_claude_cli_gcs_body(&body) {
            Some(ver) => return Ok((ver, "gcs")),
            None => "invalid semver from GCS".to_owned(),
        },
        Err(e) => e,
    };
    match fetch_text(CLAUDE_CLI_NPM_URL.to_owned()).await {
        Ok(body) => {
            let parsed: Value = serde_json::from_str(&body)
                .map_err(|e| format!("gcs: {gcs_err}; npm json: {e}"))?;
            match parse_claude_cli_npm_body(&parsed) {
                Some(ver) => Ok((ver, "npm")),
                None => Err(format!("gcs: {gcs_err}; npm: missing valid version")),
            }
        }
        Err(npm_err) => Err(format!("gcs: {gcs_err}; npm: {npm_err}")),
    }
}

async fn fetch_claude_desktop<F, Fut>(
    fetch_text: F,
) -> Result<(String, Option<i64>, &'static str), String>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let darwin_err = match fetch_text(CLAUDE_DESKTOP_DARWIN_URL.to_owned()).await {
        Ok(body) => match serde_json::from_str::<Value>(&body) {
            Ok(parsed) => match parse_claude_desktop_darwin_body(&parsed) {
                Some((ver, pub_date_ms)) => return Ok((ver, pub_date_ms, "darwin_releases")),
                None => "invalid currentRelease from darwin RELEASES.json".to_owned(),
            },
            Err(e) => format!("darwin json: {e}"),
        },
        Err(e) => e,
    };
    match fetch_text(CLAUDE_DESKTOP_WIN_URL.to_owned()).await {
        Ok(body) => match parse_claude_desktop_win_body(&body) {
            Some(ver) => Ok((ver, None, "win32_releases")),
            None => Err(format!(
                "darwin: {darwin_err}; win32: no nupkg version found"
            )),
        },
        Err(win_err) => Err(format!("darwin: {darwin_err}; win32: {win_err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disabled_gate_skips_periodic_refresh() {
        let tracker = ClientReleaseTracker::new(Arc::new(ClientReleaseStore::new()));
        // Hold the lock so even a regression cannot reach the network.
        let _guard = tracker.refresh_lock.lock().await;
        for routing in [
            serde_json::json!({}),
            serde_json::json!({"compatibility": {"client_version_gate": {"enabled": false}}}),
        ] {
            let attempted = tokio::time::timeout(
                std::time::Duration::from_millis(100),
                tracker.maybe_refresh(&routing),
            )
            .await
            .expect("disabled tick must not enter refresh");
            assert!(!attempted);
            assert_eq!(tracker.last_refresh_attempt_ms.load(Ordering::Relaxed), 0);
        }
    }

    #[tokio::test]
    async fn refresh_falls_back_from_primary_to_secondary_and_preserves_cache_on_error() {
        let store = Arc::new(ClientReleaseStore::new());
        let tracker = ClientReleaseTracker::new(Arc::clone(&store));
        let t0 = 1_766_534_400_000_i64;

        // Primary feeds succeed
        let s1 = tracker
            .refresh_with(t0, |url| async move {
                if url == CLAUDE_CLI_GCS_URL {
                    Ok("2.1.356\n".to_owned())
                } else if url == CLAUDE_DESKTOP_DARWIN_URL {
                    Ok(r#"{"currentRelease":"19.56993.0","releases":[{"version":"19.56993.0","updateTo":{"pub_date":"2026-12-23T00:00:00Z"}}]}"#.to_owned())
                } else {
                    Err("unexpected url".to_owned())
                }
            })
            .await;
        assert_eq!(s1.claude_cli.latest.as_deref(), Some("2.1.356"));
        assert_eq!(s1.claude_cli.source.as_deref(), Some("gcs"));
        assert_eq!(s1.claude_desktop.latest.as_deref(), Some("19.56993.0"));
        assert_eq!(s1.claude_desktop.source.as_deref(), Some("darwin_releases"));

        // Primary feeds fail -> secondary (npm & win32) bump versions & preserve previous
        let s2 = tracker
            .refresh_with(t0 + 60_000, |url| async move {
                if url == CLAUDE_CLI_GCS_URL || url == CLAUDE_DESKTOP_DARWIN_URL {
                    Err("HTTP 503".to_owned())
                } else if url == CLAUDE_CLI_NPM_URL {
                    Ok(r#"{"version":"2.1.357"}"#.to_owned())
                } else if url == CLAUDE_DESKTOP_WIN_URL {
                    Ok("sha AnthropicClaude-19.56994.1-full.nupkg 123\n".to_owned())
                } else {
                    Err("unexpected url".to_owned())
                }
            })
            .await;
        assert_eq!(s2.claude_cli.latest.as_deref(), Some("2.1.357"));
        assert_eq!(s2.claude_cli.previous.as_deref(), Some("2.1.356"));
        assert_eq!(s2.claude_cli.source.as_deref(), Some("npm"));
        assert_eq!(s2.claude_desktop.latest.as_deref(), Some("19.56994.1"));
        assert_eq!(s2.claude_desktop.previous.as_deref(), Some("19.56993.0"));
        assert_eq!(s2.claude_desktop.source.as_deref(), Some("win32_releases"));

        // All feeds fail -> last known versions stay intact while last_error is recorded
        let s3 = tracker
            .refresh_with(t0 + 120_000, |_url| async move {
                Err("network unreachable".to_owned())
            })
            .await;
        assert_eq!(s3.claude_cli.latest.as_deref(), Some("2.1.357"));
        assert!(s3.claude_cli.last_error.is_some());
        assert_eq!(s3.claude_desktop.latest.as_deref(), Some("19.56994.1"));
        assert!(s3.claude_desktop.last_error.is_some());
    }
}
