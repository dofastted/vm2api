//! The CRAG Gemini subscription against a scripted Authority (signed CRAGH2 rosters) and host:
//! a credit counts only once the Authority confirmed it, and the background pass gives seats to
//! the Google OAuth environments that lack one.

use async_trait::async_trait;
use base64::Engine as _;
use ed25519_dalek::{Signer, SigningKey};
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;
use vm2_crag::fetch::{Fetch, FetchError, FetchRequest, FetchResponse};
use vm2_gemini_admin::background::SubscriptionMaintenance;
use vm2_gemini_admin::subscription::GeminiCragSubscription;
use vm2_gemini_admin::subscription::{GResult, PackageAuthority, PackageTrust};
use vm2_gemini_admin::{HostApi, PanelError};

const NOW_S: i64 = 1_760_000_000;

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn sha(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

#[derive(Clone, Debug)]
enum MockFault {
    Network,
    Http(u16, Option<&'static str>),
}

/// The host's environments and the Authority's records of this host.
#[derive(Default)]
struct World {
    envs: Mutex<Vec<Value>>,
    offline: Mutex<bool>,
    /// `(slot_limit, revision)`; no rights while the limit is 0.
    rights: Mutex<(i64, i64)>,
    expires_at: Mutex<Option<i64>>,
    roster: Mutex<Vec<String>>,
    binds: Mutex<Vec<String>>,
    call_hosts: Mutex<Vec<(String, String)>>,
    forbidden_hosts: Mutex<std::collections::HashSet<String>>,
    reject_all_forbidden: Mutex<bool>,
    fault: Mutex<Option<MockFault>>,
}

impl World {
    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7; 32])
    }

    fn sign(prefix: &str, claims: &Value) -> String {
        let raw = claims.to_string();
        let signature = Self::key().sign(format!("{prefix}\0{raw}").as_bytes());
        format!(
            "{prefix}.{}.{}",
            b64(raw.as_bytes()),
            b64(&signature.to_bytes())
        )
    }

    fn data(&self, host_id: &str) -> Value {
        let (limit, revision) = *self.rights.lock();
        if limit == 0 {
            return json!({});
        }
        let roster: Vec<Value> = self
            .roster
            .lock()
            .iter()
            .enumerate()
            .map(|(i, permit)| json!({ "seat": i + 1, "permit_sha256": sha(permit) }))
            .collect();
        let expires_at = self.expires_at.lock().unwrap_or(NOW_S + 86_400);
        json!({ "entitlement": Self::sign("CRAGH2", &json!({
            "version": 2, "product": "craggemini", "host_id": host_id, "revision": revision,
            "issued_at": NOW_S - 3600, "expires_at": expires_at, "slot_limit": limit, "roster": roster,
        })) })
    }

    fn credit(&self, limit: i64) {
        let mut rights = self.rights.lock();
        *rights = (limit, rights.1 + 1);
    }

    fn bind(&self, body: &Value) -> Result<Value, Value> {
        let raw = body["machine_code"]
            .as_str()
            .unwrap()
            .split_once('.')
            .unwrap()
            .1;
        let machine: Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(raw)
                .unwrap(),
        )
        .unwrap();
        let env = machine["vm_id"].as_str().unwrap().to_owned();
        self.binds.lock().push(env.clone());
        let seat = self.roster.lock().len() as i64 + 1;
        if seat > self.rights.lock().0 {
            return Err(json!({ "ok": false, "error": { "code": "slot_limit_reached" } }));
        }
        let host_id = body["host_id"].as_str().unwrap();
        let permit = Self::sign(
            "CRAGS1",
            &json!({
                "version": 1, "product": "craggemini", "host_id": host_id, "seat": seat, "vm_id": env,
                "machine_id_hash": "0".repeat(64), "device_public_key": b64(&[1; 32]),
                "payload_key_id": "c".repeat(64), "wrapped_key": {
                    "ephemeral_public_key": b64(&[2; 32]), "nonce": b64(&[3; 12]),
                    "ciphertext": b64(&[4; 32]), "tag": b64(&[5; 16]),
                },
            }),
        );
        self.roster.lock().push(permit.clone());
        self.rights.lock().1 += 1;
        let mut data = self.data(host_id);
        data["seat"] = seat.into();
        data["slot_permit"] = permit.into();
        Ok(data)
    }
}

