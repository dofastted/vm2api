use gateway_store::CacheInvalidator;
use scheduler_daemon::router::CacheInvalidationSink;
use std::sync::Arc;

/// Bridges `gateway_store::CacheInvalidator` into `scheduler_daemon::router::CacheInvalidationSink`
/// without creating any dependency cycle between `scheduler-daemon` and `gateway-store`.
pub struct StoreCacheInvalidationSink {
    inner: Arc<dyn CacheInvalidator>,
}

impl StoreCacheInvalidationSink {
    pub fn new(inner: Arc<dyn CacheInvalidator>) -> Self {
        Self { inner }
    }
}

impl CacheInvalidationSink for StoreCacheInvalidationSink {
    fn invalidate_prefixes(&self, prefixes: &[String], reason: Option<&str>) -> usize {
        self.inner.invalidate_prefixes(prefixes, reason)
    }
}
