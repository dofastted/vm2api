//! [`NodeRepo`] over vm2-store's `ClusterNodesRepo` (PG `cluster_nodes` /
//! `cluster_node_direct_links`; secrets decrypted only through `get_secrets`). Every write
//! publishes its cache invalidation like the other vm2-store callers.

use serde_json::Value;
use vm2_store::Store;
use vm2_store::repos::cluster_nodes::{ClusterNodeInput, CreatedBy};

use crate::direct::GateLink;
use crate::error::{ClusterError, ClusterResult};
use crate::repo::{NodeRecord, NodeRepo, NodeSecrets, NodeSpec};
use crate::ssh::session::BoxFut;

pub struct StoreRepo {
    store: Store,
    /// `created_by` of nodes added through this repo (the panel fills it per request).
    pub created_by: Option<CreatedBy>,
}

impl StoreRepo {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            created_by: None,
        }
    }
}

fn db(e: vm2_store::error::StoreError) -> ClusterError {
    let msg = e.to_string();
    if msg.contains("cluster_nodes")
        && (msg.contains("unique") || msg.contains("UNIQUE") || msg.contains("duplicate"))
    {
        return ClusterError::new(409, "node_exists", "该主机与用户已接入");
    }
    ClusterError::new(500, "cluster_store_failed", msg)
}

