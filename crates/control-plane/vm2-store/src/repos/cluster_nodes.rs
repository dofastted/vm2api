//! `cluster_nodes` + `cluster_node_direct_links`: SSH-reachable nodes and their direct gate
//! links. Port of `src/lib/db/repos/cluster-nodes-repo.mjs`. Credentials are encrypted at rest
//! (`maybeEncrypt`) and only leave through [`ClusterNodesRepo::get_secrets`]; list/get return the
//! public columns as JSON objects (`{ ...row }`). Edits are optimistic: they apply only while the
//! caller's `updated_at` is still current (Node's `WHERE id = ? AND updated_at = ?`).

use super::{Committed, committed, committed_if, row_json};
use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{iso_from_ms, parse_date_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

const PUBLIC_COLUMNS: &str = "id, label, host, port, username, auth_type, host_key_alg, host_key_sha256, jump_node_id, created_at, updated_at";
const CREATOR_COLUMNS: &str = "created_by_user_id, created_by_username, created_by_source";
const SECRET_COLUMNS: &str = "auth_type, \
  CASE WHEN auth_type = 'password' THEN password END AS password, \
  CASE WHEN auth_type = 'key' AND substr(private_key, 1, 6) = 'agent:' \
    AND length(private_key) BETWEEN 7 AND 54 THEN private_key END AS private_key";

/// Strict agent reference check matching `ssh-agent-ref.mjs` (`agent:<id>` where `<id>` matches
/// `^[a-zA-Z0-9][a-zA-Z0-9_-]{0,47}$`).
fn is_agent_ref(value: &str) -> bool {
    let Some(id) = value.strip_prefix("agent:") else {
        return false;
    };
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 48
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn validate_write_credentials(
    node: &ClusterNodeInput,
    sb: &crate::secure::SecretBox,
) -> Result<(Option<String>, Option<String>, Option<String>)> {
    if node.passphrase.is_some() {
        return Err(crate::error::StoreError::rejected(
            "raw_private_key_rejected",
            "cluster node passphrase must be NULL",
        ));
    }
    match node.auth_type.as_str() {
        "password" => {
            if node.private_key.is_some() {
                return Err(crate::error::StoreError::rejected(
                    "raw_private_key_rejected",
                    "password-mode cluster node must not carry a private key",
                ));
            }
            Ok((sb.maybe_encrypt(node.password.as_deref()), None, None))
        }
        "key" => {
            if node.password.is_some() {
                return Err(crate::error::StoreError::rejected(
                    "invalid_auth_credentials",
                    "key-mode cluster node must not carry a password",
                ));
            }
            let Some(pk) = node.private_key.as_deref().filter(|s| is_agent_ref(s)) else {
                return Err(crate::error::StoreError::rejected(
                    "raw_private_key_rejected",
                    "key-mode cluster node requires an agent:<id> reference",
                ));
            };
            // Store plaintext `agent:<id>` (never encrypted key material), passphrase NULL.
            Ok((None, Some(pk.to_owned()), None))
        }
        _ => Err(crate::error::StoreError::rejected(
            "invalid_auth_type",
            "cluster node auth_type must be key or password",
        )),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CreatedBy {
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

/// Normalized node as the panel passes it to `insert` / `update`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ClusterNodeInput {
    pub id: String,
    pub label: String,
    pub host: String,
    pub port: i32,
    pub username: String,
    pub auth_type: String,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub private_key: Option<String>,
    #[serde(default)]
    pub passphrase: Option<String>,
    #[serde(default)]
    pub host_key_alg: String,
    #[serde(default)]
    pub host_key_sha256: String,
    #[serde(default)]
    pub jump_node_id: Option<String>,
    #[serde(default)]
    pub created_by: Option<CreatedBy>,
}

/// `getSecrets(id)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeSecrets {
    pub password: Option<String>,
    #[serde(rename = "privateKey")]
    pub private_key: Option<String>,
    pub passphrase: Option<String>,
}

/// One direct link (`{ address, port, token, certSha256 }`; listings drop the token).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DirectLink {
    pub address: String,
    pub port: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(
        rename = "certSha256",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub cert_sha256: Option<Option<String>>,
}

/// Process-wide decoded direct-link cache (Node kept one per repo instance; dropped on every
/// write and on `cluster_node_direct_links` / `cluster_nodes` invalidations).
type LinkMap = Arc<BTreeMap<String, DirectLink>>;

#[derive(Default)]
pub struct DirectLinksCache {
    /// (generation, decoded map).
    inner: parking_lot::RwLock<(u64, Option<LinkMap>)>,
}

impl DirectLinksCache {
    pub fn clear(&self) {
        let mut g = self.inner.write();
        g.0 += 1;
        g.1 = None;
    }
}

/// `withCreator(row)`.
fn with_creator(mut m: Map<String, Value>) -> Map<String, Value> {
    let uid = m.shift_remove("created_by_user_id").unwrap_or(Value::Null);
    let uname = m.shift_remove("created_by_username").unwrap_or(Value::Null);
    let src = m.shift_remove("created_by_source").unwrap_or(Value::Null);
    let created_by = if crate::jscompat_local::truthy(&src) {
        let mut o = Map::new();
        o.insert("source".into(), src);
        o.insert("user_id".into(), uid);
        o.insert("username".into(), uname);
        Value::Object(o)
    } else {
        Value::Null
    };
    m.insert("created_by".into(), created_by);
    m
}

pub struct ClusterNodesRepo {
    store: Store,
}

impl ClusterNodesRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    fn cache(&self) -> &DirectLinksCache {
        &self.store.inner.direct_links
    }

    /// `nextUpdatedAt(expected)`: `max(now, expected + 1 ms)`; `None` when unparsable.
    fn next_updated_at(&self, expected: &str) -> Option<String> {
        let prev = parse_date_ms(expected)?;
        Some(iso_from_ms(self.store.now_ms().max(prev + 1)))
    }

    /// `listAsync({ includePlatform, includeCreatedBy })`.
    pub async fn list(
        &self,
        include_platform: bool,
        include_created_by: bool,
    ) -> Result<Vec<Map<String, Value>>> {
        let mut cols = PUBLIC_COLUMNS.to_string();
        if include_platform {
            cols.push_str(", platform");
        }
        if include_created_by {
            cols.push_str(", ");
            cols.push_str(CREATOR_COLUMNS);
        }
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                &format!("SELECT {cols} FROM cluster_nodes ORDER BY created_at, id"),
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                let m = row_json(r);
                let mut node = if include_created_by {
                    with_creator(m)
                } else {
                    m
                };
                if include_platform {
                    // `node.platform = row.platform ?? null` moves the key to the end.
                    let p = node.shift_remove("platform").unwrap_or(Value::Null);
                    node.insert("platform".into(), p);
                }
                node
            })
            .collect())
    }

    pub async fn get(&self, id: &str) -> Result<Option<Map<String, Value>>> {
        let c = self.store.db().hot().await?;
        Ok(c.query_opt(
            &format!("SELECT {PUBLIC_COLUMNS} FROM cluster_nodes WHERE id = $1"),
            &[&id],
        )
        .await?
        .map(|r| row_json(&r)))
    }

    pub async fn find_by_endpoint(
        &self,
        host: &str,
        port: i32,
        username: &str,
    ) -> Result<Option<String>> {
        let c = self.store.db().hot().await?;
        Ok(c.query_opt(
            "SELECT id FROM cluster_nodes WHERE host = $1 AND port = $2 AND username = $3",
            &[&host, &port, &username],
        )
        .await?
        .map(|r| r.get::<_, String>(0))
        .filter(|s| !s.is_empty()))
    }

    pub async fn dependents_of(&self, id: &str) -> Result<Vec<String>> {
        let c = self.store.db().hot().await?;
        Ok(c.query(
            "SELECT id FROM cluster_nodes WHERE jump_node_id = $1",
            &[&id],
        )
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect())
    }

    /// `getSecretsAsync(id)`: decrypts passwords only; key mode returns only a validated
    /// plaintext `agent:<id>` reference filtered at SQL level (legacy encrypted/raw keys are
    /// never loaded or decrypted and read back as `private_key: None`).
    pub async fn get_secrets(&self, id: &str) -> Result<Option<NodeSecrets>> {
        let c = self.store.db().hot().await?;
        let Some(r) = c
            .query_opt(
                &format!("SELECT {SECRET_COLUMNS} FROM cluster_nodes WHERE id = $1"),
                &[&id],
            )
            .await?
        else {
            return Ok(None);
        };
        let auth_type: String = r.get(0);
        let raw_pw: Option<&str> = r.get(1);
        let raw_pk: Option<&str> = r.get(2);
        let sb = self.store.secret();
        let password = if auth_type == "password" {
            sb.maybe_decrypt(raw_pw)?
        } else {
            None
        };
        let private_key = if auth_type == "key" {
            raw_pk.filter(|s| is_agent_ref(s)).map(str::to_owned)
        } else {
            None
        };
        Ok(Some(NodeSecrets {
            password,
            private_key,
            passphrase: None,
        }))
    }

    /// `insertAsync(node, now)`.
    pub async fn insert(
        &self,
        node: &ClusterNodeInput,
        now: Option<&str>,
    ) -> Result<Committed<Option<Map<String, Value>>>> {
        let now = now
            .map(str::to_string)
            .unwrap_or_else(|| self.store.now_iso());
        let sb = self.store.secret();
        let (enc_pw, stored_pk, stored_pp) = validate_write_credentials(node, sb)?;
        let cb = node.created_by.clone().unwrap_or_default();
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                &format!(
                    "INSERT INTO cluster_nodes (id, label, host, port, username, auth_type, password, private_key, passphrase, \
                     host_key_alg, host_key_sha256, jump_node_id, created_at, updated_at, {CREATOR_COLUMNS}) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17) RETURNING {PUBLIC_COLUMNS}"
                ),
                &[
                    &node.id,
                    &node.label,
                    &node.host,
                    &node.port,
                    &node.username,
                    &node.auth_type,
                    &enc_pw,
                    &stored_pk,
                    &stored_pp,
                    &node.host_key_alg,
                    &node.host_key_sha256,
                    &node.jump_node_id,
                    &now,
                    &now,
                    &cb.user_id,
                    &cb.username,
                    &cb.source,
                ],
            )
            .await?;
        Ok(committed(row.map(|r| row_json(&r)), &["cluster_nodes"]))
    }

    /// `updateAsync(id, node, expectedUpdatedAt)`: connection fields + credentials, optimistic.
    pub async fn update(
        &self,
        id: &str,
        node: &ClusterNodeInput,
        expected_updated_at: &str,
    ) -> Result<Committed<Option<Map<String, Value>>>> {
        let Some(now) = self.next_updated_at(expected_updated_at) else {
            return Ok(Committed::new(None, super::Invalidation::none()));
        };
        let sb = self.store.secret();
        let (enc_pw, stored_pk, stored_pp) = validate_write_credentials(node, sb)?;
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                &format!(
                    "UPDATE cluster_nodes SET label = $1, host = $2, port = $3, username = $4, auth_type = $5, \
                     password = $6, private_key = $7, passphrase = $8, updated_at = $9 \
                     WHERE id = $10 AND updated_at = $11 RETURNING {PUBLIC_COLUMNS}"
                ),
                &[
                    &node.label,
                    &node.host,
                    &node.port,
                    &node.username,
                    &node.auth_type,
                    &enc_pw,
                    &stored_pk,
                    &stored_pp,
                    &now,
                    &id,
                    &expected_updated_at,
                ],
            )
            .await?;
        let changed = row.is_some();
        Ok(committed_if(
            row.map(|r| row_json(&r)),
            changed,
            &["cluster_nodes"],
        ))
    }

    /// `updateLabelAsync(id, label, expectedUpdatedAt)` (credentials untouched).
    pub async fn update_label(
        &self,
        id: &str,
        label: &str,
        expected_updated_at: &str,
    ) -> Result<Committed<Option<Map<String, Value>>>> {
        let Some(now) = self.next_updated_at(expected_updated_at) else {
            return Ok(Committed::new(None, super::Invalidation::none()));
        };
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                &format!(
                    "UPDATE cluster_nodes SET label = $1, updated_at = $2 WHERE id = $3 AND updated_at = $4 RETURNING {PUBLIC_COLUMNS}"
                ),
                &[&label, &now, &id, &expected_updated_at],
            )
            .await?;
        let changed = row.is_some();
        Ok(committed_if(
            row.map(|r| row_json(&r)),
            changed,
            &["cluster_nodes"],
        ))
    }

    /// `removeAsync(id)` (direct link cascades).
    pub async fn remove(&self, id: &str) -> Result<Committed<bool>> {
        let c = self.store.db().write().await?;
        let n = c
            .execute("DELETE FROM cluster_nodes WHERE id = $1", &[&id])
            .await?;
        if n > 0 {
            self.cache().clear();
        }
        Ok(committed_if(n > 0, n > 0, &["cluster_nodes"]))
    }

    pub async fn platform(&self, id: &str) -> Result<Option<String>> {
        let c = self.store.db().hot().await?;
        Ok(
            c.query_opt("SELECT platform FROM cluster_nodes WHERE id = $1", &[&id])
                .await?
                .map(|r| r.get::<_, String>(0)),
        )
    }

    /// `setPlatformAsync(id, platform)`: not a connection edit, `updated_at` stays.
    pub async fn set_platform(&self, id: &str, platform: &str) -> Result<Committed<bool>> {
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "UPDATE cluster_nodes SET platform = $1 WHERE id = $2",
                &[&platform, &id],
            )
            .await?;
        Ok(committed_if(n > 0, n > 0, &["cluster_nodes"]))
    }

    async fn links(&self) -> Result<Arc<BTreeMap<String, DirectLink>>> {
        let generation = {
            let g = self.cache().inner.read();
            if let Some(m) = &g.1 {
                return Ok(m.clone());
            }
            g.0
        };
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT node_id, address, port, token, cert_sha256 FROM cluster_node_direct_links",
                &[],
            )
            .await?;
        let sb = self.store.secret();
        let mut map = BTreeMap::new();
        for r in &rows {
            map.insert(
                r.get::<_, String>(0),
                DirectLink {
                    address: r.get(1),
                    port: r.get::<_, i32>(2) as i64,
                    token: sb.maybe_decrypt(r.get::<_, Option<&str>>(3))?,
                    cert_sha256: Some(r.get::<_, Option<String>>(4).filter(|s| !s.is_empty())),
                },
            );
        }
        let map = Arc::new(map);
        let mut g = self.cache().inner.write();
        if g.0 == generation {
            g.1 = Some(map.clone());
        }
        Ok(map)
    }

    /// `directLinksAsync()`: node_id → `{ address, port }` (no token).
    pub async fn direct_links(&self) -> Result<BTreeMap<String, DirectLink>> {
        Ok(self
            .links()
            .await?
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    DirectLink {
                        address: v.address.clone(),
                        port: v.port,
                        token: None,
                        cert_sha256: None,
                    },
                )
            })
            .collect())
    }

    /// `getDirectLinkAsync(id)`: `{ address, port, token, certSha256 }`.
    pub async fn get_direct_link(&self, id: &str) -> Result<Option<DirectLink>> {
        Ok(self.links().await?.get(id).cloned())
    }

    /// `setDirectLinkAsync(id, { address, port, token }, now)`.
    pub async fn set_direct_link(
        &self,
        id: &str,
        address: &str,
        port: i32,
        token: &str,
        now: Option<&str>,
    ) -> Result<Committed<()>> {
        let now = now
            .map(str::to_string)
            .unwrap_or_else(|| self.store.now_iso());
        let enc = self.store.secret().maybe_encrypt(Some(token));
        let c = self.store.db().write().await?;
        c.execute(
            "INSERT INTO cluster_node_direct_links (node_id, address, port, token, updated_at) VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT(node_id) DO UPDATE SET address = excluded.address, port = excluded.port, \
             token = excluded.token, updated_at = excluded.updated_at",
            &[&id, &address, &port, &enc, &now],
        )
        .await?;
        self.cache().clear();
        Ok(committed((), &["cluster_node_direct_links"]))
    }

    /// `setDirectLinkCertAsync(id, certSha256)`: the pin follows the gate, an address edit keeps it.
    pub async fn set_direct_link_cert(
        &self,
        id: &str,
        cert_sha256: Option<&str>,
    ) -> Result<Committed<()>> {
        let c = self.store.db().write().await?;
        c.execute(
            "UPDATE cluster_node_direct_links SET cert_sha256 = $1 WHERE node_id = $2",
            &[&cert_sha256, &id],
        )
        .await?;
        self.cache().clear();
        Ok(committed((), &["cluster_node_direct_links"]))
    }

    /// `clearDirectLinkAsync(id)`.
    pub async fn clear_direct_link(&self, id: &str) -> Result<Committed<bool>> {
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "DELETE FROM cluster_node_direct_links WHERE node_id = $1",
                &[&id],
            )
            .await?;
        self.cache().clear();
        Ok(committed_if(n > 0, n > 0, &["cluster_node_direct_links"]))
    }
}

