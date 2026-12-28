pub(crate) mod http;
#[cfg(unix)]
pub(crate) mod node;
pub(crate) mod pg;
pub(crate) mod ws;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Codex ranks by weekly reset. Keep both samples well inside their daily tiers.
pub(crate) fn codex_weekly_order(
    now_ms: u64,
    first: &str,
    second: &str,
) -> Vec<scheduler_proto::NodeTelemetryUpdate> {
    [(first, 12), (second, 132)]
        .into_iter()
        .map(|(key, hours)| scheduler_proto::NodeTelemetryUpdate {
            node_key: key.into(),
            codex_weight_reset_7d_at_ms: Some(now_ms + hours * 3_600_000),
            ..Default::default()
        })
        .collect()
}

// Host-managed Gemini nodes stay in initializing until their first successful model test.
pub(crate) fn seed_gemini_model_test(
    engine: &scheduler_core::SchedulerEngine,
    node_key: &str,
    model: &str,
) {
    let result = engine.observe_health(scheduler_proto::HealthObserveRequest {
        node_key: node_key.into(),
        source: "model_test".into(),
        http_status: Some(200),
        raw_json: Some(serde_json::json!({"model": model})),
        ..Default::default()
    });
    assert!(result.ok, "Gemini model test for {node_key}: {result:?}");
}

/// RPM counts per wall-clock minute, and the gateway reads the system clock. Wait out a nearly
/// finished minute so the requests that follow are counted together.
pub(crate) async fn wait_for_fresh_rpm_window() {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let left_ms = 60_000 - now_ms % 60_000;
    if left_ms < 15_000 {
        tokio::time::sleep(std::time::Duration::from_millis(left_ms + 100)).await;
    }
}

pub(crate) struct TempDir {
    pub(crate) path: PathBuf,
}

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "kin-gw-e2e-{prefix}-{}-{nanos}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
