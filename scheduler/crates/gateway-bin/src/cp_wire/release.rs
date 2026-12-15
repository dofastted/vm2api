//! Online GitHub release & changelog checker (`GitHubReleaseSource`) and live Redis L2 cache
//! metrics provider (`GatewayCacheMetricsProvider`) for `/api/panel/database/metrics`.
//!
//! - `GitHubReleaseSource` implements `vm2_panel::handlers::release::ReleaseSource`, matching
//!   `src/lib/admin/release.mjs` (`fetchLatestRelease` with 5-minute TTL cache and 8s timeout).
//!   Host self-update (`POST /api/panel/update`) is intentionally deferred in Wave 4B and returns
//!   `UpgradeStart::Deferred` advising host-side `deploy/install.sh` or blue-green upgrade scripts.
//! - `GatewayCacheMetricsProvider` implements `vm2_panel::swr::CacheMetricsProvider`, merging
//!   `gateway_store.cache.metrics_snapshot(true)` + live `ping_redis()` with `PanelCache` SWR
//!   counters so `GET /api/panel/database/metrics` reports authoritative Redis L2 status/counters.

use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use vm2_panel::handlers::release::{
    GITHUB_REPO, LatestRelease, ReleaseSource, UpgradeStart, normalize_tag, normalize_version,
};
use vm2_panel::swr::CacheMetricsProvider;

const DEFAULT_CACHE_MS: u64 = 5 * 60 * 1000;
const GITHUB_TIMEOUT_MS: u64 = 8_000;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Default)]
struct ReleaseCache {
    at_ms: u64,
    value: Option<Value>,
    error: Option<String>,
}

/// Online GitHub Releases checker (`src/lib/admin/release.mjs` `fetchLatestRelease`) with 5-minute
/// TTL cache; defers in-container Docker self-update in favour of host upgrade scripts.
pub struct GitHubReleaseSource {
    client: Client,
    api_url: String,
    github_token: Option<String>,
    cache: Mutex<ReleaseCache>,
}

impl GitHubReleaseSource {
    pub fn from_env(env: &vm2_core::EnvMap) -> Arc<Self> {
        let api_url = env
            .get("VM2API_RELEASE_API_URL")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest")
            });
        let github_token = env
            .get("GITHUB_TOKEN")
            .or_else(|| env.get("VM2API_GITHUB_TOKEN"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let client = Client::builder()
            .timeout(Duration::from_millis(GITHUB_TIMEOUT_MS))
            .build()
            .unwrap_or_else(|_| Client::new());
        Arc::new(Self {
            client,
            api_url,
            github_token,
            cache: Mutex::new(ReleaseCache::default()),
        })
    }

    /// `publicRelease(payload)` (`src/lib/admin/release.mjs:249-262`).
    fn public_release(payload: &Value) -> Option<Value> {
        let obj = payload.as_object()?;
        let tag_raw = obj
            .get("tag_name")
            .or_else(|| obj.get("tag"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let version = normalize_version(tag_raw);
        if version.is_empty() {
            return None;
        }
        let tag = normalize_tag(&version);
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("vm2api {version}"));
        let html_url = obj
            .get("html_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("https://github.com/{GITHUB_REPO}/releases/tag/{tag}"));
        let published_at = obj
            .get("published_at")
            .or_else(|| obj.get("created_at"))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null);
        let notes = obj
            .get("body")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        Some(json!({
            "version": version,
            "tag": tag,
            "name": name,
            "html_url": html_url,
            "published_at": published_at,
            "notes": notes,
        }))
    }
}

#[async_trait]
impl ReleaseSource for GitHubReleaseSource {
    async fn latest(&self, cache_ms: Option<u64>) -> LatestRelease {
        let ttl = cache_ms.unwrap_or(DEFAULT_CACHE_MS);
        let ts = now_ms();
        {
            let guard = self.cache.lock().await;
            if guard.value.is_some()
                && guard.error.is_none()
                && ttl > 0
                && ts.saturating_sub(guard.at_ms) < ttl
            {
                return LatestRelease {
                    release: guard.value.clone(),
                    error: None,
                };
            }
        }

        let mut req = self
            .client
            .get(&self.api_url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "vm2api-release-check")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(ref token) = self.github_token {
            req = req.header("Authorization", format!("Bearer {token}"));
        }

        let outcome = match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                if !status.is_success() {
                    Err(format!("github_http_{}", status.as_u16()))
                } else {
                    match resp.json::<Value>().await {
                        Ok(payload) => match Self::public_release(&payload) {
                            Some(release) => Ok(release),
                            None => Err("github_empty".to_owned()),
                        },
                        Err(e) => Err(e.to_string()),
                    }
                }
            }
            Err(e) => Err(e.to_string()),
        };

        let mut guard = self.cache.lock().await;
        match outcome {
            Ok(release) => {
                guard.at_ms = now_ms();
                guard.value = Some(release.clone());
                guard.error = None;
                LatestRelease {
                    release: Some(release),
                    error: None,
                }
            }
            Err(err) => {
                guard.at_ms = 0;
                guard.error = Some(err.clone());
                LatestRelease {
                    release: guard.value.clone(),
                    error: Some(err),
                }
            }
        }
    }

    async fn upgrade_status(&self) -> Option<Value> {
        None
    }

    async fn start_upgrade(&self, target: &str, command: &str) -> UpgradeStart {
        let target_label = if target.is_empty() { "latest" } else { target };
        let message = format!(
            "Rust 控制面已暂缓面板内 Docker 自更新（目标版本 {target_label}）；请在宿主机使用 deploy/install.sh 或蓝绿发版脚本执行升级：{command}"
        );
        UpgradeStart::Deferred { message }
    }
}

/// Live cache metrics provider reading `GatewayCache` (single or dual Redis L2) and merging
/// `PanelCache` SWR metrics for `GET /api/panel/database/metrics`.
pub struct GatewayCacheMetricsProvider {
    pub cache: Arc<gateway_store::GatewayCache>,
    pub pg_notify_active: bool,
}

#[async_trait]
impl CacheMetricsProvider for GatewayCacheMetricsProvider {
    async fn metrics(&self, panel_metrics: &Value) -> Value {
        let ping = self.cache.ping_redis().await;
        let mut out = match self.cache.metrics_snapshot(self.pg_notify_active) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        if let Some((ok, ms)) = ping {
            out.insert("redis_ping_ok".into(), Value::Bool(ok));
            out.insert(
                "redis_ping_ms".into(),
                ms.map(Value::from).unwrap_or(Value::Null),
            );
        }
        if let Some(pm) = panel_metrics.as_object() {
            for k in ["singleflight_coalesced", "swr_stale_hits", "swr_refreshes"] {
                if let Some(v) = pm.get(k) {
                    out.insert(k.into(), v.clone());
                }
            }
            if let Some(panel_l1) = pm.get("l1") {
                out.insert("panel_l1".into(), panel_l1.clone());
            }
        }
        Value::Object(out)
    }
}
