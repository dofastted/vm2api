use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

pub use vm2_gemini_admin::prefs::SettingsKv;

#[derive(Default)]
pub struct MemorySettingsKv {
    rows: Mutex<Map<String, Value>>,
}

impl MemorySettingsKv {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(rows: Map<String, Value>) -> Self {
        Self {
            rows: Mutex::new(rows),
        }
    }

    pub fn snapshot(&self) -> Map<String, Value> {
        self.rows.lock().clone()
    }
}

impl SettingsKv for MemorySettingsKv {
    fn get(&self, key: &str) -> Option<Value> {
        self.rows.lock().get(key).cloned()
    }
    fn set(&self, key: &str, value: &Value) {
        self.rows.lock().insert(key.to_owned(), value.clone());
    }
}

enum Write {
    Set(String, Value),
    Barrier(oneshot::Sender<()>),
}

/// In-memory cache with an ordered async PG writer; standby must call `reload` on leader takeover.
pub struct PgSettingsKv {
    store: vm2_store::Store,
    keys: Vec<String>,
    rows: Mutex<Map<String, Value>>,
    tx: mpsc::UnboundedSender<Write>,
}

impl PgSettingsKv {
    pub async fn load(
        store: vm2_store::Store,
        keys: &[&str],
    ) -> Result<Arc<Self>, vm2_store::error::StoreError> {
        let (tx, mut rx) = mpsc::unbounded_channel::<Write>();
        let kv = Arc::new(Self {
            store: store.clone(),
            keys: keys.iter().map(|k| (*k).to_owned()).collect(),
            rows: Mutex::new(Map::new()),
            tx,
        });
        kv.reload().await?;
        tokio::spawn(async move {
            let repo = store.settings();
            while let Some(w) = rx.recv().await {
                match w {
                    Write::Set(key, value) => {
                        if let Err(e) = repo.set(&key, &value).await {
                            tracing::warn!(key = %key, error = %e, "[settings] persist failed");
                        }
                    }
                    Write::Barrier(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Ok(kv)
    }

    pub async fn reload(&self) -> Result<(), vm2_store::error::StoreError> {
        let repo = self.store.settings();
        let mut fresh = Map::new();
        for k in &self.keys {
            if let Some(v) = repo.get(k).await? {
                fresh.insert(k.clone(), v);
            }
        }
        *self.rows.lock() = fresh;
        Ok(())
    }

    pub async fn flush(&self) {
        let (done, wait) = oneshot::channel();
        if self.tx.send(Write::Barrier(done)).is_ok() {
            let _ = wait.await;
        }
    }
}

impl SettingsKv for PgSettingsKv {
    fn get(&self, key: &str) -> Option<Value> {
        self.rows.lock().get(key).cloned()
    }
    fn set(&self, key: &str, value: &Value) {
        self.rows.lock().insert(key.to_owned(), value.clone());
        let _ = self.tx.send(Write::Set(key.to_owned(), value.clone()));
    }
}