impl Fetch for World {
    fn fetch(
        &self,
        request: FetchRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<FetchResponse, FetchError>> + Send + '_>,
    > {
        Box::pin(async move {
            let action = request.url.rsplit('/').next().unwrap().to_owned();
            let body: Value = serde_json::from_slice(&request.body.unwrap()).unwrap();
            let host_id = body["host_id"].as_str().unwrap_or("").to_owned();
            self.call_hosts
                .lock()
                .push((action.clone(), host_id.clone()));
            if let Some(fault) = self.fault.lock().clone() {
                return match fault {
                    MockFault::Network => Err(FetchError::Connect("network unreachable".into())),
                    MockFault::Http(status, code) => {
                        let reply = match code {
                            Some(c) => json!({ "ok": false, "error": { "code": c } }),
                            None => json!({ "ok": false }),
                        };
                        Ok(FetchResponse {
                            status,
                            headers: vec![("content-type".into(), "application/json".into())],
                            body: reply.to_string().into_bytes(),
                        })
                    }
                };
            }
            let (status, reply) = if *self.offline.lock() {
                (503, json!({}))
            } else if *self.reject_all_forbidden.lock()
                || self.forbidden_hosts.lock().contains(&host_id)
            {
                (
                    403,
                    json!({ "ok": false, "error": { "code": "auth_forbidden" } }),
                )
            } else if action == "bind" {
                match self.bind(&body) {
                    Ok(data) => (200, json!({ "ok": true, "data": data })),
                    Err(reply) => (409, reply),
                }
            } else if action == "claim-by-order" || action == "redeem" {
                let mut rights = self.rights.lock();
                if rights.0 == 0 {
                    rights.0 = 2;
                }
                rights.1 += 1;
                drop(rights);
                let data = self.data(&host_id);
                (200, json!({ "ok": true, "data": data }))
            } else {
                let data = self.data(&host_id);
                (200, json!({ "ok": true, "data": data }))
            };
            Ok(FetchResponse {
                status,
                headers: vec![("content-type".into(), "application/json".into())],
                body: reply.to_string().into_bytes(),
            })
        })
    }
}

#[async_trait]
impl PackageTrust for World {
    fn authority(&self) -> GResult<PackageAuthority> {
        Ok(PackageAuthority {
            public_key: Self::key().verifying_key(),
            issuer_id: "b".repeat(64),
            payload_key_id: "c".repeat(64),
        })
    }
}

#[async_trait]
impl HostApi for World {
    async fn call(&self, op: &str, payload: Value) -> Result<Value, PanelError> {
        let id = payload["id"].as_str().unwrap_or("").to_owned();
        Ok(match op {
            "list" => json!({
                "payload_mode": "crag_subscription", "environments": *self.envs.lock(),
            }),
            "get" => {
                let envs = self.envs.lock();
                envs.iter()
                    .find(|e| e["id"] == id.as_str())
                    .unwrap()
                    .clone()
            }
            "license-machine-code" => {
                let machine = json!({
                    "version": 1, "product": "craggemini", "vm_id": id,
                    "machine_id_hash": "0".repeat(64), "device_public_key": b64(&[1; 32]),
                });
                json!({ "machine_code": format!("CRAGM1.{}", b64(machine.to_string().as_bytes())) })
            }
            "license-activate" => {
                for env in self
                    .envs
                    .lock()
                    .iter_mut()
                    .filter(|e| e["id"] == id.as_str())
                {
                    env["crag_license"] = json!({ "valid": true });
                }
                json!({ "valid": true })
            }
            other => panic!("unexpected host call {other}"),
        })
    }
}

fn env(id: &str, method: &str, state: &str, created_at: &str) -> Value {
    json!({
        "id": id, "auth_method": method, "auth_state": state, "created_at": created_at,
        "crag_license": { "valid": false, "code": "license_required" },
    })
}

fn open(name: &str, envs: Vec<Value>) -> (Arc<World>, GeminiCragSubscription, PathBuf) {
    let dir = std::env::temp_dir().join(format!("gemini-seats-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("machine-id"), "1".repeat(32)).unwrap();
    let world = Arc::new(World::default());
    *world.envs.lock() = envs;
    let sub = GeminiCragSubscription::new(
        &dir,
        Some("https://authority.test"),
        world.clone(),
        world.clone(),
        world.clone(),
        Some(dir.join("machine-id")),
        Arc::new(|| NOW_S * 1000),
    )
    .unwrap();
    (world, sub, dir)
}

#[tokio::test]
async fn credit_sync_fails_until_the_authority_confirms_the_rights() {
    let (world, sub, dir) = open("credit", vec![]);
    *world.offline.lock() = true;
    let e = sub.sync_credit().await.unwrap_err();
    assert_eq!(e.code(), "gemini_subscription_authority_unavailable");
    *world.offline.lock() = false;
    let e = sub.sync_credit().await.unwrap_err();
    assert_eq!(e.code(), "gemini_subscription_not_active");
    world.credit(1);
    sub.sync_credit().await.unwrap();
    // Rights stored before are no proof that a later credit arrived.
    *world.offline.lock() = true;
    assert!(sub.sync_credit().await.is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn background_pass_seats_the_oldest_oauth_environments_and_no_api_key_one() {
    let (world, sub, dir) = open(
        "reconcile",
        vec![
            env("new", "oauth", "authorized", "2026-03-01T00:00:00.000Z"),
            env("key", "api_key", "authorized", "2026-01-01T00:00:00.000Z"),
            env("old", "oauth", "authorized", "2026-02-01T00:00:00.000Z"),
            env("unbound", "oauth", "unverified", "2026-01-02T00:00:00.000Z"),
            env("mid", "oauth", "authorized", "2026-02-15T00:00:00.000Z"),
        ],
    );
    let background: &dyn SubscriptionMaintenance = &sub;
    background.reconcile_seats().await.unwrap();
    assert!(world.binds.lock().is_empty(), "no rights yet");

    world.credit(2);
    sub.sync_credit().await.unwrap();
    background.reconcile_seats().await.unwrap();
    assert_eq!(*world.binds.lock(), ["old", "mid"]);

    world.credit(9);
    sub.sync_credit().await.unwrap();
    background.reconcile_seats().await.unwrap();
    background.reconcile_seats().await.unwrap();
    assert_eq!(*world.binds.lock(), ["old", "mid", "new"]);
    std::fs::remove_dir_all(dir).unwrap();
}

fn gemini_voucher(seed: u8) -> Value {
    Value::String(format!("CRAGR1.{}", b64(&[seed; 32])))
}

#[tokio::test]
async fn gemini_status_reports_collision_for_unactivated_host_with_credential_and_survives_poll() {
    let (world, sub, dir) = open("status-403", vec![]);
    let initial = sub.status(false).await.unwrap();
    let host_id = initial["host_id"].as_str().unwrap().to_owned();

    // Seed saved host_id + credential with no local entitlement.
    let pub_dir = dir.join("crag-gemini-subscription").join("public");
    let priv_dir = dir.join("crag-gemini-subscription").join("private");
    std::fs::create_dir_all(&pub_dir).unwrap();
    std::fs::create_dir_all(&priv_dir).unwrap();
    std::fs::write(pub_dir.join("host_id"), format!("{host_id}\n")).unwrap();
    std::fs::write(priv_dir.join("credential"), format!("{}\n", b64(&[5; 32]))).unwrap();

    world.forbidden_hosts.lock().insert(host_id.clone());

    // Default panel poll (sync=false) must report the collision.
    let polled = sub.status(false).await.unwrap();
    assert_eq!(polled["active"], false);
    assert_eq!(polled["credential_recovery"], "host_id_collision");

    // Explicit sync also reports collision, and a subsequent poll does not erase it.
    let synced = sub.status(true).await.unwrap();
    assert_eq!(synced["credential_recovery"], "host_id_collision");
    let polled_again = sub.status(false).await.unwrap();
    assert_eq!(polled_again["credential_recovery"], "host_id_collision");

    // Rebuilding identity clears the collision and produces a new host_id.
    let rebuilt = sub.rebuild_identity().await.unwrap();
    let new_host_id = rebuilt["host_id"].as_str().unwrap().to_owned();
    assert_ne!(new_host_id, host_id);
    assert!(rebuilt.get("credential_recovery").is_none());
    let after_rebuild = sub.status(false).await.unwrap();
    assert!(after_rebuild.get("credential_recovery").is_none());

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn gemini_redeem_and_claim_auto_rebuild_once_only_when_unactivated_and_on_403() {
    // 1. Unactivated host + 403 on redeem -> auto-rebuilds once and succeeds.
    let (world, sub, dir) = open("redeem-403", vec![]);
    let old_host_id = sub.status(false).await.unwrap()["host_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let pub_dir = dir.join("crag-gemini-subscription").join("public");
    let priv_dir = dir.join("crag-gemini-subscription").join("private");
    std::fs::create_dir_all(&pub_dir).unwrap();
    std::fs::create_dir_all(&priv_dir).unwrap();
    std::fs::write(pub_dir.join("host_id"), format!("{old_host_id}\n")).unwrap();
    std::fs::write(priv_dir.join("credential"), format!("{}\n", b64(&[6; 32]))).unwrap();
    world.forbidden_hosts.lock().insert(old_host_id.clone());

    let out = sub
        .redeem(Some(&gemini_voucher(9)))
        .await
        .expect("unactivated Gemini host redeem should auto-rebuild once and succeed");
    let new_host_id = out["host_id"].as_str().unwrap().to_owned();
    assert_ne!(new_host_id, old_host_id);
    assert_eq!(out["active"], true);
    assert_eq!(out["identity_rebuilt"], true);

    // 1b. Unactivated Gemini host + 403 on claim_by_order -> auto-rebuilds once and reports identity_rebuilt.
    let (world_claim, sub_claim, dir_claim) = open("claim-403", vec![]);
    let old_claim_id = sub_claim.purchase_device_id().unwrap();
    let claim_priv = dir_claim.join("crag-gemini-subscription").join("private");
    std::fs::create_dir_all(&claim_priv).unwrap();
    std::fs::write(
        claim_priv.join("credential"),
        format!("{}\n", b64(&[8; 32])),
    )
    .unwrap();
    world_claim
        .forbidden_hosts
        .lock()
        .insert(old_claim_id.clone());
    let claim_out = sub_claim
        .claim_by_order(Some(&Value::String("ord_gemini_403_1".into())))
        .await
        .expect("unactivated Gemini host claim_by_order should auto-rebuild once and succeed");
    assert_ne!(claim_out["host_id"].as_str(), Some(old_claim_id.as_str()));
    assert_eq!(claim_out["active"], true);
    assert_eq!(claim_out["identity_rebuilt"], true);
    std::fs::remove_dir_all(dir_claim).unwrap();
    let redeem_calls: Vec<_> = world
        .call_hosts
        .lock()
        .iter()
        .filter(|(a, _)| a == "redeem")
        .cloned()
        .collect();
    assert_eq!(redeem_calls.len(), 2);
    assert_eq!(redeem_calls[0].1, old_host_id);
    assert_eq!(redeem_calls[1].1, new_host_id);

    // 2. Host WITH existing local entitlement -> NEVER auto-rebuild on 403 (neither claim nor redeem).
    let entitlement_before = std::fs::read_to_string(pub_dir.join("entitlement.code")).unwrap();
    world.forbidden_hosts.lock().insert(new_host_id.clone());
    world.call_hosts.lock().clear();

    let claim_err = sub
        .claim_by_order(Some(&Value::String("ord_gemini_existing".into())))
        .await
        .unwrap_err();
    assert_eq!(claim_err.code(), "auth_forbidden");
    assert_eq!(
        sub.status(false).await.unwrap()["host_id"].as_str(),
        Some(new_host_id.as_str())
    );
    assert_eq!(
        std::fs::read_to_string(pub_dir.join("entitlement.code")).unwrap(),
        entitlement_before
    );

    let redeem_err = sub.redeem(Some(&gemini_voucher(10))).await.unwrap_err();
    assert_eq!(redeem_err.code(), "auth_forbidden");
    assert_eq!(
        sub.status(false).await.unwrap()["host_id"].as_str(),
        Some(new_host_id.as_str())
    );
    assert_eq!(
        std::fs::read_to_string(pub_dir.join("entitlement.code")).unwrap(),
        entitlement_before
    );

    std::fs::remove_dir_all(dir).unwrap();

    // 3. Unactivated host + non-403 errors (network, 429, 500, 503, 404) -> NEVER auto-rebuild.
    let (world2, sub2, dir2) = open("non-403", vec![]);
    let initial_id = sub2.purchase_device_id().unwrap();
    for fault in [
        MockFault::Network,
        MockFault::Http(429, None),
        MockFault::Http(500, None),
        MockFault::Http(503, None),
        MockFault::Http(404, Some("not_found")),
        MockFault::Http(404, Some("redeem_unavailable")),
    ] {
        *world2.fault.lock() = Some(fault.clone());
        world2.call_hosts.lock().clear();
        assert!(
            sub2.claim_by_order(Some(&Value::String("ord_fault".into())))
                .await
                .is_err()
        );
        assert_eq!(
            sub2.status(false).await.unwrap()["host_id"].as_str(),
            Some(initial_id.as_str()),
            "claim must not rebuild on {fault:?}"
        );
        assert_eq!(
            world2
                .call_hosts
                .lock()
                .iter()
                .filter(|(a, _)| a == "claim-by-order")
                .count(),
            1
        );

        world2.call_hosts.lock().clear();
        assert!(sub2.redeem(Some(&gemini_voucher(12))).await.is_err());
        assert_eq!(
            sub2.status(false).await.unwrap()["host_id"].as_str(),
            Some(initial_id.as_str()),
            "redeem must not rebuild on {fault:?}"
        );
        assert_eq!(
            world2
                .call_hosts
                .lock()
                .iter()
                .filter(|(a, _)| a == "redeem")
                .count(),
            1
        );
    }

    // 4. Isolation: rebuilding Gemini identity never touches CRAG's subscription files.
    let crag_pub = dir2.join("crag-subscription").join("public");
    let crag_priv = dir2.join("crag-subscription").join("private");
    std::fs::create_dir_all(&crag_pub).unwrap();
    std::fs::create_dir_all(&crag_priv).unwrap();
    std::fs::write(crag_pub.join("host_id"), "b".repeat(64)).unwrap();
    std::fs::write(crag_priv.join("credential"), "crag-cred-marker").unwrap();

    *world2.fault.lock() = None;
    let rebuilt = sub2.rebuild_identity().await.unwrap();
    assert_ne!(rebuilt["host_id"].as_str(), Some(initial_id.as_str()));
    assert_eq!(
        std::fs::read_to_string(crag_pub.join("host_id")).unwrap(),
        "b".repeat(64)
    );
    assert_eq!(
        std::fs::read_to_string(crag_priv.join("credential")).unwrap(),
        "crag-cred-marker"
    );

    std::fs::remove_dir_all(dir2).unwrap();
}
