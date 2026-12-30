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

/// The host's environments and the Authority's records of this host.
#[derive(Default)]
struct World {
    envs: Mutex<Vec<Value>>,
    offline: Mutex<bool>,
    /// Requests to leave unanswered before the Authority answers again.
    drops: Mutex<usize>,
    /// `(slot_limit, revision)`; no rights while the limit is 0.
    rights: Mutex<(i64, i64)>,
    roster: Mutex<Vec<String>>,
    binds: Mutex<Vec<String>>,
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
        json!({ "entitlement": Self::sign("CRAGH2", &json!({
            "version": 2, "product": "craggemini", "host_id": host_id, "revision": revision,
            "issued_at": NOW_S, "expires_at": NOW_S + 86_400, "slot_limit": limit, "roster": roster,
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
            let body: Value = serde_json::from_slice(&request.body.unwrap()).unwrap();
            let dropped = {
                let mut drops = self.drops.lock();
                let dropped = *drops > 0;
                *drops = drops.saturating_sub(1);
                dropped
            };
            let (status, reply) = if dropped || *self.offline.lock() {
                (503, json!({}))
            } else if request.url.ends_with("/bind") {
                match self.bind(&body) {
                    Ok(data) => (200, json!({ "ok": true, "data": data })),
                    Err(reply) => (409, reply),
                }
            } else {
                let data = self.data(body["host_id"].as_str().unwrap());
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

#[tokio::test(start_paused = true)]
async fn an_unanswered_bind_reopens_the_host_and_binds_without_a_maintenance_pass() {
    let (world, sub, dir) = open(
        "unanswered",
        vec![env("a", "oauth", "authorized", "2026-01-01T00:00:00.000Z")],
    );
    world.credit(2);
    sub.sync_credit().await.unwrap();
    // The bind and the first rights check both go unanswered.
    *world.drops.lock() = 2;
    sub.bind_environment("a").await.unwrap();
    assert!(!sub.has_sync_pending());
    assert_eq!(*world.binds.lock(), ["a"]);

    // The rights stay blocked while the Authority is away, until it confirms them.
    *world.offline.lock() = true;
    let e = sub.bind_environment("a").await.unwrap_err();
    assert_eq!(e.code(), "gemini_subscription_authority_unavailable");
    assert!(sub.has_sync_pending());
    *world.offline.lock() = false;
    sub.recover().await.unwrap();
    assert!(!sub.has_sync_pending());
    std::fs::remove_dir_all(dir).unwrap();
}