#[cfg(test)]
mod credential_isolation_tests {
    use super::*;

    #[test]
    fn validate_write_credentials_stores_plaintext_agent_ref_and_rejects_raw_keys() {
        let sb = crate::secure::SecretBox::new(Some("test-secret-0123456789abcdef".to_owned()));

        // 1. Key mode accepts valid agent:<id>, stores plaintext (never enc:v1:), passphrase NULL
        let ok_key = ClusterNodeInput {
            auth_type: "key".into(),
            private_key: Some("agent:prod_node-01".into()),
            ..Default::default()
        };
        let (pw, pk, pp) = validate_write_credentials(&ok_key, &sb).expect("valid agent ref");
        assert!(pw.is_none());
        assert_eq!(pk.as_deref(), Some("agent:prod_node-01"));
        assert!(pp.is_none());

        // 2. Key mode rejects raw PEM private key
        let bad_pem = ClusterNodeInput {
            auth_type: "key".into(),
            private_key: Some("-----BEGIN OPENSSH PRIVATE KEY-----".into()),
            ..Default::default()
        };
        assert!(validate_write_credentials(&bad_pem, &sb).is_err());

        // 3. Any passphrase rejected
        let bad_pp = ClusterNodeInput {
            auth_type: "key".into(),
            private_key: Some("agent:prod-1".into()),
            passphrase: Some("pass".into()),
            ..Default::default()
        };
        assert!(validate_write_credentials(&bad_pp, &sb).is_err());

        // 4. Password mode encrypts password and keeps private_key/passphrase NULL
        let ok_pw = ClusterNodeInput {
            auth_type: "password".into(),
            password: Some("my-secret-pw".into()),
            ..Default::default()
        };
        let (pw, pk, pp) = validate_write_credentials(&ok_pw, &sb).expect("valid password mode");
        assert!(pw.as_deref().is_some_and(|s| s.starts_with("enc:v1:")));
        assert!(pk.is_none());
        assert!(pp.is_none());
        assert_eq!(
            sb.maybe_decrypt(pw.as_deref()).unwrap().as_deref(),
            Some("my-secret-pw")
        );
    }
}
