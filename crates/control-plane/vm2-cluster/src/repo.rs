//! What the manager needs from `cluster_nodes` / `cluster_node_direct_links`
//! (`db/repos/cluster-nodes-repo.mjs`). Production: [`crate::store_repo`] over
//! vm2-store's `ClusterNodesRepo`; tests: [`MemoryRepo`].

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::direct::GateLink;
use crate::error::{ClusterError, ClusterResult};
use crate::ssh::session::BoxFut;

/// A stored node (public columns, `{ ...row }`).
#[derive(Clone, Debug, PartialEq)]
pub struct NodeRecord(pub Map<String, Value>);

impl NodeRecord {
    fn s(&self, k: &str) -> String {
        self.0
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }
    pub fn id(&self) -> String {
        self.s("id")
    }
    pub fn host(&self) -> String {
        self.s("host")
    }
    pub fn port(&self) -> u16 {
        self.0.get("port").and_then(Value::as_u64).unwrap_or(22) as u16
    }
    pub fn username(&self) -> String {
        self.s("username")
    }
    pub fn auth_type(&self) -> String {
        self.s("auth_type")
    }
    pub fn host_key_sha256(&self) -> Option<String> {
        Some(self.s("host_key_sha256")).filter(|s| !s.is_empty())
    }
    pub fn jump_node_id(&self) -> Option<String> {
        Some(self.s("jump_node_id")).filter(|s| !s.is_empty())
    }
    pub fn updated_at(&self) -> String {
        self.s("updated_at")
    }
}

/// `getSecrets(id)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NodeSecrets {
    pub password: Option<String>,
    pub private_key: Option<String>,
    pub passphrase: Option<String>,
}

/// The normalized node of `parseNodeInput` + id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NodeSpec {
    pub id: String,
    pub label: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_type: String,
    pub password: Option<String>,
    pub private_key: Option<String>,
    pub passphrase: Option<String>,
    pub jump_node_id: Option<String>,
    pub host_key_sha256: Option<String>,
    pub host_key_alg: Option<String>,
}

pub trait NodeRepo: Send + Sync {
    fn list(&self) -> BoxFut<'_, ClusterResult<Vec<NodeRecord>>>;
    fn get<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Option<NodeRecord>>>;
    fn secrets<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Option<NodeSecrets>>>;
    fn find_by_endpoint<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        user: &'a str,
    ) -> BoxFut<'a, ClusterResult<Option<String>>>;
    fn dependents_of<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Vec<String>>>;
    fn insert<'a>(&'a self, spec: &'a NodeSpec) -> BoxFut<'a, ClusterResult<NodeRecord>>;
    fn remove<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<()>>;
    fn platform<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Option<String>>>;
    fn set_platform<'a>(&'a self, id: &'a str, platform: &'a str) -> BoxFut<'a, ClusterResult<()>>;
    fn direct_link<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Option<GateLink>>>;
    fn set_direct_link<'a>(
        &'a self,
        id: &'a str,
        address: &'a str,
        port: u16,
        token: &'a str,
    ) -> BoxFut<'a, ClusterResult<()>>;
    fn set_direct_link_cert<'a>(
        &'a self,
        id: &'a str,
        cert: Option<&'a str>,
    ) -> BoxFut<'a, ClusterResult<()>>;
    fn pin_gate_cert<'a>(
        &'a self,
        id: &'a str,
        expected: &'a GateLink,
        cert: &'a str,
        current: &'a (dyn Fn() -> bool + Sync),
    ) -> BoxFut<'a, ClusterResult<bool>> {
        Box::pin(async move {
            if self.direct_link(id).await?.as_ref() != Some(expected) || !current() {
                return Ok(false);
            }
            self.set_direct_link_cert(id, Some(cert)).await?;
            Ok(true)
        })
    }
    fn clear_direct_link<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<()>>;
    /// `update(id, spec, expectedUpdatedAt)`: connection fields + credentials, optimistic
    /// (`None` = the row changed meanwhile). A unique-endpoint clash is 409 `node_exists`.
    fn update<'a>(
        &'a self,
        id: &'a str,
        spec: &'a NodeSpec,
        expected_updated_at: &'a str,
    ) -> BoxFut<'a, ClusterResult<Option<NodeRecord>>>;
    /// `updateLabel(id, label, expectedUpdatedAt)`.
    fn update_label<'a>(
        &'a self,
        id: &'a str,
        label: &'a str,
        expected_updated_at: &'a str,
    ) -> BoxFut<'a, ClusterResult<Option<NodeRecord>>>;
}

/// Record, secrets, stored platform.
type MemNode = (NodeRecord, NodeSecrets, Option<String>);

/// In-memory repo (tests, the throwaway test node).
#[derive(Default)]
pub struct MemoryRepo {
    nodes: Mutex<BTreeMap<String, MemNode>>,
    links: Mutex<BTreeMap<String, GateLink>>,
    clock: Mutex<i64>,
}

impl MemoryRepo {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    fn now(&self) -> String {
        let mut g = self.clock.lock();
        *g += 1;
        vm2_slot::util::iso_from_ms(1_765_000_000_000 + *g)
    }
}

