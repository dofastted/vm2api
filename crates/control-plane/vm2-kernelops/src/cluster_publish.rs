//! The production [`crate::subhost::ClusterPublisher`]: `publishClusterSubscription(projectRoot,
//! vm, null, { force })` (cluster/crag-subscription-files.mjs:44) = vm2-cluster's
//! `crag_publish::Publications::publish` over the node's SSH session, with the files from
//! `readCragClusterSubscription` (vm/crag-license.mjs:999: only a non-KVM node slot; vm2-crag
//! `FsLicense::read_subscription_files`).

use crate::remote_grant::NodeSessions;
use serde_json::Value;
use std::sync::Arc;
use vm2_cluster::crag_publish::{Publications, SubscriptionFiles};
use vm2_cluster::remote_fs::{NameRng, OsRng};
use vm2_crag::CragResult;
use vm2_crag::subscription::BoxFut;

/// `readCragClusterSubscription(projectRoot, vm)`.
pub trait ClusterFiles: Send + Sync {
    fn files(&self, vm: &Value) -> CragResult<Option<Value>>;
}

impl ClusterFiles for vm2_crag::license::slot::FsLicense {
    fn files(&self, vm: &Value) -> CragResult<Option<Value>> {
        let node = vm
            .get("node_id")
            .is_some_and(|v| vm2_crag::js::truthy(Some(v)));
        if !node || vm2_crag::subscription::is_kvm_runtime(vm) {
            return Ok(None);
        }
        self.read_subscription_files(vm)
    }
}

pub struct ClusterSubscriptionPublisher {
    pub sessions: Arc<dyn NodeSessions>,
    pub publications: Arc<Publications>,
    pub files: Arc<dyn ClusterFiles>,
    pub rng: Arc<dyn NameRng>,
}

impl ClusterSubscriptionPublisher {
    pub fn new(sessions: Arc<dyn NodeSessions>, files: Arc<dyn ClusterFiles>) -> Self {
        Self {
            sessions,
            publications: Publications::new(),
            files,
            rng: Arc::new(OsRng),
        }
    }
}

fn to_files(v: &Value) -> Option<SubscriptionFiles> {
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    Some(SubscriptionFiles {
        device: s("device")?,
        permit: s("permit")?,
        host_id: s("hostId")?,
        entitlement: s("entitlement")?,
    })
}

impl crate::subhost::ClusterPublisher for ClusterSubscriptionPublisher {
    fn publish<'a>(&'a self, vm: &'a Value, force: bool) -> BoxFut<'a, CragResult<bool>> {
        Box::pin(async move {
            let node = vm
                .get("node_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let (session, slot_root, owner) = self
                .sessions
                .session(node, vm)
                .await
                .map_err(|code| vm2_crag::CragError::new(&code, 503))?;
            let files = self.files.files(vm)?.as_ref().and_then(to_files);
            self.publications
                .publish(
                    session.as_ref(),
                    self.rng.as_ref(),
                    &slot_root,
                    owner,
                    files.as_ref(),
                    force,
                )
                .await
                .map_err(|e| vm2_crag::CragError::new(&e.code, e.status))
        })
    }
}