impl NodeRepo for StoreRepo {
    fn list(&self) -> BoxFut<'_, ClusterResult<Vec<NodeRecord>>> {
        Box::pin(async move {
            Ok(self
                .store
                .cluster_nodes()
                .list(true, false)
                .await
                .map_err(db)?
                .into_iter()
                .map(NodeRecord)
                .collect())
        })
    }
    fn get<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
        Box::pin(async move {
            Ok(self
                .store
                .cluster_nodes()
                .get(id)
                .await
                .map_err(db)?
                .map(NodeRecord))
        })
    }
    fn secrets<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Option<NodeSecrets>>> {
        Box::pin(async move {
            Ok(self
                .store
                .cluster_nodes()
                .get_secrets(id)
                .await
                .map_err(db)?
                .map(|s| NodeSecrets {
                    password: s.password,
                    private_key: s.private_key,
                    passphrase: s.passphrase,
                }))
        })
    }
    fn find_by_endpoint<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        user: &'a str,
    ) -> BoxFut<'a, ClusterResult<Option<String>>> {
        Box::pin(async move {
            self.store
                .cluster_nodes()
                .find_by_endpoint(host, i32::from(port), user)
                .await
                .map_err(db)
        })
    }
    fn dependents_of<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Vec<String>>> {
        Box::pin(async move {
            self.store
                .cluster_nodes()
                .dependents_of(id)
                .await
                .map_err(db)
        })
    }
    fn insert<'a>(&'a self, s: &'a NodeSpec) -> BoxFut<'a, ClusterResult<NodeRecord>> {
        Box::pin(async move {
            let input = ClusterNodeInput {
                id: s.id.clone(),
                label: s.label.clone(),
                host: s.host.clone(),
                port: i32::from(s.port),
                username: s.username.clone(),
                auth_type: s.auth_type.clone(),
                password: s.password.clone(),
                private_key: s.private_key.clone(),
                passphrase: s.passphrase.clone(),
                host_key_alg: s.host_key_alg.clone().unwrap_or_else(|| "unknown".into()),
                host_key_sha256: s.host_key_sha256.clone().unwrap_or_default(),
                jump_node_id: s.jump_node_id.clone(),
                created_by: self.created_by.clone(),
            };
            let c = self
                .store
                .cluster_nodes()
                .insert(&input, None)
                .await
                .map_err(db)?;
            let row = c.publish(self.store.cache().as_ref());
            row.map(NodeRecord).ok_or_else(|| {
                ClusterError::new(500, "cluster_store_failed", "insert returned no row")
            })
        })
    }
    fn update<'a>(
        &'a self,
        id: &'a str,
        s: &'a NodeSpec,
        expected_updated_at: &'a str,
    ) -> BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
        Box::pin(async move {
            let input = ClusterNodeInput {
                id: id.to_string(),
                label: s.label.clone(),
                host: s.host.clone(),
                port: i32::from(s.port),
                username: s.username.clone(),
                auth_type: s.auth_type.clone(),
                password: s.password.clone(),
                private_key: s.private_key.clone(),
                passphrase: s.passphrase.clone(),
                host_key_alg: s.host_key_alg.clone().unwrap_or_default(),
                host_key_sha256: s.host_key_sha256.clone().unwrap_or_default(),
                jump_node_id: s.jump_node_id.clone(),
                created_by: None,
            };
            let c = match self
                .store
                .cluster_nodes()
                .update(id, &input, expected_updated_at)
                .await
            {
                Ok(c) => c,
                // The unique (host, port, username) index (`UNIQUE constraint failed` in Node).
                Err(e)
                    if e.to_string().contains("duplicate key")
                        || e.to_string().contains("unique") =>
                {
                    return Err(ClusterError::new(409, "node_exists", "该主机与用户已接入"));
                }
                Err(e) => return Err(db(e)),
            };
            Ok(c.publish(self.store.cache().as_ref()).map(NodeRecord))
        })
    }
    fn update_label<'a>(
        &'a self,
        id: &'a str,
        label: &'a str,
        expected_updated_at: &'a str,
    ) -> BoxFut<'a, ClusterResult<Option<NodeRecord>>> {
        Box::pin(async move {
            let c = self
                .store
                .cluster_nodes()
                .update_label(id, label, expected_updated_at)
                .await
                .map_err(db)?;
            Ok(c.publish(self.store.cache().as_ref()).map(NodeRecord))
        })
    }
    fn remove<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<()>> {
        Box::pin(async move {
            let c = self.store.cluster_nodes().remove(id).await.map_err(db)?;
            c.publish(self.store.cache().as_ref());
            Ok(())
        })
    }
    fn platform<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Option<String>>> {
        Box::pin(async move { self.store.cluster_nodes().platform(id).await.map_err(db) })
    }
    fn set_platform<'a>(&'a self, id: &'a str, platform: &'a str) -> BoxFut<'a, ClusterResult<()>> {
        Box::pin(async move {
            let c = self
                .store
                .cluster_nodes()
                .set_platform(id, platform)
                .await
                .map_err(db)?;
            c.publish(self.store.cache().as_ref());
            Ok(())
        })
    }
    fn direct_link<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<Option<GateLink>>> {
        Box::pin(async move {
            Ok(self
                .store
                .cluster_nodes()
                .get_direct_link(id)
                .await
                .map_err(db)?
                .map(|l| GateLink {
                    address: l.address,
                    port: u16::try_from(l.port).unwrap_or(0),
                    token: l.token.unwrap_or_default(),
                    cert_sha256: l.cert_sha256.flatten(),
                }))
        })
    }
    fn set_direct_link<'a>(
        &'a self,
        id: &'a str,
        address: &'a str,
        port: u16,
        token: &'a str,
    ) -> BoxFut<'a, ClusterResult<()>> {
        Box::pin(async move {
            let c = self
                .store
                .cluster_nodes()
                .set_direct_link(id, address, i32::from(port), token, None)
                .await
                .map_err(db)?;
            c.publish(self.store.cache().as_ref());
            Ok(())
        })
    }
    fn set_direct_link_cert<'a>(
        &'a self,
        id: &'a str,
        cert: Option<&'a str>,
    ) -> BoxFut<'a, ClusterResult<()>> {
        Box::pin(async move {
            let c = self
                .store
                .cluster_nodes()
                .set_direct_link_cert(id, cert)
                .await
                .map_err(db)?;
            c.publish(self.store.cache().as_ref());
            Ok(())
        })
    }
    fn pin_gate_cert<'a>(
        &'a self,
        id: &'a str,
        expected: &'a GateLink,
        cert: &'a str,
        current: &'a (dyn Fn() -> bool + Sync),
    ) -> BoxFut<'a, ClusterResult<bool>> {
        Box::pin(async move {
            let update = self
                .store
                .cluster_nodes()
                .pin_gate_cert(id, cert, |link| {
                    current()
                        && link.address == expected.address
                        && link.port == i64::from(expected.port)
                        && link.token.as_deref() == Some(expected.token.as_str())
                        && link.cert_sha256.as_ref().and_then(Option::as_ref)
                            == expected.cert_sha256.as_ref()
                })
                .await
                .map_err(db)?;
            let Some(c) = update else { return Ok(false) };
            c.publish(self.store.cache().as_ref());
            Ok(true)
        })
    }
    fn clear_direct_link<'a>(&'a self, id: &'a str) -> BoxFut<'a, ClusterResult<()>> {
        Box::pin(async move {
            let c = self
                .store
                .cluster_nodes()
                .clear_direct_link(id)
                .await
                .map_err(db)?;
            c.publish(self.store.cache().as_ref());
            Ok(())
        })
    }
}

/// Unused-import anchor for `Value` in docs.
pub type Row = Value;