impl NodeRepo for MemoryRepo {
    fn list(&self) -> BoxFut<'_, ClusterResult<Vec<NodeRecord>>> {
        let v = self.nodes.lock().values().map(|n| n.0.clone()).collect();
        Box::pin(async move { Ok(v) })
    }
    fn get<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
        let v = self.nodes.lock().get(id).map(|n| n.0.clone());
        Box::pin(async move { Ok(v) })
    }
    fn secrets<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Option<NodeSecrets>>> {
        let v = self.nodes.lock().get(id).map(|n| n.1.clone());
        Box::pin(async move { Ok(v) })
    }
    fn find_by_endpoint<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        user: &'a str,
    ) -> BoxFut<'a, ClusterResult<Option<String>>> {
        let v = self
            .nodes
            .lock()
            .values()
            .find(|n| n.0.host() == host && n.0.port() == port && n.0.username() == user)
            .map(|n| n.0.id());
        Box::pin(async move { Ok(v) })
    }
    fn dependents_of<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Vec<String>>> {
        let v = self
            .nodes
            .lock()
            .values()
            .filter(|n| n.0.jump_node_id().as_deref() == Some(id))
            .map(|n| n.0.id())
            .collect();
        Box::pin(async move { Ok(v) })
    }
    fn insert<'a>(&'a self, s: &'a NodeSpec) -> BoxFut<'a, ClusterResult<NodeRecord>> {
        let now = self.now();
        let rec = NodeRecord(
            json!({
                "id": s.id, "label": s.label, "host": s.host, "port": s.port, "username": s.username,
                "auth_type": s.auth_type, "host_key_alg": s.host_key_alg.clone().unwrap_or_else(|| "unknown".into()),
                "host_key_sha256": s.host_key_sha256, "jump_node_id": s.jump_node_id,
                "created_at": now, "updated_at": now,
            })
            .as_object()
            .cloned()
            .unwrap_or_default(),
        );
        let secrets = NodeSecrets {
            password: s.password.clone(),
            private_key: s.private_key.clone(),
            passphrase: s.passphrase.clone(),
        };
        let r = {
            let mut g = self.nodes.lock();
            if g.contains_key(&s.id) {
                Err(ClusterError::new(409, "node_exists", "该主机与用户已接入"))
            } else {
                g.insert(s.id.clone(), (rec.clone(), secrets, None));
                Ok(rec)
            }
        };
        Box::pin(async move { r })
    }
    fn update<'a>(
        &'a self,
        id: &'a str,
        spec: &'a NodeSpec,
        expected_updated_at: &'a str,
    ) -> BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
        let now = self.now();
        let r = {
            let mut g = self.nodes.lock();
            let clash = g.values().any(|n| {
                n.0.id() != id
                    && n.0.host() == spec.host
                    && n.0.port() == spec.port
                    && n.0.username() == spec.username
            });
            match g.get_mut(id) {
                _ if clash => Err(ClusterError::new(409, "node_exists", "该主机与用户已接入")),
                Some(n) if n.0.updated_at() == expected_updated_at => {
                    let o = &mut n.0.0;
                    o.insert("label".into(), json!(spec.label));
                    o.insert("host".into(), json!(spec.host));
                    o.insert("port".into(), json!(spec.port));
                    o.insert("username".into(), json!(spec.username));
                    o.insert("auth_type".into(), json!(spec.auth_type));
                    o.insert("updated_at".into(), json!(now));
                    n.1 = NodeSecrets {
                        password: spec.password.clone(),
                        private_key: spec.private_key.clone(),
                        passphrase: spec.passphrase.clone(),
                    };
                    Ok(Some(n.0.clone()))
                }
                _ => Ok(None),
            }
        };
        Box::pin(async move { r })
    }
    fn update_label<'a>(
        &'a self,
        id: &'a str,
        label: &'a str,
        expected_updated_at: &'a str,
    ) -> BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
        let now = self.now();
        let r = match self.nodes.lock().get_mut(id) {
            Some(n) if n.0.updated_at() == expected_updated_at => {
                n.0.0.insert("label".into(), json!(label));
                n.0.0.insert("updated_at".into(), json!(now));
                Some(n.0.clone())
            }
            _ => None,
        };
        Box::pin(async move { Ok(r) })
    }
    fn remove<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<()>> {
        self.nodes.lock().remove(id);
        self.links.lock().remove(id);
        Box::pin(async { Ok(()) })
    }
    fn platform<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Option<String>>> {
        let v = self.nodes.lock().get(id).and_then(|n| n.2.clone());
        Box::pin(async move { Ok(v) })
    }
    fn set_platform<'a>(&'a self, id: &'a str, platform: &'a str) -> BoxFut<'a, ClusterResult<()>> {
        if let Some(n) = self.nodes.lock().get_mut(id) {
            n.2 = Some(platform.to_string());
        }
        Box::pin(async { Ok(()) })
    }
    fn direct_link<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Option<GateLink>>> {
        let v = self.links.lock().get(id).cloned();
        Box::pin(async move { Ok(v) })
    }
    fn set_direct_link<'a>(
        &'a self,
        id: &'a str,
        address: &'a str,
        port: u16,
        token: &'a str,
    ) -> BoxFut<'a, ClusterResult<()>> {
        let mut g = self.links.lock();
        let cert = g.get(id).and_then(|l| l.cert_sha256.clone());
        g.insert(
            id.to_string(),
            GateLink {
                address: address.into(),
                port,
                token: token.into(),
                cert_sha256: cert,
            },
        );
        Box::pin(async { Ok(()) })
    }
    fn set_direct_link_cert<'a>(
        &'a self,
        id: &'a str,
        cert: Option<&'a str>,
    ) -> BoxFut<'a, ClusterResult<()>> {
        if let Some(l) = self.links.lock().get_mut(id) {
            l.cert_sha256 = cert.map(str::to_string);
        }
        Box::pin(async { Ok(()) })
    }
    fn clear_direct_link<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<()>> {
        self.links.lock().remove(id);
        Box::pin(async { Ok(()) })
    }
}
