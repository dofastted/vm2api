use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use vm2_slotjobs::misc::CatalogPort;
use vm2_slotjobs::world::BoxFut;

pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";
pub const MODELS_DEV_TIMEOUT: Duration = Duration::from_secs(30);
pub const MODELS_DEV_MAX_BYTES: usize = 64 * 1024 * 1024;

const TOO_LARGE: &str = "models.dev response exceeds 64 MiB";
const TIMEOUT: &str = "The operation was aborted due to timeout";

async fn fetch_inner(client: &reqwest::Client, url: &str, max: usize) -> Result<Value, String> {
    let mut res = client
        .get(url)
        .send()
        .await
        .map_err(|_| "fetch failed".to_string())?;
    let status = res.status();
    if !status.is_success() {
        return Err(format!("models.dev HTTP {}", status.as_u16()));
    }
    let declared = res
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok());
    if declared.is_some_and(|n| n > max as f64) {
        return Err(TOO_LARGE.into());
    }
    let mut body: Vec<u8> = Vec::new();
    loop {
        match res.chunk().await {
            Ok(Some(c)) => {
                if body.len() + c.len() > max {
                    return Err(TOO_LARGE.into());
                }
                body.extend_from_slice(&c);
            }
            Ok(None) => break,
            Err(_) => return Err("terminated".into()),
        }
    }
    let text = String::from_utf8_lossy(&body);
    serde_json::from_str(&text).map_err(|_| "models.dev invalid JSON".to_string())
}

pub async fn fetch_models_dev(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    max: usize,
) -> Result<Value, String> {
    match tokio::time::timeout(timeout, fetch_inner(client, url, max)).await {
        Ok(r) => r,
        Err(_) => Err(TIMEOUT.into()),
    }
}

pub type ApplyModelsDev =
    Arc<dyn Fn(Result<Value, String>) -> BoxFut<'static, Value> + Send + Sync>;
pub type UpstreamSync = Arc<dyn Fn() -> BoxFut<'static, Value> + Send + Sync>;

pub struct CatalogSync {
    pub client: reqwest::Client,
    pub url: String,
    pub timeout: Duration,
    pub max_bytes: usize,
    pub apply: ApplyModelsDev,
    pub claude: Option<UpstreamSync>,
    pub gemini: Option<UpstreamSync>,
    pub log: Arc<dyn Fn(Value) + Send + Sync>,
}

impl CatalogSync {
    pub fn new(apply: ApplyModelsDev) -> Self {
        Self {
            client: reqwest::Client::new(),
            url: MODELS_DEV_URL.into(),
            timeout: MODELS_DEV_TIMEOUT,
            max_bytes: MODELS_DEV_MAX_BYTES,
            apply,
            claude: None,
            gemini: None,
            log: Arc::new(|e| tracing::info!(target: "catalog-monitor", "{e}")),
        }
    }

    pub async fn models_dev(&self) -> Value {
        let fetched = fetch_models_dev(&self.client, &self.url, self.timeout, self.max_bytes).await;
        (self.apply)(fetched).await
    }

    fn job_status(out: &Value) -> Value {
        match out.get("status") {
            Some(s) if !s.is_null() => s.clone(),
            _ => json!(if out.get("ok") == Some(&Value::Bool(false)) {
                "error"
            } else {
                "ok"
            }),
        }
    }

    fn log_job(&self, job: &str, out: &Value) {
        (self.log)(json!({ "event": "catalog-sync", "job": job, "status": Self::job_status(out) }));
    }
}

impl CatalogPort for CatalogSync {
    fn sync_models_dev<'a>(&'a self) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let out = self.models_dev().await;
            self.log_job("models.dev", &out);
        })
    }

    fn sync_upstream<'a>(&'a self) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let claude = match &self.claude {
                Some(f) => f().await,
                None => json!({ "status": "unwired" }),
            };
            if let Some(g) = &self.gemini {
                let _ = g().await;
            }
            self.log_job("upstream", &claude);
        })
    }
}
