pub(crate) mod http;
pub(crate) mod pg;
pub(crate) mod ws;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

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
