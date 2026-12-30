//! Encrypted Google AI Plan OAuth credential store, standalone account registry,
//! per-account transport mode store (`gemini_slot_prefs`), proxy resolver, and OAuth
//! login session manager (loopback `127.0.0.1:0` + remote pasted-URL completion).

use crate::craggemini_client::resolve_gemini_host_socket_path;
use crate::google_ai_plan::oauth::{
    EcPrivateJwk, GoogleAiPlanOAuthError, OAUTH_CALLBACK_PATH, OAuthClientCredentials,
    OAuthExchangedToken, build_authorize_url, current_time_ms, exchange_authorization_code,
    generate_dpop_key, generate_pkce, parse_and_validate_callback_url, random_base64url_token,
    refresh_oauth_token,
};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64_STD;
use compact_str::CompactString;
use dashmap::DashMap;
use gateway_platform::google_interactions::{
    GOOGLE_AI_PLAN_MODELS, GoogleAiPlanConfig, GoogleAiPlanDefaultTransport,
    GoogleAiPlanTransportMode,
};
use gateway_store::{
    FleetSnapshotStore, ProxyIdLookup, SchedulerPersistenceStore, VmRuntimeRecord,
};
use hkdf::Hkdf;
use http::{Request, Response, StatusCode};
#[cfg(unix)]
use http_body_util::BodyExt;
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use parking_lot::{Mutex as SyncMutex, RwLock};
use ring::rand::{SecureRandom, SystemRandom};
use scheduler_core::{ExistingNodeAugment, SchedulerEngine};
use scheduler_proto::{BackendNodeConfig, NodeCapacityConfig, NodeType, Provider, WeightTierMode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::Sha256;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tracing::warn;
use url::Url;
use zeroize::Zeroize;

pub const SETTING_KEY_CREDENTIALS: &str = "google_ai_plan_credentials";
pub const SETTING_KEY_STANDALONE_ENVS: &str = "google_ai_plan_envs";
pub const SETTING_KEY_GEMINI_SLOT_PREFS: &str = "gemini_slot_prefs";

/// Proactive token refresh lead time (1 minute before access token expiry).
pub const PROACTIVE_REFRESH_WINDOW_MS: u64 = 60 * 1000;

const HKDF_INFO: &[u8] = b"vm2api-google-ai-plan-cred-v1";
const HKDF_SALT: &[u8] = b"vm2api-google-ai-plan-salt-v1";
#[cfg(unix)]
const HOST_PROXY_CACHE_TTL: Duration = Duration::from_secs(5);
#[cfg(unix)]
const HOST_PROXY_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(unix)]
const HOST_PROXY_MAX_BODY_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredGoogleAiPlanCredential {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at_ms: u64,
    pub dpop_key: EcPrivateJwk,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dpop_nonce: Option<String>,
    #[serde(default)]
    pub granted_scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub: Option<String>,
    #[serde(default)]
    pub reauth_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

impl StoredGoogleAiPlanCredential {
    pub fn from_exchanged(tok: OAuthExchangedToken) -> Self {
        Self {
            access_token: tok.access_token,
            refresh_token: tok.refresh_token,
            expires_at_ms: tok.expires_at_ms,
            dpop_key: tok.dpop_key,
            dpop_nonce: tok.dpop_nonce,
            granted_scopes: tok.granted_scopes,
            email: tok.email,
            sub: tok.sub,
            reauth_required: false,
            last_error: None,
            updated_at_ms: current_time_ms(),
        }
    }

    pub fn is_ready(&self) -> bool {
        !self.reauth_required
            && !self.refresh_token.trim().is_empty()
            && self.dpop_key.validate().is_ok()
    }

    pub fn to_public_status(&self) -> GoogleAiPlanCredentialStatus {
        GoogleAiPlanCredentialStatus {
            bound: true,
            ready: self.is_ready(),
            email: self.email.clone(),
            expires_at_ms: Some(self.expires_at_ms),
            reauth_required: self.reauth_required,
            last_error: self.last_error.clone(),
            updated_at_ms: Some(self.updated_at_ms),
            has_dpop_key: self.dpop_key.validate().is_ok(),
            granted_scopes: self.granted_scopes.clone(),
        }
    }
}

/// Public, secret-free credential status view for panel APIs and UI.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GoogleAiPlanCredentialStatus {
    pub bound: bool,
    pub ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    pub reauth_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<u64>,
    pub has_dpop_key: bool,
    #[serde(default)]
    pub granted_scopes: Vec<String>,
}

/// Standalone Google AI Plan account that operates independently of CRAGGemini host.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StandaloneGoogleAiPlanEnv {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    #[serde(default = "default_true")]
    pub schedulable: bool,
    /// Optional manual schedule priority tier (`1..=10`). `None` uses automatic 7d-reset weight
    /// mode (`auto7d_reset` when global `routing.pool.reset_priority` is enabled, or tier `1` when
    /// disabled), matching CRAGGemini / Claude / Codex slots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_level: Option<u16>,
    #[serde(default = "default_weight")]
    pub weight: u32,
    /// Explicit custom (non-virtual) group pool memberships. When non-empty, sync injects
    /// this account into exactly these pools in addition to the built-in virtual pools
    /// (#4162 option 2). Unlisted accounts stay in the virtual pools only, preserving the
    /// `strict_pool` boundary semantics (actionable-hint 503) for custom pools.
    #[serde(default)]
    pub pool_ids: Vec<String>,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
}

fn default_true() -> bool {
    true
}

fn default_weight() -> u32 {
    10
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EncryptedEnvelope {
    v: u8,
    alg: String,
    iv: String,
    ct: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct LocalStoreFallbackFile {
    #[serde(default)]
    credentials_enc: Option<EncryptedEnvelope>,
    #[serde(default)]
    standalone_envs: BTreeMap<String, StandaloneGoogleAiPlanEnv>,
    #[serde(default)]
    transport_modes: BTreeMap<String, GoogleAiPlanTransportMode>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthSessionState {
    Pending,
    Completed,
    Failed,
    Expired,
}

#[derive(Clone, Debug, Serialize)]
pub struct OAuthSessionPublicView {
    pub session_id: String,
    pub env_id: String,
    pub auth_url: String,
    pub redirect_uri: String,
    pub state: OAuthSessionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    pub expires_at_ms: u64,
}

struct PendingOAuthSession {
    session_id: String,
    env_id: String,
    auth_url: String,
    redirect_uri: String,
    expected_state: String,
    verifier: String,
    nonce: String,
    dpop_key: EcPrivateJwk,
    client_creds: OAuthClientCredentials,
    proxy_url: Option<String>,
    status: OAuthSessionState,
    error: Option<String>,
    email: Option<String>,
    expires_at_ms: u64,
    cancel_tx: Option<oneshot::Sender<()>>,
}

impl PendingOAuthSession {
    fn to_public(&self) -> OAuthSessionPublicView {
        OAuthSessionPublicView {
            session_id: self.session_id.clone(),
            env_id: self.env_id.clone(),
            auth_url: self.auth_url.clone(),
            redirect_uri: self.redirect_uri.clone(),
            state: self.status.clone(),
            error: self.error.clone(),
            email: self.email.clone(),
            expires_at_ms: self.expires_at_ms,
        }
    }
}

/// Thread-safe Rust store for Google AI Plan OAuth credentials, standalone environments,
/// per-account transport modes, and active OAuth loopback/manual login sessions.
pub struct GoogleAiPlanStore {
    data_dir: PathBuf,
    persistence: Option<Arc<SchedulerPersistenceStore>>,
    fleet_store: RwLock<Option<Arc<dyn FleetSnapshotStore>>>,
    gemini_host_socket_override: RwLock<Option<PathBuf>>,
    host_proxy_cache: DashMap<String, (Option<String>, Instant)>,
    cipher_key: [u8; 32],
    credentials: RwLock<HashMap<String, StoredGoogleAiPlanCredential>>,
    standalone_envs: RwLock<BTreeMap<String, StandaloneGoogleAiPlanEnv>>,
    transport_modes: RwLock<HashMap<String, GoogleAiPlanTransportMode>>,
    manually_disabled_envs: RwLock<HashSet<String>>,
    refresh_locks: DashMap<String, Arc<AsyncMutex<()>>>,
    local_file_lock: SyncMutex<()>,
    slot_prefs_lock: AsyncMutex<()>,
    oauth_sessions: AsyncMutex<HashMap<String, PendingOAuthSession>>,
    token_url_override: RwLock<Option<String>>,
}

impl GoogleAiPlanStore {
    pub fn new(
        data_dir: PathBuf,
        persistence: Option<Arc<SchedulerPersistenceStore>>,
    ) -> Result<Arc<Self>, String> {
        let cipher_key = derive_or_load_cipher_key(&data_dir)?;
        let store = Arc::new(Self {
            data_dir,
            persistence,
            fleet_store: RwLock::new(None),
            gemini_host_socket_override: RwLock::new(None),
            host_proxy_cache: DashMap::new(),
            cipher_key,
            credentials: RwLock::new(HashMap::new()),
            standalone_envs: RwLock::new(BTreeMap::new()),
            transport_modes: RwLock::new(HashMap::new()),
            manually_disabled_envs: RwLock::new(HashSet::new()),
            refresh_locks: DashMap::new(),
            local_file_lock: SyncMutex::new(()),
            slot_prefs_lock: AsyncMutex::new(()),
            oauth_sessions: AsyncMutex::new(HashMap::new()),
            token_url_override: RwLock::new(None),
        });
        // Load local fallback file immediately if present (sync warm load for unit/local tests).
        let _ = store.load_from_local_file();
        Ok(store)
    }

    /// Attaches the live `FleetSnapshotStore` so shared CRAGGemini accounts resolve their bound
    /// proxy (`proxy_url` / `proxy_id`) and manual `schedulable == false` state reliably.
    pub fn set_fleet_store(&self, fleet_store: Arc<dyn FleetSnapshotStore>) {
        *self.fleet_store.write() = Some(fleet_store);
    }

    /// Optional override for the `gemini-host` control Unix socket path (tests / custom sockets).
    pub fn set_gemini_host_socket_override(&self, path: Option<PathBuf>) {
        *self.gemini_host_socket_override.write() = path;
        self.host_proxy_cache.clear();
    }

    fn fleet_store(&self) -> Option<Arc<dyn FleetSnapshotStore>> {
        self.fleet_store.read().clone()
    }

    fn lookup_fleet_vm(&self, env_id: &str) -> Option<Arc<VmRuntimeRecord>> {
        let fleet = self.fleet_store()?;
        let node_key = format!("gemini_env:{env_id}");
        fleet
            .get_vm(&node_key)
            .or_else(|| fleet.get_vm(env_id))
            .or_else(|| {
                fleet.list_gemini_envs().into_iter().find(|vm| {
                    vm.node_key.as_str() == node_key
                        || vm.vm_id.as_str() == env_id
                        || vm.account_id.as_deref() == Some(env_id)
                })
            })
    }

    fn is_shared_env_manually_disabled(&self, env_id: &str) -> bool {
        if self.manually_disabled_envs.read().contains(env_id) {
            return true;
        }
        self.lookup_fleet_vm(env_id)
            .is_some_and(|vm| !vm.schedulable)
    }

    /// Optional override for OAuth token URL (used by integration tests with mock token servers).
    pub fn set_token_url_override(&self, url: Option<String>) {
        *self.token_url_override.write() = url;
    }

    pub fn effective_token_url(&self) -> Option<String> {
        self.token_url_override.read().clone()
    }

    /// Hydrates credentials, standalone accounts, and `gemini_slot_prefs` transport modes from PG
    /// (falling back to local encrypted store file when PG is unavailable or empty).
    pub async fn hydrate_from_storage(&self) -> Result<(), String> {
        let Some(pg) = &self.persistence else {
            self.load_from_local_file()?;
            return Ok(());
        };

        // 1. Credentials (encrypted envelope in PG `settings`).
        if let Ok(Some(val)) = pg.load_setting_json(SETTING_KEY_CREDENTIALS).await {
            if let Ok(env) = serde_json::from_value::<EncryptedEnvelope>(val) {
                match self.decrypt_credentials(&env) {
                    Ok(map) => {
                        *self.credentials.write() = map;
                    }
                    Err(e) => {
                        warn!(error = %e, "failed to decrypt google_ai_plan_credentials from PG");
                    }
                }
            }
        }

        // 2. Standalone environments.
        if let Ok(Some(val)) = pg.load_setting_json(SETTING_KEY_STANDALONE_ENVS).await {
            if let Ok(envs) =
                serde_json::from_value::<BTreeMap<String, StandaloneGoogleAiPlanEnv>>(val)
            {
                *self.standalone_envs.write() = envs;
            }
        }

        // 3. Per-account transport modes & manual `schedulable == false` flags from `settings['gemini_slot_prefs']`.
        self.refresh_slot_prefs_from_storage().await?;

        Ok(())
    }

    /// Refreshes per-account `transport_mode` and manual `schedulable == false` flags from
    /// PG `settings['gemini_slot_prefs']` when persistence is configured.
    /// Serialized under `slot_prefs_lock` so concurrent `set_transport_mode` writes are never
    /// overwritten by stale PG reads.
    pub async fn refresh_slot_prefs_from_storage(&self) -> Result<(), String> {
        let Some(pg) = &self.persistence else {
            return Ok(());
        };
        let _guard = self.slot_prefs_lock.lock().await;
        if let Ok(Some(val)) = pg.load_setting_json(SETTING_KEY_GEMINI_SLOT_PREFS).await {
            if let Some(obj) = val.as_object() {
                let mut modes = HashMap::new();
                let mut disabled = HashSet::new();
                for (env_id, entry) in obj {
                    if let Some(tm) = entry
                        .get("transport_mode")
                        .and_then(Value::as_str)
                        .and_then(GoogleAiPlanTransportMode::parse_str)
                    {
                        if tm != GoogleAiPlanTransportMode::Inherit {
                            modes.insert(env_id.clone(), tm);
                        }
                    }
                    if entry.get("schedulable").and_then(Value::as_bool) == Some(false) {
                        disabled.insert(env_id.clone());
                    }
                }
                *self.transport_modes.write() = modes;
                *self.manually_disabled_envs.write() = disabled;
            }
        }
        Ok(())
    }

    fn fallback_file_path(&self) -> PathBuf {
        self.data_dir.join("google-ai-plan-store.json")
    }

    fn load_from_local_file(&self) -> Result<(), String> {
        let path = self.fallback_file_path();
        if !path.is_file() {
            return Ok(());
        }
        let raw = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let parsed: LocalStoreFallbackFile =
            serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
        if let Some(enc) = parsed.credentials_enc {
            if let Ok(creds) = self.decrypt_credentials(&enc) {
                *self.credentials.write() = creds;
            }
        }
        *self.standalone_envs.write() = parsed.standalone_envs;
        let mut modes = HashMap::new();
        for (k, v) in parsed.transport_modes {
            if v != GoogleAiPlanTransportMode::Inherit {
                modes.insert(k, v);
            }
        }
        *self.transport_modes.write() = modes;
        Ok(())
    }

    fn save_local_file(&self) -> Result<(), String> {
        let _file_guard = self.local_file_lock.lock();
        let path = self.fallback_file_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
        }
        let enc = self.encrypt_credentials(&self.credentials.read())?;
        let snapshot = LocalStoreFallbackFile {
            credentials_enc: Some(enc),
            standalone_envs: self.standalone_envs.read().clone(),
            transport_modes: self
                .transport_modes
                .read()
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect(),
        };
        let bytes = serde_json::to_vec_pretty(&snapshot)
            .map_err(|e| format!("serialize google-ai-plan-store.json: {e}"))?;
        let tmp = self.data_dir.join(format!(
            ".google-ai-plan-store.{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::write(&tmp, &bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        set_mode_0600_best_effort(&tmp);
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("rename {}: {e}", path.display()));
        }
        set_mode_0600_best_effort(&path);
        Ok(())
    }

    async fn persist_credentials(&self) -> Result<(), String> {
        let enc = self.encrypt_credentials(&self.credentials.read())?;
        if let Some(pg) = &self.persistence {
            let val = serde_json::to_value(&enc)
                .map_err(|e| format!("serialize credential envelope: {e}"))?;
            pg.save_setting_json(SETTING_KEY_CREDENTIALS, &val)
                .await
                .map_err(|e| format!("persist credentials to PG: {e}"))?;
        }
        let _ = self.save_local_file();
        Ok(())
    }

    async fn persist_standalone_envs(&self) -> Result<(), String> {
        let snapshot = self.standalone_envs.read().clone();
        if let Some(pg) = &self.persistence {
            let val = serde_json::to_value(&snapshot)
                .map_err(|e| format!("serialize standalone envs: {e}"))?;
            pg.save_setting_json(SETTING_KEY_STANDALONE_ENVS, &val)
                .await
                .map_err(|e| format!("persist standalone envs to PG: {e}"))?;
        }
        let _ = self.save_local_file();
        Ok(())
    }

    async fn persist_transport_mode_to_slot_prefs_locked(
        &self,
        env_id: &str,
        mode: GoogleAiPlanTransportMode,
    ) -> Result<(), String> {
        if let Some(pg) = &self.persistence {
            let mut root = match pg.load_setting_json(SETTING_KEY_GEMINI_SLOT_PREFS).await {
                Ok(Some(Value::Object(m))) => m,
                _ => Map::new(),
            };
            let entry_val = root
                .entry(env_id.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if !entry_val.is_object() {
                *entry_val = Value::Object(Map::new());
            }
            if let Some(obj) = entry_val.as_object_mut() {
                if mode == GoogleAiPlanTransportMode::Inherit {
                    obj.remove("transport_mode");
                } else {
                    obj.insert(
                        "transport_mode".to_owned(),
                        Value::String(mode.as_str().to_owned()),
                    );
                }
            }
            pg.save_setting_json(SETTING_KEY_GEMINI_SLOT_PREFS, &Value::Object(root))
                .await
                .map_err(|e| format!("persist gemini_slot_prefs transport_mode: {e}"))?;
        }
        let _ = self.save_local_file();
        Ok(())
    }

    fn encrypt_credentials(
        &self,
        map: &HashMap<String, StoredGoogleAiPlanCredential>,
    ) -> Result<EncryptedEnvelope, String> {
        let plaintext =
            serde_json::to_vec(map).map_err(|e| format!("serialize credentials: {e}"))?;
        let mut iv = [0u8; 12];
        SystemRandom::new()
            .fill(&mut iv)
            .map_err(|e| format!("generate AES-GCM nonce: {e}"))?;
        let cipher = Aes256Gcm::new_from_slice(&self.cipher_key)
            .map_err(|e| format!("init AES-256-GCM: {e}"))?;
        let ct = cipher
            .encrypt(Nonce::from_slice(&iv), plaintext.as_slice())
            .map_err(|e| format!("encrypt credentials: {e}"))?;
        Ok(EncryptedEnvelope {
            v: 1,
            alg: "aes-256-gcm".to_owned(),
            iv: B64_STD.encode(iv),
            ct: B64_STD.encode(ct),
        })
    }

    fn decrypt_credentials(
        &self,
        env: &EncryptedEnvelope,
    ) -> Result<HashMap<String, StoredGoogleAiPlanCredential>, String> {
        if env.v != 1 || env.alg != "aes-256-gcm" {
            return Err(format!(
                "unsupported credential envelope version={} alg={}",
                env.v, env.alg
            ));
        }
        let iv = B64_STD
            .decode(&env.iv)
            .map_err(|e| format!("decode iv: {e}"))?;
        if iv.len() != 12 {
            return Err("invalid AES-GCM iv length".to_owned());
        }
        let ct = B64_STD
            .decode(&env.ct)
            .map_err(|e| format!("decode ct: {e}"))?;
        let cipher = Aes256Gcm::new_from_slice(&self.cipher_key)
            .map_err(|e| format!("init AES-256-GCM: {e}"))?;
        let plaintext = cipher
            .decrypt(Nonce::from_slice(&iv), ct.as_slice())
            .map_err(|_| {
                "failed to decrypt google_ai_plan_credentials (wrong key or tampered data)"
                    .to_owned()
            })?;
        serde_json::from_slice(&plaintext)
            .map_err(|e| format!("parse decrypted credentials JSON: {e}"))
    }

    // ========================================================================
    // Credential Access & Per-Account Refresh Lock
    // ========================================================================

    pub fn get_credential_status(&self, env_id: &str) -> GoogleAiPlanCredentialStatus {
        self.credentials
            .read()
            .get(env_id)
            .map(StoredGoogleAiPlanCredential::to_public_status)
            .unwrap_or_default()
    }

    pub fn list_credential_statuses(&self) -> BTreeMap<String, GoogleAiPlanCredentialStatus> {
        self.credentials
            .read()
            .iter()
            .map(|(k, v)| (k.clone(), v.to_public_status()))
            .collect()
    }

    pub fn is_account_ready(&self, env_id: &str) -> bool {
        self.credentials
            .read()
            .get(env_id)
            .is_some_and(StoredGoogleAiPlanCredential::is_ready)
    }

    pub fn ready_account_ids(&self) -> Vec<String> {
        self.credentials
            .read()
            .iter()
            .filter(|(_, c)| c.is_ready())
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub async fn save_credential(
        &self,
        env_id: &str,
        cred: StoredGoogleAiPlanCredential,
    ) -> Result<(), String> {
        self.credentials.write().insert(env_id.to_owned(), cred);
        self.persist_credentials().await
    }

    pub async fn remove_credential(&self, env_id: &str) -> Result<bool, String> {
        let removed = self.credentials.write().remove(env_id).is_some();
        self.refresh_locks.remove(env_id);
        if removed {
            self.persist_credentials().await?;
        }
        Ok(removed)
    }

    pub async fn mark_reauth_required(&self, env_id: &str, reason: &str) -> Result<(), String> {
        let changed = {
            let mut guard = self.credentials.write();
            if let Some(c) = guard.get_mut(env_id) {
                c.reauth_required = true;
                c.last_error = Some(reason.to_owned());
                c.updated_at_ms = current_time_ms();
                true
            } else {
                false
            }
        };
        if changed {
            self.persist_credentials().await?;
        }
        Ok(())
    }

    fn refresh_lock_for(&self, env_id: &str) -> Arc<AsyncMutex<()>> {
        const MAX_REFRESH_LOCKS: usize = 512;
        if !self.refresh_locks.contains_key(env_id) && self.refresh_locks.len() >= MAX_REFRESH_LOCKS
        {
            // Evict idle locks with no active holder/waiter outside the map.
            self.refresh_locks
                .retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        self.refresh_locks
            .entry(env_id.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    /// Returns a valid OAuth Bearer access token for `env_id`, proactively refreshing 1 minute
    /// before expiry under a per-account async lock so concurrent requests never double-refresh.
    pub async fn get_valid_access_token(
        &self,
        env_id: &str,
        http_client: &reqwest::Client,
        config: &GoogleAiPlanConfig,
        force_refresh: bool,
    ) -> Result<String, GoogleAiPlanOAuthError> {
        let now_ms = current_time_ms();
        if !force_refresh {
            let guard = self.credentials.read();
            let cred = guard.get(env_id).ok_or_else(|| {
                GoogleAiPlanOAuthError::ReauthRequired(format!(
                    "Account '{env_id}' is not signed in to Google AI Plan. Run /login to sign in again."
                ))
            })?;
            if cred.reauth_required {
                return Err(GoogleAiPlanOAuthError::ReauthRequired(
                    cred.last_error
                        .clone()
                        .unwrap_or_else(|| "Run /login to sign in again.".to_owned()),
                ));
            }
            if !cred.access_token.trim().is_empty()
                && cred.expires_at_ms > now_ms.saturating_add(PROACTIVE_REFRESH_WINDOW_MS)
            {
                return Ok(cred.access_token.clone());
            }
        }

        let lock = self.refresh_lock_for(env_id);
        let _guard = lock.lock().await;

        // Re-check inside per-account lock in case a concurrent request just refreshed.
        let snapshot = {
            let guard = self.credentials.read();
            let cred = guard.get(env_id).ok_or_else(|| {
                GoogleAiPlanOAuthError::ReauthRequired(format!(
                    "Account '{env_id}' is not signed in to Google AI Plan. Run /login to sign in again."
                ))
            })?;
            if cred.reauth_required && !force_refresh {
                return Err(GoogleAiPlanOAuthError::ReauthRequired(
                    cred.last_error
                        .clone()
                        .unwrap_or_else(|| "Run /login to sign in again.".to_owned()),
                ));
            }
            let now2 = current_time_ms();
            if !force_refresh
                && !cred.access_token.trim().is_empty()
                && cred.expires_at_ms > now2.saturating_add(PROACTIVE_REFRESH_WINDOW_MS)
            {
                return Ok(cred.access_token.clone());
            }
            cred.clone()
        };

        if !config.oauth_client_configured() {
            return Err(GoogleAiPlanOAuthError::InvalidInput(
                "Google AI Plan OAuth client_id and client_secret are not configured; configure them in Panel Settings or via VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_ID / VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_SECRET"
                    .to_owned(),
            ));
        }

        let mut oauth_creds = OAuthClientCredentials::new(
            config.oauth_client_id.clone(),
            config.oauth_client_secret.clone(),
            config.user_agent.clone(),
        );
        if let Some(override_url) = self.effective_token_url() {
            oauth_creds = oauth_creds.with_token_url(override_url);
        }

        match refresh_oauth_token(
            http_client,
            &oauth_creds,
            &snapshot.refresh_token,
            &snapshot.dpop_key,
            snapshot.dpop_nonce.as_deref(),
        )
        .await
        {
            Ok(refreshed) => {
                let fresh_access = refreshed.access_token.clone();
                {
                    let mut guard = self.credentials.write();
                    if let Some(entry) = guard.get_mut(env_id) {
                        entry.access_token = refreshed.access_token;
                        entry.expires_at_ms = refreshed.expires_at_ms;
                        entry.dpop_nonce = refreshed.dpop_nonce;
                        entry.reauth_required = false;
                        entry.last_error = None;
                        entry.updated_at_ms = current_time_ms();
                    }
                }
                if let Err(e) = self.persist_credentials().await {
                    warn!(env_id = %env_id, error = %e, "failed to persist refreshed Google AI Plan token");
                }
                Ok(fresh_access)
            }
            Err(err) => {
                if err.is_reauth_required() {
                    let _ = self.mark_reauth_required(env_id, &err.to_string()).await;
                }
                Err(err)
            }
        }
    }

    // ========================================================================
    // Per-Account Transport Mode & Standalone Environments
    // ========================================================================

    pub fn get_transport_mode(&self, env_id: &str) -> GoogleAiPlanTransportMode {
        if let Some(&mode) = self.transport_modes.read().get(env_id) {
            return mode;
        }
        if self.is_standalone_env(env_id) {
            return GoogleAiPlanTransportMode::GoogleAiPlan;
        }
        GoogleAiPlanTransportMode::Inherit
    }

    pub fn resolve_effective_transport(
        &self,
        env_id: &str,
        config: &GoogleAiPlanConfig,
    ) -> GoogleAiPlanDefaultTransport {
        if self.is_standalone_env(env_id) {
            return GoogleAiPlanDefaultTransport::GoogleAiPlan;
        }
        let mode = self.get_transport_mode(env_id);
        if mode == GoogleAiPlanTransportMode::Inherit && !config.enabled {
            return GoogleAiPlanDefaultTransport::CragGemini;
        }
        mode.resolve(config.default_transport)
    }

    pub fn list_transport_modes(&self) -> BTreeMap<String, GoogleAiPlanTransportMode> {
        self.transport_modes
            .read()
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    pub async fn set_transport_mode(
        &self,
        env_id: &str,
        mode: GoogleAiPlanTransportMode,
    ) -> Result<(), String> {
        let trimmed = env_id.trim();
        if trimmed.is_empty() {
            return Err("env_id must not be empty".to_owned());
        }
        let _guard = self.slot_prefs_lock.lock().await;
        {
            let mut guard = self.transport_modes.write();
            if mode == GoogleAiPlanTransportMode::Inherit {
                guard.remove(trimmed);
            } else {
                guard.insert(trimmed.to_owned(), mode);
            }
        }
        self.persist_transport_mode_to_slot_prefs_locked(trimmed, mode)
            .await
    }

    pub fn is_standalone_env(&self, env_id: &str) -> bool {
        self.standalone_envs.read().contains_key(env_id)
    }

    pub fn get_standalone_env(&self, env_id: &str) -> Option<StandaloneGoogleAiPlanEnv> {
        self.standalone_envs.read().get(env_id).cloned()
    }

    pub fn list_standalone_envs(&self) -> Vec<StandaloneGoogleAiPlanEnv> {
        self.standalone_envs.read().values().cloned().collect()
    }

    pub async fn upsert_standalone_env(
        &self,
        env: StandaloneGoogleAiPlanEnv,
    ) -> Result<StandaloneGoogleAiPlanEnv, String> {
        validate_env_id(&env.id)?;
        let mut clean = env;
        clean.name = clean.name.trim().to_owned();
        if clean.name.is_empty() {
            clean.name = clean.id.clone();
        }
        if clean.name.len() > 80 {
            return Err("account name must be at most 80 characters".to_owned());
        }
        clean.schedule_level = clean.schedule_level.map(|lvl| lvl.clamp(1, 10));
        clean.weight = clean.weight.clamp(1, 100);
        clean.proxy_id = clean
            .proxy_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        clean.proxy_url = clean
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_proxy_url)
            .transpose()?;
        clean.pool_ids = {
            let mut ids: Vec<String> = clean
                .pool_ids
                .iter()
                .map(|p| p.trim().to_owned())
                .filter(|p| !p.is_empty())
                .collect();
            ids.sort();
            ids.dedup();
            ids
        };
        let now = current_time_ms();
        if clean.created_at_ms == 0 {
            clean.created_at_ms = now;
        }
        clean.updated_at_ms = now;

        self.standalone_envs
            .write()
            .insert(clean.id.clone(), clean.clone());
        // Default transport mode for a brand-new standalone account is `google_ai_plan`.
        {
            let _guard = self.slot_prefs_lock.lock().await;
            if !self.transport_modes.read().contains_key(&clean.id) {
                self.transport_modes
                    .write()
                    .insert(clean.id.clone(), GoogleAiPlanTransportMode::GoogleAiPlan);
                let _ = self
                    .persist_transport_mode_to_slot_prefs_locked(
                        &clean.id,
                        GoogleAiPlanTransportMode::GoogleAiPlan,
                    )
                    .await;
            }
        }
        self.persist_standalone_envs().await?;
        Ok(clean)
    }

    pub async fn delete_standalone_env(&self, env_id: &str) -> Result<bool, String> {
        let removed = self.standalone_envs.write().remove(env_id).is_some();
        if !removed {
            return Ok(false);
        }
        let _ = self.remove_credential(env_id).await;
        {
            let _guard = self.slot_prefs_lock.lock().await;
            self.transport_modes.write().remove(env_id);
            let _ = self
                .persist_transport_mode_to_slot_prefs_locked(
                    env_id,
                    GoogleAiPlanTransportMode::Inherit,
                )
                .await;
        }
        self.persist_standalone_envs().await?;
        Ok(true)
    }

    /// Whether Google `reset_priority` is enabled (defaults to `true`).
    /// Reads the vendor-projected routing snapshot so migrated `vendors.google.scheduler.reset_priority`
    /// is honored instead of a stale top-level `/pool/reset_priority` path.
    pub fn reset_priority_enabled(&self) -> bool {
        self.fleet_store()
            .map(|f| {
                let snap = f.routing_for_vendor(f.routing(), "google");
                snap.raw.pointer("/pool/reset_priority") != Some(&Value::Bool(false))
            })
            .unwrap_or(true)
    }

    /// Resolve `(weight_tier_mode, weight_tier, auto_weight_tier)` for a standalone Google AI Plan
    /// account using its optional manual `schedule_level`, global `routing.pool.reset_priority`,
    /// and the scheduler's live `quota_reset_7d_at_ms`.
    pub fn resolve_standalone_schedule_tier(
        &self,
        env: &StandaloneGoogleAiPlanEnv,
        live_reset_7d_at_ms: Option<u64>,
        now_ms: u64,
    ) -> (WeightTierMode, u16, Option<u16>) {
        if let Some(manual_level) = env.schedule_level {
            return (WeightTierMode::Manual, manual_level.clamp(1, 10), None);
        }
        if !self.reset_priority_enabled() {
            return (WeightTierMode::Manual, 1, None);
        }
        let tier = match live_reset_7d_at_ms.filter(|&ms| ms > now_ms) {
            Some(reset_ms) => {
                let full_days = (reset_ms - now_ms) / scheduler_proto::AUTO_WEIGHT_TIER_DAY_MS;
                7u64.saturating_sub(full_days).clamp(1, 7) as u16
            }
            None => 1,
        };
        (WeightTierMode::Auto7dReset, tier, Some(tier))
    }

    /// Registers all standalone Google AI Plan accounts AND augments ready shared CRAGGemini
    /// accounts into `SchedulerEngine` via the version-neutral external overlay
    /// (`sync_external_nodes_with_augments`) inside `__virtual_gemini__` and `__virtual_all__`.
    ///
    /// - Never bumps `config_version` or flips `control_plane_bootstrapped` (preserving Node
    ///   `/internal/v1/bootstrap` & `/internal/v1/config/sync` monotonicity and DB hydration).
    /// - Survives subsequent Node `bootstrap`/`sync_config` pushes atomically with zero gap.
    /// - Advertises all 4 official Google AI Plan models alongside CRAGGemini models on ready
    ///   shared accounts whose `supported_models` list is non-empty.
    /// - Re-enables CRAG-side disabled/unlicensed shared accounts explicitly set to
    ///   `transport_mode = google_ai_plan` (while still strictly honoring manual `schedulable == false`).
    /// - Immediately removes deleted standalone accounts and evicts their sticky bindings.
    pub fn sync_standalone_envs_to_scheduler(&self, engine: &SchedulerEngine) {
        let now_ms = engine.now_ms();
        let official_models: Vec<CompactString> = GOOGLE_AI_PLAN_MODELS
            .iter()
            .map(|m| CompactString::const_new(m.id))
            .collect();
        let standalone = self.list_standalone_envs();
        let standalone_ids: HashSet<&str> = standalone.iter().map(|e| e.id.as_str()).collect();
        let nodes: Vec<BackendNodeConfig> = standalone
            .iter()
            .map(|env| {
                let node_key = CompactString::from(format!("gemini_env:{}", env.id));
                let cred_ready = self.is_account_ready(&env.id);
                let node_enabled = env.schedulable && cred_ready;
                let live_reset_7d_at_ms = engine.node_live_quota_reset_7d_at_ms(node_key.as_str());
                let (weight_tier_mode, weight_tier, auto_weight_tier) =
                    self.resolve_standalone_schedule_tier(env, live_reset_7d_at_ms, now_ms);
                BackendNodeConfig {
                    node_key,
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::from(env.id.as_str()),
                    provider: Provider::Google,
                    protocol: Some(CompactString::const_new("gemini")),
                    owner_id: None,
                    plan_tier: Some(CompactString::const_new("google_ai_ultra")),
                    weight_tier_mode,
                    weight_tier,
                    auto_weight_tier,
                    sub_weight: env.weight.clamp(1, 100),
                    supported_models: official_models.clone(),
                    capacity: NodeCapacityConfig {
                        max_concurrency: 4,
                        ..Default::default()
                    },
                    enabled: node_enabled,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: None,
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                }
            })
            .collect();

        let mut ready_shared_ids: Vec<String> = self
            .ready_account_ids()
            .into_iter()
            .filter(|id| !standalone_ids.contains(id.as_str()))
            .collect();
        ready_shared_ids.sort();
        let augments: Vec<ExistingNodeAugment> = ready_shared_ids
            .into_iter()
            .map(|env_id| {
                let is_explicit_gap =
                    self.get_transport_mode(&env_id) == GoogleAiPlanTransportMode::GoogleAiPlan;
                let manually_disabled = self.is_shared_env_manually_disabled(&env_id);
                let allow_crag_bypass = is_explicit_gap && !manually_disabled;
                ExistingNodeAugment {
                    node_key: CompactString::from(format!("gemini_env:{env_id}")),
                    extra_supported_models: official_models.clone(),
                    force_enable_if_disabled: allow_crag_bypass,
                    bypass_crag_license_gate: allow_crag_bypass,
                }
            })
            .collect();

        // Explicit custom (non-virtual) pool memberships from each account's `pool_ids`
        // field (#4162 option 2): a `strict_pool` key whose default pool is a custom group
        // can schedule onto the standalone accounts that opted into that pool. Pool ids are
        // validated against the live engine config (typos / deleted pools are skipped, never
        // invented), and the built-in virtual memberships are always kept. Accounts without
        // explicit memberships stay in the virtual pools only, so the actionable-hint 503
        // boundary for custom pools is unchanged.
        let mut pool_ids: Vec<CompactString> = vec![
            CompactString::const_new("__virtual_gemini__"),
            CompactString::const_new("__virtual_all__"),
        ];
        let mut explicit_ids: Vec<&str> = standalone
            .iter()
            .flat_map(|env| env.pool_ids.iter().map(|p| p.as_str()))
            .collect();
        explicit_ids.sort_unstable();
        explicit_ids.dedup();
        for id in explicit_ids {
            if id.starts_with("__virtual") {
                continue;
            }
            let exists = engine
                .config_snapshot()
                .raw
                .pools
                .iter()
                .any(|p| p.id.as_str() == id);
            if exists && !pool_ids.iter().any(|p| p.as_str() == id) {
                pool_ids.push(CompactString::from(id));
            }
        }
        let pool_id_refs: Vec<&str> = pool_ids.iter().map(|p| p.as_str()).collect();
        engine.sync_external_nodes_with_augments("google_ai_plan", nodes, augments, &pool_id_refs);
    }

    async fn resolve_proxy_id_fail_closed(
        &self,
        env_id: &str,
        proxy_id: &str,
        inline_fallback_without_pg: Option<&str>,
    ) -> Result<Option<String>, String> {
        if let Some(pg) = &self.persistence {
            match pg.resolve_proxy_by_id(proxy_id).await {
                Ok(ProxyIdLookup::Url(url)) => normalize_proxy_url(&url).map(Some),
                Ok(ProxyIdLookup::LocalDirect) => Ok(None),
                Ok(ProxyIdLookup::Unavailable) => Err(format!(
                    "configured proxy_id '{proxy_id}' for account '{env_id}' is missing, disabled, dead, or deleted"
                )),
                Err(e) => Err(format!(
                    "failed to resolve proxy_id '{proxy_id}' for account '{env_id}': {e}"
                )),
            }
        } else if let Some(url) = inline_fallback_without_pg {
            normalize_proxy_url(url).map(Some)
        } else {
            Err(format!(
                "configured proxy_id '{proxy_id}' for account '{env_id}' cannot be resolved (database unavailable)"
            ))
        }
    }

    /// Queries the authoritative `gemini-host` control Unix socket (`POST /get {"id": env_id}`)
    /// for a shared CRAGGemini account's bound `proxy_id`.
    ///
    /// - Returns `Ok(None)` when no explicit socket is configured and the default socket does not
    ///   exist (e.g. standalone-only gateway without `gemini-host`), or when `gemini-host` returns 404.
    /// - Fails CLOSED (`Err(...)`) when `gemini-host` is expected/present but unreachable, timed
    ///   out, or returns an HTTP error/malformed JSON so a shared account never leaks direct host IP.
    #[cfg(unix)]
    async fn lookup_gemini_host_proxy_id(
        &self,
        env_id: &str,
        bypass_cache: bool,
    ) -> Result<Option<String>, String> {
        let override_path = self.gemini_host_socket_override.read().clone();
        let env_socket = std::env::var("KIN_GEMINI_HOST_SOCKET").ok();
        let (socket_path, is_explicit) =
            resolve_gemini_host_socket_path(override_path.as_deref(), env_socket.as_deref());
        if !socket_path.exists() && !is_explicit {
            return Ok(None);
        }
        if !bypass_cache {
            if let Some(entry) = self.host_proxy_cache.get(env_id) {
                if entry.1.elapsed() < HOST_PROXY_CACHE_TTL {
                    return Ok(entry.0.clone());
                }
            }
        }

        let stream = match tokio::time::timeout(
            HOST_PROXY_LOOKUP_TIMEOUT,
            tokio::net::UnixStream::connect(&socket_path),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                return Err(format!(
                    "failed to query gemini-host proxy binding for '{env_id}' ({}): {e}",
                    socket_path.display()
                ));
            }
            Err(_) => {
                return Err(format!(
                    "timed out connecting to gemini-host ({}) for '{env_id}' proxy lookup",
                    socket_path.display()
                ));
            }
        };

        let (mut sender, conn) = match tokio::time::timeout(
            HOST_PROXY_LOOKUP_TIMEOUT,
            hyper::client::conn::http1::handshake(TokioIo::new(stream)),
        )
        .await
        {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => {
                return Err(format!(
                    "gemini-host HTTP handshake failed for '{env_id}': {e}"
                ));
            }
            Err(_) => {
                return Err(format!(
                    "gemini-host HTTP handshake timed out for '{env_id}'"
                ));
            }
        };
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let payload = serde_json::json!({ "id": env_id }).to_string();
        let req = Request::builder()
            .method("POST")
            .uri("/get")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(payload)))
            .map_err(|e| format!("build gemini-host /get request: {e}"))?;

        let resp =
            match tokio::time::timeout(HOST_PROXY_LOOKUP_TIMEOUT, sender.send_request(req)).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    return Err(format!(
                        "gemini-host /get request failed for '{env_id}': {e}"
                    ));
                }
                Err(_) => {
                    return Err(format!("gemini-host /get request timed out for '{env_id}'"));
                }
            };

        let status = resp.status();
        let mut body_bytes = Vec::new();
        let mut body = resp.into_body();
        while let Some(frame_res) =
            match tokio::time::timeout(HOST_PROXY_LOOKUP_TIMEOUT, body.frame()).await {
                Ok(next) => next,
                Err(_) => {
                    return Err(format!(
                        "timed out reading gemini-host /get body for '{env_id}'"
                    ));
                }
            }
        {
            let frame =
                frame_res.map_err(|e| format!("read gemini-host /get body for '{env_id}': {e}"))?;
            if let Some(chunk) = frame.data_ref() {
                if body_bytes.len().saturating_add(chunk.len()) > HOST_PROXY_MAX_BODY_BYTES {
                    return Err(format!(
                        "gemini-host /get response exceeded {} bytes for '{env_id}'",
                        HOST_PROXY_MAX_BODY_BYTES
                    ));
                }
                body_bytes.extend_from_slice(chunk);
            }
        }

        if status == StatusCode::NOT_FOUND {
            self.host_proxy_cache
                .insert(env_id.to_owned(), (None, Instant::now()));
            return Ok(None);
        }
        if !status.is_success() {
            return Err(format!(
                "gemini-host /get returned HTTP {} for account '{env_id}'",
                status.as_u16()
            ));
        }

        let parsed: Value = serde_json::from_slice(&body_bytes)
            .map_err(|e| format!("invalid JSON from gemini-host /get for '{env_id}': {e}"))?;
        let proxy_id = parsed
            .get("proxy_id")
            .or_else(|| parsed.get("env").and_then(|e| e.get("proxy_id")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.host_proxy_cache
            .insert(env_id.to_owned(), (proxy_id.clone(), Instant::now()));
        Ok(proxy_id)
    }

    #[cfg(not(unix))]
    async fn lookup_gemini_host_proxy_id(
        &self,
        _env_id: &str,
        _bypass_cache: bool,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Resolves the normalized outbound proxy URL (`socks5h://...` or `http://...`) for `env_id`.
    /// Checks:
    /// 1. `explicit_override`
    /// 2. Standalone account (`proxy_id` fail-closed / inline `proxy_url`, returning `Ok(None)` if neither)
    /// 3. Shared CRAGGemini `FleetSnapshotStore` (`proxy_id` fail-closed / non-dataplane inline `proxy_url`)
    /// 4. Authoritative `gemini-host` control UDS `POST /get` (`proxy_id` fail-closed; host errors fail closed)
    /// 5. Legacy PG `proxies.bound_vm_id`
    pub async fn resolve_proxy_url(
        &self,
        env_id: &str,
        explicit_override: Option<&str>,
    ) -> Result<Option<String>, String> {
        self.resolve_proxy_url_with_options(env_id, explicit_override, false)
            .await
    }

    /// Same as [`Self::resolve_proxy_url`], bypassing the short-lived `gemini-host` UDS cache
    /// (used by panel diagnostics: probe / OAuth start / OAuth refresh).
    pub async fn resolve_proxy_url_fresh(
        &self,
        env_id: &str,
        explicit_override: Option<&str>,
    ) -> Result<Option<String>, String> {
        self.resolve_proxy_url_with_options(env_id, explicit_override, true)
            .await
    }

    /// Checks whether a normalized proxy URL is permitted under `proxy_pool_config.ipv6_enabled`
    /// (fail-closed: IPv6 proxy hosts are rejected when IPv6 egress is disabled).
    async fn enforce_proxy_ipv6_policy(&self, url: &str) -> Result<(), String> {
        let ipv6_host = url::Url::parse(url)
            .ok()
            .is_some_and(|u| matches!(u.host(), Some(url::Host::Ipv6(_))));
        if !ipv6_host {
            return Ok(());
        }
        let ipv6_enabled = match &self.persistence {
            Some(pg) => pg.load_proxy_pool_ipv6_enabled().await.unwrap_or(false),
            None => false,
        };
        if !ipv6_enabled {
            return Err(
                "ipv6_disabled: proxy uses an IPv6 address while IPv6 egress is disabled"
                    .to_owned(),
            );
        }
        Ok(())
    }

    async fn resolve_proxy_url_with_options(
        &self,
        env_id: &str,
        explicit_override: Option<&str>,
        bypass_host_cache: bool,
    ) -> Result<Option<String>, String> {
        let resolved = self
            .resolve_proxy_url_inner(env_id, explicit_override, bypass_host_cache)
            .await?;
        if let Some(ref url) = resolved {
            self.enforce_proxy_ipv6_policy(url).await?;
        }
        Ok(resolved)
    }

    async fn resolve_proxy_url_inner(
        &self,
        env_id: &str,
        explicit_override: Option<&str>,
        bypass_host_cache: bool,
    ) -> Result<Option<String>, String> {
        if let Some(raw) = explicit_override.map(str::trim).filter(|s| !s.is_empty()) {
            return normalize_proxy_url(raw).map(Some);
        }
        if let Some(env) = self.get_standalone_env(env_id) {
            let inline_url = env
                .proxy_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(pid) = env
                .proxy_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return self
                    .resolve_proxy_id_fail_closed(env_id, pid, inline_url)
                    .await;
            }
            if let Some(url) = inline_url {
                return normalize_proxy_url(url).map(Some);
            }
            return Ok(None);
        }
        if let Some(vm) = self.lookup_fleet_vm(env_id) {
            let inline_url = vm
                .proxy_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !is_http_dataplane_target(&vm, s));
            if let Some(pid) = vm
                .proxy_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return self
                    .resolve_proxy_id_fail_closed(env_id, pid, inline_url)
                    .await;
            }
            if let Some(url) = inline_url {
                return normalize_proxy_url(url).map(Some);
            }
        }
        if let Some(pid) = self
            .lookup_gemini_host_proxy_id(env_id, bypass_host_cache)
            .await?
        {
            return self.resolve_proxy_id_fail_closed(env_id, &pid, None).await;
        }
        if let Some(pg) = &self.persistence {
            let candidates = vec![
                format!("gemini:{env_id}"),
                format!("gemini_env:{env_id}"),
                env_id.to_owned(),
            ];
            match pg.load_proxy_for_bound_targets(&candidates).await {
                Ok(Some((_pid, url))) => return normalize_proxy_url(&url).map(Some),
                Ok(None) => {}
                Err(e) => {
                    return Err(format!(
                        "failed to resolve bound proxy for account '{env_id}': {e}"
                    ));
                }
            }
        }
        Ok(None)
    }

    // ========================================================================
    // OAuth Loopback + Manual Callback Session Manager
    // ========================================================================

    /// Starts a Google AI Plan OAuth login session for `env_id`:
    /// - Generates PKCE S256 verifier/challenge, `state`, `nonce`, and a fresh P-256 DPoP keypair.
    /// - Binds a loopback HTTP server on `127.0.0.1:0` serving `/oauth2callback` with timeout.
    /// - Returns the authorization URL and session metadata so the user can either complete via
    ///   loopback redirect OR paste the final browser URL into `complete_oauth_login`.
    pub async fn start_oauth_login(
        self: &Arc<Self>,
        env_id: &str,
        config: &GoogleAiPlanConfig,
        http_client_builder: impl Fn(Option<&str>) -> Result<reqwest::Client, String>
        + Send
        + Sync
        + 'static,
        proxy_url: Option<String>,
    ) -> Result<OAuthSessionPublicView, GoogleAiPlanOAuthError> {
        let trimmed_env = env_id.trim();
        if trimmed_env.is_empty() {
            return Err(GoogleAiPlanOAuthError::InvalidInput(
                "env_id must not be empty".to_owned(),
            ));
        }
        if !config.oauth_client_configured() {
            return Err(GoogleAiPlanOAuthError::InvalidInput(
                "Google AI Plan OAuth client_id and client_secret are not configured; configure them in Panel Settings or via VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_ID / VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_SECRET"
                    .to_owned(),
            ));
        }

        let pkce = generate_pkce()?;
        let state = random_base64url_token(32)?;
        let nonce = random_base64url_token(32)?;
        let dpop_key = generate_dpop_key()?;
        let session_id = random_base64url_token(18)?;

        // Bind loopback-only on an ephemeral port (`127.0.0.1:0`, never `0.0.0.0`, per RFC 8252 & pi#12614).
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
            GoogleAiPlanOAuthError::Upstream(format!("failed to bind OAuth loopback listener: {e}"))
        })?;
        let local_port = listener
            .local_addr()
            .map_err(|e| GoogleAiPlanOAuthError::Upstream(format!("local_addr failed: {e}")))?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{local_port}{OAUTH_CALLBACK_PATH}");
        let auth_url = build_authorize_url(
            &config.oauth_client_id,
            &redirect_uri,
            &pkce.challenge,
            &state,
            &nonce,
        )?;

        let mut client_creds = OAuthClientCredentials::new(
            config.oauth_client_id.clone(),
            config.oauth_client_secret.clone(),
            config.user_agent.clone(),
        );
        if let Some(override_url) = self.effective_token_url() {
            client_creds = client_creds.with_token_url(override_url);
        }

        let timeout_ms = config.oauth_timeout_ms;
        let expires_at_ms = current_time_ms().saturating_add(timeout_ms);
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

        let session = PendingOAuthSession {
            session_id: session_id.clone(),
            env_id: trimmed_env.to_owned(),
            auth_url: auth_url.clone(),
            redirect_uri: redirect_uri.clone(),
            expected_state: state.clone(),
            verifier: pkce.verifier.clone(),
            nonce: nonce.clone(),
            dpop_key: dpop_key.clone(),
            client_creds: client_creds.clone(),
            proxy_url: proxy_url.clone(),
            status: OAuthSessionState::Pending,
            error: None,
            email: None,
            expires_at_ms,
            cancel_tx: Some(cancel_tx),
        };
        let public_view = session.to_public();

        {
            let mut sessions = self.oauth_sessions.lock().await;
            // Cancel any prior pending session for this env_id.
            if let Some(mut old) = sessions.remove(trimmed_env) {
                if let Some(tx) = old.cancel_tx.take() {
                    let _ = tx.send(());
                }
            }
            sessions.insert(trimmed_env.to_owned(), session);
        }

        // Spawn loopback callback server task.
        let store_ref = Arc::clone(self);
        let env_owned = trimmed_env.to_owned();
        let session_id_owned = session_id.clone();
        let http_builder = Arc::new(http_client_builder);

        tokio::spawn(async move {
            let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms));
            tokio::pin!(deadline);
            let mut cancel_rx = cancel_rx;

            loop {
                tokio::select! {
                    _ = &mut cancel_rx => {
                        break;
                    }
                    _ = &mut deadline => {
                        let mut sessions = store_ref.oauth_sessions.lock().await;
                        if let Some(s) = sessions.get_mut(&env_owned) {
                            if s.session_id == session_id_owned && s.status == OAuthSessionState::Pending {
                                s.status = OAuthSessionState::Expired;
                                s.error = Some("Google sign-in timed out".to_owned());
                            }
                        }
                        break;
                    }
                    accept_res = listener.accept() => {
                        let Ok((stream, _)) = accept_res else {
                            break;
                        };
                        let store_for_req = Arc::clone(&store_ref);
                        let env_for_req = env_owned.clone();
                        let sid_for_req = session_id_owned.clone();
                        let builder_for_req = Arc::clone(&http_builder);
                        let done_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
                        let done_for_req = Arc::clone(&done_flag);

                        let svc = service_fn(move |req: Request<Incoming>| {
                            let store_req = Arc::clone(&store_for_req);
                            let env_req = env_for_req.clone();
                            let sid_req = sid_for_req.clone();
                            let builder_req = Arc::clone(&builder_for_req);
                            let done_req = Arc::clone(&done_for_req);
                            async move {
                                let uri_path = req.uri().path();
                                if uri_path != OAUTH_CALLBACK_PATH {
                                    return Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::NOT_FOUND)
                                            .header("content-type", "text/plain; charset=utf-8")
                                            .body(Full::new(Bytes::from("Not found")))
                                            .unwrap(),
                                    );
                                }
                                let full_url = format!(
                                    "http://127.0.0.1{}",
                                    req.uri().path_and_query().map_or(OAUTH_CALLBACK_PATH, |pq| pq.as_str())
                                );
                                match store_req
                                    .complete_oauth_callback_internal(
                                        &env_req,
                                        Some(&sid_req),
                                        &full_url,
                                        |p| builder_req(p),
                                    )
                                    .await
                                {
                                    Ok(view) => {
                                        done_req.store(true, std::sync::atomic::Ordering::Release);
                                        let email_note = view
                                            .email
                                            .as_deref()
                                            .map(|e| format!(" ({})", html_escape(e)))
                                            .unwrap_or_default();
                                        let html = format!(
                                            "<!doctype html><html><body style=\"font-family:sans-serif;padding:2rem\"><h2>Signed in to Google AI Ultra plan{email_note}</h2><p>You can close this window and return to vm2api.</p></body></html>"
                                        );
                                        Ok(Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "text/html; charset=utf-8")
                                            .body(Full::new(Bytes::from(html)))
                                            .unwrap())
                                    }
                                    Err(err) => {
                                        done_req.store(true, std::sync::atomic::Ordering::Release);
                                        let escaped = html_escape(&err.to_string());
                                        let html = format!(
                                            "<!doctype html><html><body style=\"font-family:sans-serif;padding:2rem\"><h2>Google sign-in failed</h2><p>{escaped}</p></body></html>"
                                        );
                                        Ok(Response::builder()
                                            .status(StatusCode::BAD_REQUEST)
                                            .header("content-type", "text/html; charset=utf-8")
                                            .body(Full::new(Bytes::from(html)))
                                            .unwrap())
                                    }
                                }
                            }
                        });

                        let _ = http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                        if done_flag.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                    }
                }
            }
        });

        Ok(public_view)
    }

    /// Completes an active OAuth session from a manually pasted browser callback URL.
    pub async fn complete_oauth_login(
        &self,
        env_id: &str,
        session_id: Option<&str>,
        callback_url: &str,
        http_client_builder: impl Fn(Option<&str>) -> Result<reqwest::Client, String>,
    ) -> Result<OAuthSessionPublicView, GoogleAiPlanOAuthError> {
        self.complete_oauth_callback_internal(env_id, session_id, callback_url, http_client_builder)
            .await
    }

    async fn complete_oauth_callback_internal(
        &self,
        env_id: &str,
        session_id: Option<&str>,
        callback_url: &str,
        http_client_builder: impl Fn(Option<&str>) -> Result<reqwest::Client, String>,
    ) -> Result<OAuthSessionPublicView, GoogleAiPlanOAuthError> {
        let (expected_state, verifier, nonce, dpop_key, redirect_uri, client_creds, proxy_url, sid) = {
            let sessions = self.oauth_sessions.lock().await;
            let session = sessions.get(env_id).ok_or_else(|| {
                GoogleAiPlanOAuthError::InvalidInput(
                    "No active Google AI Plan sign-in session for this account".to_owned(),
                )
            })?;
            if let Some(req_sid) = session_id.filter(|s| !s.trim().is_empty()) {
                if session.session_id != req_sid {
                    return Err(GoogleAiPlanOAuthError::StateMismatch);
                }
            }
            if session.status != OAuthSessionState::Pending {
                return Err(GoogleAiPlanOAuthError::InvalidInput(format!(
                    "Sign-in session is already {:?}",
                    session.status
                )));
            }
            if current_time_ms() > session.expires_at_ms {
                return Err(GoogleAiPlanOAuthError::Upstream(
                    "Google sign-in session expired; start a new sign-in".to_owned(),
                ));
            }
            (
                session.expected_state.clone(),
                session.verifier.clone(),
                session.nonce.clone(),
                session.dpop_key.clone(),
                session.redirect_uri.clone(),
                session.client_creds.clone(),
                session.proxy_url.clone(),
                session.session_id.clone(),
            )
        };

        // Validate `state` STRICTLY BEFORE exchanging the code!
        let code = match parse_and_validate_callback_url(callback_url, &expected_state) {
            Ok(c) => c,
            Err(err) => {
                if !matches!(err, GoogleAiPlanOAuthError::StateMismatch) {
                    let mut sessions = self.oauth_sessions.lock().await;
                    if let Some(s) = sessions.get_mut(env_id) {
                        if s.session_id == sid {
                            s.status = OAuthSessionState::Failed;
                            s.error = Some(err.to_string());
                            if let Some(tx) = s.cancel_tx.take() {
                                let _ = tx.send(());
                            }
                        }
                    }
                }
                return Err(err);
            }
        };

        let http_client =
            http_client_builder(proxy_url.as_deref()).map_err(GoogleAiPlanOAuthError::Upstream)?;

        match exchange_authorization_code(
            &http_client,
            &client_creds,
            &code,
            &verifier,
            &redirect_uri,
            &nonce,
            &dpop_key,
        )
        .await
        {
            Ok(exchanged) => {
                let email = exchanged.email.clone();
                let stored = StoredGoogleAiPlanCredential::from_exchanged(exchanged);
                self.save_credential(env_id, stored)
                    .await
                    .map_err(GoogleAiPlanOAuthError::Upstream)?;

                let mut sessions = self.oauth_sessions.lock().await;
                if let Some(s) = sessions.get_mut(env_id) {
                    if s.session_id == sid {
                        s.status = OAuthSessionState::Completed;
                        s.email = email.clone();
                        s.error = None;
                        if let Some(tx) = s.cancel_tx.take() {
                            let _ = tx.send(());
                        }
                        return Ok(s.to_public());
                    }
                }
                Ok(OAuthSessionPublicView {
                    session_id: sid,
                    env_id: env_id.to_owned(),
                    auth_url: String::new(),
                    redirect_uri,
                    state: OAuthSessionState::Completed,
                    error: None,
                    email,
                    expires_at_ms: current_time_ms(),
                })
            }
            Err(err) => {
                let mut sessions = self.oauth_sessions.lock().await;
                if let Some(s) = sessions.get_mut(env_id) {
                    if s.session_id == sid {
                        s.status = OAuthSessionState::Failed;
                        s.error = Some(err.to_string());
                        if let Some(tx) = s.cancel_tx.take() {
                            let _ = tx.send(());
                        }
                    }
                }
                Err(err)
            }
        }
    }

    pub async fn get_oauth_session_status(&self, env_id: &str) -> Option<OAuthSessionPublicView> {
        let mut sessions = self.oauth_sessions.lock().await;
        let session = sessions.get_mut(env_id)?;
        if session.status == OAuthSessionState::Pending && current_time_ms() > session.expires_at_ms
        {
            session.status = OAuthSessionState::Expired;
            session.error = Some("Google sign-in timed out".to_owned());
            if let Some(tx) = session.cancel_tx.take() {
                let _ = tx.send(());
            }
        }
        Some(session.to_public())
    }
}

fn validate_env_id(id: &str) -> Result<(), String> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("account id must be 1..=64 characters".to_owned());
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err("account id may only contain ASCII letters, digits, '-', '_', '.'".to_owned());
    }
    Ok(())
}

/// Normalizes a proxy URL so `socks5://` resolves DNS remotely via `socks5h://` (matching Node `socks-proxy-agent`).
pub fn normalize_proxy_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("proxy URL must not be empty".to_owned());
    }
    let normalized = if let Some(rest) = trimmed.strip_prefix("socks5://") {
        format!("socks5h://{rest}")
    } else {
        trimmed.to_owned()
    };
    let parsed = Url::parse(&normalized).map_err(|e| format!("invalid proxy URL: {e}"))?;
    match parsed.scheme() {
        "socks5h" | "socks5" | "http" | "https" => Ok(parsed.to_string()),
        other => Err(format!("unsupported proxy scheme '{other}'")),
    }
}

fn derive_or_load_cipher_key(data_dir: &Path) -> Result<[u8; 32], String> {
    let env_secret = [
        "VM2API_DB_SECRET",
        "KIN_DB_SECRET",
        "ADMIN_TOKEN",
        "MASTER_API_KEY",
    ]
    .iter()
    .find_map(|name| {
        std::env::var(name)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    });

    let mut ikm = if let Some(secret) = env_secret {
        secret.into_bytes()
    } else {
        let key_file = data_dir.join(".google-ai-plan-key");
        if key_file.is_file() {
            fs::read(&key_file).map_err(|e| format!("read {}: {e}", key_file.display()))?
        } else {
            if let Some(parent) = key_file.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
            }
            let mut raw = [0u8; 32];
            SystemRandom::new()
                .fill(&mut raw)
                .map_err(|e| format!("generate local key: {e}"))?;
            let encoded = hex::encode(raw);
            fs::write(&key_file, encoded.as_bytes())
                .map_err(|e| format!("write {}: {e}", key_file.display()))?;
            set_mode_0600_best_effort(&key_file);
            encoded.into_bytes()
        }
    };

    let hk = Hkdf::<Sha256>::new(Some(HKDF_SALT), &ikm);
    let mut okm = [0u8; 32];
    hk.expand(HKDF_INFO, &mut okm)
        .map_err(|e| format!("HKDF expand failed: {e}"))?;
    ikm.zeroize();
    Ok(okm)
}

fn set_mode_0600_best_effort(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn is_http_dataplane_target(vm: &VmRuntimeRecord, url: &str) -> bool {
    (url.starts_with("http://") || url.starts_with("https://"))
        && (vm.dataplane.eq_ignore_ascii_case("http")
            || vm.dataplane.eq_ignore_ascii_case("http_mock")
            || vm.dataplane.eq_ignore_ascii_case("acp_http"))
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google_ai_plan::oauth::{current_unix_secs, generate_dpop_key};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use gateway_platform::google_interactions::GOOGLE_AI_PLAN_OAUTH_SCOPES;
    use http_body_util::BodyExt;
    use serde_json::json;

    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vm2api-gap-store-{tag}-{}-{}",
            std::process::id(),
            current_time_ms()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[tokio::test]
    async fn aes_gcm_credential_store_persists_encrypted_and_masks_public_status() {
        let dir = temp_data_dir("enc");
        let store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();
        let dpop = generate_dpop_key().unwrap();
        store
            .save_credential(
                "env-1",
                StoredGoogleAiPlanCredential {
                    access_token: "secret-access-token".to_owned(),
                    refresh_token: "secret-refresh-token".to_owned(),
                    expires_at_ms: current_time_ms() + 3_600_000,
                    dpop_key: dpop.clone(),
                    dpop_nonce: Some("nonce-1".to_owned()),
                    granted_scopes: vec!["openid".to_owned()],
                    email: Some("ultra@example.com".to_owned()),
                    sub: Some("sub-1".to_owned()),
                    reauth_required: false,
                    last_error: None,
                    updated_at_ms: current_time_ms(),
                },
            )
            .await
            .unwrap();

        // Disk file MUST NOT contain plaintext access_token, refresh_token, or dpop_key.d!
        let disk_raw = fs::read_to_string(dir.join("google-ai-plan-store.json")).unwrap();
        assert!(!disk_raw.contains("secret-access-token"));
        assert!(!disk_raw.contains("secret-refresh-token"));
        assert!(!disk_raw.contains(&dpop.d));

        // Reload in a fresh store instance -> decrypts cleanly.
        let reloaded = GoogleAiPlanStore::new(dir.clone(), None).unwrap();
        let status = reloaded.get_credential_status("env-1");
        assert!(status.bound);
        assert!(status.ready);
        assert_eq!(status.email.as_deref(), Some("ultra@example.com"));
        let status_json = serde_json::to_string(&status).unwrap();
        assert!(!status_json.contains("secret-access-token"));
        assert!(!status_json.contains("secret-refresh-token"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn loopback_and_manual_oauth_session_complete_with_state_guard() {
        let dir = temp_data_dir("oauth");
        let store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();

        // Mock token endpoint that reflects the nonce from the session.
        let expected_nonce_holder: Arc<parking_lot::Mutex<String>> =
            Arc::new(parking_lot::Mutex::new(String::new()));
        let nonce_for_srv = Arc::clone(&expected_nonce_holder);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let nh = Arc::clone(&nonce_for_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let nh = Arc::clone(&nh);
                        async move {
                            let _ = req.into_body().collect().await;
                            let nonce = nh.lock().clone();
                            let claims = json!({
                                "iss": "https://accounts.google.com",
                                "aud": "test-cid",
                                "nonce": nonce,
                                "exp": current_unix_secs() + 3600,
                                "email": "loopback@ultra.test",
                                "sub": "sub-lb"
                            });
                            let id_token = format!(
                                "{}.{}.sig",
                                URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#),
                                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
                            );
                            let body = json!({
                                "access_token": "tok-loopback",
                                "refresh_token": "rt-loopback",
                                "expires_in": 3599,
                                "scope": GOOGLE_AI_PLAN_OAUTH_SCOPES,
                                "id_token": id_token
                            })
                            .to_string();
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        store.set_token_url_override(Some(format!("http://127.0.0.1:{port}/token")));
        let cfg = GoogleAiPlanConfig::default()
            .apply_validated_patch(&json!({
                "enabled": true,
                "oauth_client_id": "test-cid",
                "oauth_client_secret": "test-csec"
            }))
            .unwrap();

        let session = store
            .start_oauth_login("env-lb", &cfg, |_| Ok(reqwest::Client::new()), None)
            .await
            .unwrap();
        let parsed = Url::parse(&session.auth_url).unwrap();
        let state = parsed
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let nonce = parsed
            .query_pairs()
            .find(|(k, _)| k == "nonce")
            .unwrap()
            .1
            .into_owned();
        *expected_nonce_holder.lock() = nonce;

        // Wrong state must be rejected BEFORE exchanging and keep session pending!
        let bad = store
            .complete_oauth_login(
                "env-lb",
                Some(&session.session_id),
                &format!("{}?code=4%2F0Abad&state=wrong", session.redirect_uri),
                |_| Ok(reqwest::Client::new()),
            )
            .await;
        assert!(matches!(bad, Err(GoogleAiPlanOAuthError::StateMismatch)));
        assert_eq!(
            store
                .get_oauth_session_status("env-lb")
                .await
                .unwrap()
                .state,
            OAuthSessionState::Pending
        );

        // Hit real loopback callback URL with valid state!
        let cb_url = format!("{}?state={}&code=4%2F0Agood", session.redirect_uri, state);
        let cb_resp = reqwest::Client::new().get(&cb_url).send().await.unwrap();
        assert_eq!(cb_resp.status(), StatusCode::OK);
        let html = cb_resp.text().await.unwrap();
        assert!(html.contains("loopback@ultra.test"));

        let cred_status = store.get_credential_status("env-lb");
        assert!(cred_status.ready);
        assert_eq!(cred_status.email.as_deref(), Some("loopback@ultra.test"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_expired_token_refresh_is_single_flight() {
        let dir = temp_data_dir("singleflight");
        let store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();
        let token_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&token_hits);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hits = Arc::clone(&hits);
                        async move {
                            let _ = req.into_body().collect().await;
                            let n = hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            let body = json!({
                                "access_token": format!("refreshed-tok-{n}"),
                                "expires_in": 3600
                            })
                            .to_string();
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        store.set_token_url_override(Some(format!("http://127.0.0.1:{port}/token")));
        store
            .save_credential(
                "env-sf",
                StoredGoogleAiPlanCredential {
                    access_token: "expired-tok".to_owned(),
                    refresh_token: "rt-sf".to_owned(),
                    expires_at_ms: current_time_ms().saturating_sub(10_000),
                    dpop_key: generate_dpop_key().unwrap(),
                    dpop_nonce: None,
                    granted_scopes: vec!["openid".to_owned()],
                    email: Some("sf@ultra.test".to_owned()),
                    sub: None,
                    reauth_required: false,
                    last_error: None,
                    updated_at_ms: current_time_ms(),
                },
            )
            .await
            .unwrap();

        // Unconfigured OAuth client MUST fail fast with InvalidInput before binding a listener.
        let unconfigured_cfg = GoogleAiPlanConfig::default();
        if !unconfigured_cfg.oauth_client_configured() {
            let err = store
                .start_oauth_login(
                    "env-sf",
                    &unconfigured_cfg,
                    |_| Ok(reqwest::Client::new()),
                    None,
                )
                .await;
            assert!(matches!(err, Err(GoogleAiPlanOAuthError::InvalidInput(_))));
        }

        let cfg = GoogleAiPlanConfig::default()
            .apply_validated_patch(&json!({
                "oauth_client_id": "test-sf-cid",
                "oauth_client_secret": "test-sf-csec"
            }))
            .unwrap();
        let http_client = reqwest::Client::new();
        let mut join_set = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let s = Arc::clone(&store);
            let c = cfg.clone();
            let hc = http_client.clone();
            join_set.spawn(async move { s.get_valid_access_token("env-sf", &hc, &c, false).await });
        }
        let mut tokens = Vec::new();
        while let Some(res) = join_set.join_next().await {
            tokens.push(res.unwrap().unwrap());
        }
        assert_eq!(tokens.len(), 8);
        assert!(tokens.iter().all(|t| t == "refreshed-tok-1"));
        assert_eq!(
            token_hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "concurrent expired token refreshes MUST coalesce into a single /token call"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pg18_encrypted_store_slot_prefs_and_proxy_resolution() {
        let base_url = gateway_store::test_pg_url();
        let Some(base_url) = base_url else {
            return;
        };

        let schema = format!(
            "gap_pg_{}_{}",
            std::process::id(),
            current_time_ms() % 1_000_000
        );
        let admin_pool = gateway_store::build_pg_pool(&base_url, 2).expect("admin pg pool");
        let admin_client = admin_pool.get().await.expect("connect admin pg");
        admin_client
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");
        drop(admin_client);

        let sep = if base_url.contains('?') { '&' } else { '?' };
        let schema_url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        let pool = gateway_store::build_pg_pool(&schema_url, 4).expect("test pg pool");
        {
            let c = pool.get().await.expect("get test pg client");
            c.batch_execute(
                r#"
                CREATE TABLE settings (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL,
                    updated_at TEXT
                );
                CREATE TABLE proxies (
                    id TEXT PRIMARY KEY,
                    protocol TEXT DEFAULT 'socks5',
                    host TEXT,
                    port INTEGER,
                    username TEXT,
                    password TEXT,
                    raw TEXT,
                    status TEXT DEFAULT 'unknown',
                    enabled INTEGER DEFAULT 1,
                    bound_vm_id TEXT,
                    deleted_at TEXT,
                    name TEXT NOT NULL DEFAULT ''
                );
                "#,
            )
            .await
            .expect("init pg tables");
        }

        let persistence = Arc::new(SchedulerPersistenceStore::new(
            gateway_store::StoreDatabase::Postgres(pool.clone()),
        ));

        let dir1 = temp_data_dir("pg1");
        let dir2 = temp_data_dir("pg2");

        // Pre-seed gemini_slot_prefs with unrelated fields to prove merge preservation.
        persistence
            .save_setting_json(
                SETTING_KEY_GEMINI_SLOT_PREFS,
                &json!({
                    "env-shared": {
                        "schedulable": false,
                        "schedule_level": 7,
                        "note": "keep-me"
                    }
                }),
            )
            .await
            .unwrap();

        let store1 = GoogleAiPlanStore::new(dir1.clone(), Some(Arc::clone(&persistence))).unwrap();
        store1.hydrate_from_storage().await.unwrap();

        let dpop = generate_dpop_key().unwrap();
        store1
            .save_credential(
                "env-shared",
                StoredGoogleAiPlanCredential {
                    access_token: "pg-secret-access-token".to_owned(),
                    refresh_token: "pg-secret-refresh-token".to_owned(),
                    expires_at_ms: current_time_ms() + 3_600_000,
                    dpop_key: dpop.clone(),
                    dpop_nonce: Some("pg-nonce".to_owned()),
                    granted_scopes: vec!["openid".to_owned()],
                    email: Some("pg@ultra.dev".to_owned()),
                    sub: Some("sub-pg".to_owned()),
                    reauth_required: false,
                    last_error: None,
                    updated_at_ms: current_time_ms(),
                },
            )
            .await
            .unwrap();
        store1
            .set_transport_mode("env-shared", GoogleAiPlanTransportMode::AutoFallback)
            .await
            .unwrap();

        store1
            .upsert_standalone_env(StandaloneGoogleAiPlanEnv {
                id: "solo-pg".to_owned(),
                name: "PG Standalone".to_owned(),
                proxy_id: Some("px-raw".to_owned()),
                proxy_url: None,
                schedulable: true,
                schedule_level: Some(8),
                weight: 25,
                created_at_ms: 0,
                updated_at_ms: 0,
                pool_ids: vec![],
            })
            .await
            .unwrap();

        // Deleting a non-standalone env MUST return Ok(false) and NOT wipe its credential or transport_mode!
        assert!(!store1.delete_standalone_env("env-shared").await.unwrap());
        assert!(store1.get_credential_status("env-shared").ready);
        assert_eq!(
            store1.get_transport_mode("env-shared"),
            GoogleAiPlanTransportMode::AutoFallback
        );

        // Verify PG `settings` ciphertext has NO plaintext secrets.
        let raw_cred_row = persistence
            .load_setting_json(SETTING_KEY_CREDENTIALS)
            .await
            .unwrap()
            .expect("credentials row in PG");
        let raw_cred_str = raw_cred_row.to_string();
        assert!(!raw_cred_str.contains("pg-secret-access-token"));
        assert!(!raw_cred_str.contains("pg-secret-refresh-token"));
        assert!(!raw_cred_str.contains(&dpop.d));

        // Verify PG `gemini_slot_prefs` preserved unrelated keys AND stored transport_mode.
        let raw_prefs = persistence
            .load_setting_json(SETTING_KEY_GEMINI_SLOT_PREFS)
            .await
            .unwrap()
            .expect("gemini_slot_prefs in PG");
        assert_eq!(raw_prefs["env-shared"]["schedulable"], false);
        assert_eq!(raw_prefs["env-shared"]["schedule_level"], 7);
        assert_eq!(raw_prefs["env-shared"]["note"], "keep-me");
        assert_eq!(raw_prefs["env-shared"]["transport_mode"], "auto_fallback");

        // Fresh store pointing at empty dir2 but same PG18 (copy key file if no env secret) hydrates cleanly.
        let key1 = dir1.join(".google-ai-plan-key");
        if key1.is_file() {
            fs::copy(&key1, dir2.join(".google-ai-plan-key")).unwrap();
        }
        let store2 = GoogleAiPlanStore::new(dir2.clone(), Some(Arc::clone(&persistence))).unwrap();
        store2.hydrate_from_storage().await.unwrap();
        assert!(store2.get_credential_status("env-shared").ready);
        assert_eq!(
            store2.get_credential_status("env-shared").email.as_deref(),
            Some("pg@ultra.dev")
        );
        assert_eq!(
            store2.get_transport_mode("env-shared"),
            GoogleAiPlanTransportMode::AutoFallback
        );
        assert!(store2.is_standalone_env("solo-pg"));

        // Insert real proxy rows in PG18 and verify URL assembly + socks5 -> socks5h + disabled/deleted filtering.
        {
            let c = pool.get().await.unwrap();
            c.batch_execute(
                r#"
                INSERT INTO proxies (id, protocol, host, port, username, password, raw, status, enabled, bound_vm_id, deleted_at, name) VALUES
                    ('px-socks', 'socks5', '10.20.30.40', 1080, 'u@1', 'p:2', NULL, 'healthy', 1, 'gemini:env-bound', NULL, 'socks'),
                    ('px-raw', NULL, NULL, NULL, NULL, NULL, 'socks5://192.0.2.55:9050', 'healthy', 1, NULL, NULL, 'raw'),
                    ('px-dead', 'http', '10.0.0.3', 8080, NULL, NULL, NULL, 'dead', 1, 'gemini:env-dead', NULL, 'dead'),
                    ('px-local', 'local', 'local', NULL, NULL, NULL, NULL, 'healthy', 1, NULL, NULL, 'local'),
                    ('px-local-off', 'local', 'local', NULL, NULL, NULL, NULL, 'healthy', 0, NULL, NULL, 'local-off'),
                    ('px-disabled', 'http', '10.0.0.1', 8080, NULL, NULL, NULL, 'healthy', 0, 'gemini:env-disabled', NULL, 'off'),
                    ('px-deleted', 'http', '10.0.0.2', 8080, NULL, NULL, NULL, 'healthy', 1, 'gemini:env-deleted', '2026-01-01T00:00:00Z', 'del');
                "#,
            )
            .await
            .unwrap();
        }

        assert_eq!(
            store2
                .resolve_proxy_url("env-bound", None)
                .await
                .unwrap()
                .as_deref(),
            Some("socks5h://u%401:p%3A2@10.20.30.40:1080")
        );
        assert_eq!(
            store2
                .resolve_proxy_url("solo-pg", None)
                .await
                .unwrap()
                .as_deref(),
            Some("socks5h://192.0.2.55:9050")
        );
        assert_eq!(
            store2
                .resolve_proxy_url("env-disabled", None)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            store2.resolve_proxy_url("env-deleted", None).await.unwrap(),
            None
        );

        // Shared CRAGGemini accounts store their bound `proxy_id` / `proxy_url` on
        // `VmRuntimeRecord` inside `FleetSnapshotStore` (not in Claude-only `proxies.bound_vm_id`).
        let fleet = Arc::new(TestProxyFleet::new(vec![
            (
                "gemini_env:shared-pg-enabled".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("shared-pg-enabled"),
                    node_key: CompactString::const_new("gemini_env:shared-pg-enabled"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: Some(CompactString::const_new("px-raw")),
                    proxy_url: None,
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "shared-inline-only".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("shared-inline-only"),
                    node_key: CompactString::const_new("gemini_env:shared-inline-only"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: None,
                    proxy_url: Some("socks5://198.51.100.12:1080".to_owned()),
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "gemini_env:shared-pg-disabled".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("shared-pg-disabled"),
                    node_key: CompactString::const_new("gemini_env:shared-pg-disabled"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: Some(CompactString::const_new("px-disabled")),
                    // Even a stale inline proxy_url MUST NOT bypass a disabled PG proxy_id!
                    proxy_url: Some("socks5://198.51.100.99:1080".to_owned()),
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "gemini_env:shared-pg-deleted".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("shared-pg-deleted"),
                    node_key: CompactString::const_new("gemini_env:shared-pg-deleted"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: Some(CompactString::const_new("px-deleted")),
                    proxy_url: None,
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "gemini_env:shared-pg-missing".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("shared-pg-missing"),
                    node_key: CompactString::const_new("gemini_env:shared-pg-missing"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: Some(CompactString::const_new("px-does-not-exist")),
                    proxy_url: None,
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "gemini_env:shared-pg-dead".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("shared-pg-dead"),
                    node_key: CompactString::const_new("gemini_env:shared-pg-dead"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: Some(CompactString::const_new("px-dead")),
                    proxy_url: None,
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "gemini_env:shared-pg-local".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("shared-pg-local"),
                    node_key: CompactString::const_new("gemini_env:shared-pg-local"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: Some(CompactString::const_new("px-local")),
                    proxy_url: None,
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "gemini_env:shared-pg-local-off".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("shared-pg-local-off"),
                    node_key: CompactString::const_new("gemini_env:shared-pg-local-off"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: Some(CompactString::const_new("px-local-off")),
                    proxy_url: None,
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                // Mimics PG `accounts` hydration where VmRuntimeRecord exists with proxy_id=None,
                // so proxy resolution MUST still consult authoritative `gemini-host` UDS.
                "gemini_env:host-only-shared".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("host-only-shared"),
                    node_key: CompactString::const_new("gemini_env:host-only-shared"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: None,
                    proxy_url: None,
                    schedulable: true,
                    ..Default::default()
                },
            ),
        ]));
        store2.set_fleet_store(fleet);

        assert_eq!(
            store2
                .resolve_proxy_url("shared-pg-enabled", None)
                .await
                .unwrap()
                .as_deref(),
            Some("socks5h://192.0.2.55:9050"),
            "shared CRAGGemini account proxy_id MUST resolve via PG proxies"
        );
        assert_eq!(
            store2
                .resolve_proxy_url("shared-inline-only", None)
                .await
                .unwrap()
                .as_deref(),
            Some("socks5h://198.51.100.12:1080"),
            "shared CRAGGemini account inline proxy_url MUST resolve from FleetSnapshotStore"
        );
        assert!(
            store2
                .resolve_proxy_url("shared-pg-disabled", None)
                .await
                .is_err(),
            "disabled proxy_id on shared CRAGGemini account MUST fail closed (never leak direct IP)"
        );
        assert!(
            store2
                .resolve_proxy_url("shared-pg-deleted", None)
                .await
                .is_err(),
            "deleted proxy_id on shared CRAGGemini account MUST fail closed"
        );
        assert!(
            store2
                .resolve_proxy_url("shared-pg-missing", None)
                .await
                .is_err(),
            "missing proxy_id on shared CRAGGemini account MUST fail closed"
        );
        assert!(
            store2
                .resolve_proxy_url("shared-pg-dead", None)
                .await
                .is_err(),
            "status='dead' proxy_id MUST fail closed (never leak direct IP)"
        );
        assert_eq!(
            store2.resolve_proxy_url("env-dead", None).await.unwrap(),
            None,
            "status='dead' bound_vm_id proxy MUST be excluded"
        );
        assert_eq!(
            store2
                .resolve_proxy_url("shared-pg-local", None)
                .await
                .unwrap(),
            None,
            "enabled px-local / protocol='local' MUST resolve to explicit direct egress Ok(None)"
        );
        assert!(
            store2
                .resolve_proxy_url("shared-pg-local-off", None)
                .await
                .is_err(),
            "disabled px-local-off MUST fail closed"
        );

        // Authoritative `gemini-host` UDS lookup for shared CRAGGemini accounts (even when
        // FleetSnapshotStore has no proxy_id or no VM record at all) + fail-closed on host errors.
        #[cfg(unix)]
        {
            let host_sock = dir2.join("gemini-host-test.sock");
            let _ = fs::remove_file(&host_sock);
            let uds_listener = tokio::net::UnixListener::bind(&host_sock).unwrap();
            tokio::spawn(async move {
                while let Ok((stream, _)) = uds_listener.accept().await {
                    tokio::spawn(async move {
                        let svc = service_fn(|req: Request<Incoming>| async move {
                            let body = req.into_body().collect().await.unwrap().to_bytes();
                            let parsed: Value =
                                serde_json::from_slice(&body).unwrap_or(Value::Null);
                            let id = parsed.get("id").and_then(Value::as_str).unwrap_or("");
                            let resp = match id {
                                "host-only-shared" | "host-absent-fleet" => Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(
                                        json!({ "id": id, "proxy_id": "px-raw" }).to_string(),
                                    )))
                                    .unwrap(),
                                "host-only-local" => Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(
                                        json!({ "id": id, "proxy_id": "px-local" }).to_string(),
                                    )))
                                    .unwrap(),
                                "host-only-dead" => Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(
                                        json!({ "id": id, "proxy_id": "px-dead" }).to_string(),
                                    )))
                                    .unwrap(),
                                "host-only-500" => Response::builder()
                                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                                    .body(Full::new(Bytes::from("host boom")))
                                    .unwrap(),
                                _ => Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .body(Full::new(Bytes::from("not found")))
                                    .unwrap(),
                            };
                            Ok::<_, Infallible>(resp)
                        });
                        let _ = http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            });

            store2.set_gemini_host_socket_override(Some(host_sock.clone()));
            assert_eq!(
                store2
                    .resolve_proxy_url("host-only-shared", None)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("socks5h://192.0.2.55:9050"),
                "shared account with proxy_id=None in FleetSnapshotStore MUST resolve via gemini-host UDS"
            );
            assert_eq!(
                store2
                    .resolve_proxy_url("host-absent-fleet", None)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("socks5h://192.0.2.55:9050"),
                "shared account absent from FleetSnapshotStore MUST resolve via gemini-host UDS"
            );
            assert_eq!(
                store2
                    .resolve_proxy_url("host-only-local", None)
                    .await
                    .unwrap(),
                None,
                "gemini-host proxy_id=px-local MUST resolve to explicit direct egress Ok(None)"
            );
            assert!(
                store2
                    .resolve_proxy_url("host-only-dead", None)
                    .await
                    .is_err(),
                "gemini-host returning dead proxy_id MUST fail closed"
            );
            assert!(
                store2
                    .resolve_proxy_url("host-only-500", None)
                    .await
                    .is_err(),
                "gemini-host 500 error MUST fail closed (never leak direct IP)"
            );
            assert_eq!(
                store2
                    .resolve_proxy_url("host-only-404", None)
                    .await
                    .unwrap(),
                None,
                "gemini-host 404 returns Ok(None)"
            );

            // Standalone account without proxy MUST NOT fall through to gemini-host or bound_vm_id!
            store2
                .upsert_standalone_env(StandaloneGoogleAiPlanEnv {
                    id: "host-absent-fleet".to_owned(),
                    name: "Solo Direct".to_owned(),
                    proxy_id: None,
                    proxy_url: None,
                    schedulable: true,
                    schedule_level: Some(5),
                    weight: 10,
                    created_at_ms: 0,
                    updated_at_ms: 0,
                    pool_ids: vec![],
                })
                .await
                .unwrap();
            assert_eq!(
                store2
                    .resolve_proxy_url_fresh("host-absent-fleet", None)
                    .await
                    .unwrap(),
                None,
                "standalone account with no proxy MUST return Ok(None) without falling through"
            );

            // Unreachable explicit gemini-host socket MUST fail closed.
            store2.set_gemini_host_socket_override(Some(dir2.join("missing-host.sock")));
            assert!(
                store2
                    .resolve_proxy_url_fresh("host-only-shared", None)
                    .await
                    .is_err(),
                "unreachable explicit gemini-host socket MUST fail closed"
            );
            store2.set_gemini_host_socket_override(None);
        }

        // Concurrent `set_transport_mode` + `refresh_slot_prefs_from_storage` MUST stay consistent
        // under `slot_prefs_lock`.
        store2
            .set_transport_mode("env-shared", GoogleAiPlanTransportMode::GoogleAiPlan)
            .await
            .unwrap();
        let (r1, r2) = tokio::join!(
            store2.set_transport_mode("env-shared", GoogleAiPlanTransportMode::CragGemini),
            store2.refresh_slot_prefs_from_storage(),
        );
        r1.unwrap();
        r2.unwrap();
        // After both complete, memory and PG MUST agree.
        store2.refresh_slot_prefs_from_storage().await.unwrap();
        assert_eq!(
            store2.get_transport_mode("env-shared"),
            GoogleAiPlanTransportMode::CragGemini
        );

        // Standalone account with a disabled PG proxy_id MUST also fail closed.
        store2
            .upsert_standalone_env(StandaloneGoogleAiPlanEnv {
                id: "solo-disabled-px".to_owned(),
                name: "Disabled Proxy Solo".to_owned(),
                proxy_id: Some("px-disabled".to_owned()),
                proxy_url: None,
                schedulable: true,
                schedule_level: Some(5),
                weight: 10,
                created_at_ms: 0,
                updated_at_ms: 0,
                pool_ids: vec![],
            })
            .await
            .unwrap();
        assert!(
            store2
                .resolve_proxy_url("solo-disabled-px", None)
                .await
                .is_err(),
            "disabled proxy_id on standalone account MUST fail closed"
        );

        pool.close();
        if let Ok(ac) = admin_pool.get().await {
            let _ = ac
                .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
                .await;
        }
        admin_pool.close();
        let _ = fs::remove_dir_all(&dir1);
        let _ = fs::remove_dir_all(&dir2);
    }

    struct TestProxyFleet {
        vms: HashMap<String, Arc<VmRuntimeRecord>>,
    }

    impl TestProxyFleet {
        fn new(entries: Vec<(String, VmRuntimeRecord)>) -> Self {
            Self {
                vms: entries.into_iter().map(|(k, v)| (k, Arc::new(v))).collect(),
            }
        }
    }

    impl FleetSnapshotStore for TestProxyFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot::default())
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.get(vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.values().cloned().collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<gateway_store::ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, gateway_store::StoreError> {
            Err(gateway_store::StoreError::NotFound("none".into()))
        }
    }

    #[tokio::test]
    async fn shared_account_proxy_resolution_inline_and_fail_closed_without_pg() {
        let dir = temp_data_dir("shared-proxy");
        let store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();
        let fleet = Arc::new(TestProxyFleet::new(vec![
            (
                "gemini_env:env-inline-nk".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("env-inline-nk"),
                    node_key: CompactString::const_new("gemini_env:env-inline-nk"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: None,
                    proxy_url: Some("socks5://10.1.2.3:1080".to_owned()),
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "env-inline-raw".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("env-inline-raw"),
                    node_key: CompactString::const_new("gemini_env:env-inline-raw"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: None,
                    proxy_url: Some("http://user:pass@10.9.9.9:8080".to_owned()),
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "gemini_env:env-http-mock".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("env-http-mock"),
                    node_key: CompactString::const_new("gemini_env:env-http-mock"),
                    dataplane: CompactString::const_new("http_mock"),
                    proxy_id: None,
                    proxy_url: Some("http://127.0.0.1:9999".to_owned()),
                    schedulable: true,
                    ..Default::default()
                },
            ),
            (
                "gemini_env:env-pid-no-pg".to_owned(),
                VmRuntimeRecord {
                    vm_id: CompactString::const_new("env-pid-no-pg"),
                    node_key: CompactString::const_new("gemini_env:env-pid-no-pg"),
                    dataplane: CompactString::const_new("crag"),
                    proxy_id: Some(CompactString::const_new("px-pool-1")),
                    proxy_url: None,
                    schedulable: true,
                    ..Default::default()
                },
            ),
        ]));
        store.set_fleet_store(fleet);

        assert_eq!(
            store
                .resolve_proxy_url("env-inline-nk", None)
                .await
                .unwrap()
                .as_deref(),
            Some("socks5h://10.1.2.3:1080")
        );
        assert_eq!(
            store
                .resolve_proxy_url("env-inline-raw", None)
                .await
                .unwrap()
                .as_deref(),
            Some("http://user:pass@10.9.9.9:8080/")
        );
        assert_eq!(
            store
                .resolve_proxy_url("env-http-mock", None)
                .await
                .unwrap(),
            None,
            "http_mock target URL must not be treated as an egress proxy"
        );
        assert!(
            store
                .resolve_proxy_url("env-pid-no-pg", None)
                .await
                .is_err(),
            "configured proxy_id without DB access MUST fail closed instead of sending direct IP"
        );

        store
            .upsert_standalone_env(StandaloneGoogleAiPlanEnv {
                id: "solo-pid-no-pg".to_owned(),
                name: "Solo".to_owned(),
                proxy_id: Some("px-pool-2".to_owned()),
                proxy_url: None,
                schedulable: true,
                schedule_level: Some(5),
                weight: 10,
                created_at_ms: 0,
                updated_at_ms: 0,
                pool_ids: vec![],
            })
            .await
            .unwrap();
        assert!(
            store
                .resolve_proxy_url("solo-pid-no-pg", None)
                .await
                .is_err(),
            "standalone proxy_id without DB access MUST fail closed"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resolve_effective_transport_respects_config_enabled_like_runtime() {
        let dir = temp_data_dir("eff-transport");
        let store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();

        store
            .upsert_standalone_env(StandaloneGoogleAiPlanEnv {
                id: "solo-eff".to_owned(),
                name: "Solo".to_owned(),
                proxy_id: None,
                proxy_url: None,
                schedulable: true,
                schedule_level: Some(5),
                weight: 10,
                created_at_ms: 0,
                updated_at_ms: 0,
                pool_ids: vec![],
            })
            .await
            .unwrap();

        let disabled_cfg = GoogleAiPlanConfig {
            enabled: false,
            default_transport: GoogleAiPlanDefaultTransport::GoogleAiPlan,
            ..GoogleAiPlanConfig::default()
        };
        let enabled_cfg = GoogleAiPlanConfig {
            enabled: true,
            default_transport: GoogleAiPlanDefaultTransport::GoogleAiPlan,
            ..GoogleAiPlanConfig::default()
        };

        // Shared account with Inherit mode: disabled global switch MUST resolve to CragGemini
        // (matching `unified.rs::resolve_gemini_target_channel_plan`), enabled -> GoogleAiPlan.
        assert_eq!(
            store.resolve_effective_transport("env-shared", &disabled_cfg),
            GoogleAiPlanDefaultTransport::CragGemini
        );
        assert_eq!(
            store.resolve_effective_transport("env-shared", &enabled_cfg),
            GoogleAiPlanDefaultTransport::GoogleAiPlan
        );

        // Explicit per-account `google_ai_plan` / `auto_fallback` override still applies even when
        // global `enabled == false` (matching `unified.rs`).
        store
            .set_transport_mode("env-shared", GoogleAiPlanTransportMode::GoogleAiPlan)
            .await
            .unwrap();
        assert_eq!(
            store.resolve_effective_transport("env-shared", &disabled_cfg),
            GoogleAiPlanDefaultTransport::GoogleAiPlan
        );
        store
            .set_transport_mode("env-shared", GoogleAiPlanTransportMode::AutoFallback)
            .await
            .unwrap();
        assert_eq!(
            store.resolve_effective_transport("env-shared", &disabled_cfg),
            GoogleAiPlanDefaultTransport::AutoFallback
        );
        store
            .set_transport_mode("env-shared", GoogleAiPlanTransportMode::CragGemini)
            .await
            .unwrap();
        assert_eq!(
            store.resolve_effective_transport("env-shared", &enabled_cfg),
            GoogleAiPlanDefaultTransport::CragGemini
        );

        // Standalone account ALWAYS resolves to GoogleAiPlan regardless of `config.enabled` or mode.
        assert_eq!(
            store.resolve_effective_transport("solo-eff", &disabled_cfg),
            GoogleAiPlanDefaultTransport::GoogleAiPlan
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn proactive_refresh_only_within_one_minute_before_expiry() {
        let dir = temp_data_dir("proactive-window");
        let store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();
        let token_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&token_hits);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hits = Arc::clone(&hits);
                        async move {
                            let _ = req.into_body().collect().await;
                            let n = hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                            let body = json!({
                                "access_token": format!("refreshed-tok-{n}"),
                                "expires_in": 3600
                            })
                            .to_string();
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        store.set_token_url_override(Some(format!("http://127.0.0.1:{port}/token")));
        let cfg = GoogleAiPlanConfig::default()
            .apply_validated_patch(&json!({
                "oauth_client_id": "test-win-cid",
                "oauth_client_secret": "test-win-csec"
            }))
            .unwrap();
        let http_client = reqwest::Client::new();

        // 90s before expiry: outside 1-minute window -> must reuse existing token with 0 /token hits.
        store
            .save_credential(
                "env-win",
                StoredGoogleAiPlanCredential {
                    access_token: "fresh-90s-tok".to_owned(),
                    refresh_token: "rt-win".to_owned(),
                    expires_at_ms: current_time_ms().saturating_add(90_000),
                    dpop_key: generate_dpop_key().unwrap(),
                    dpop_nonce: None,
                    granted_scopes: vec!["openid".to_owned()],
                    email: Some("win@ultra.test".to_owned()),
                    sub: None,
                    reauth_required: false,
                    last_error: None,
                    updated_at_ms: current_time_ms(),
                },
            )
            .await
            .unwrap();
        let tok_outside = store
            .get_valid_access_token("env-win", &http_client, &cfg, false)
            .await
            .unwrap();
        assert_eq!(tok_outside, "fresh-90s-tok");
        assert_eq!(
            token_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "token expiring in 90s MUST NOT refresh outside 60s window"
        );

        // 45s before expiry: inside 1-minute window -> proactively refreshes once.
        store
            .save_credential(
                "env-win",
                StoredGoogleAiPlanCredential {
                    access_token: "expiring-45s-tok".to_owned(),
                    refresh_token: "rt-win".to_owned(),
                    expires_at_ms: current_time_ms().saturating_add(45_000),
                    dpop_key: generate_dpop_key().unwrap(),
                    dpop_nonce: None,
                    granted_scopes: vec!["openid".to_owned()],
                    email: Some("win@ultra.test".to_owned()),
                    sub: None,
                    reauth_required: false,
                    last_error: None,
                    updated_at_ms: current_time_ms(),
                },
            )
            .await
            .unwrap();
        let tok_inside = store
            .get_valid_access_token("env-win", &http_client, &cfg, false)
            .await
            .unwrap();
        assert_eq!(tok_inside, "refreshed-tok-1");
        assert_eq!(
            token_hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "token expiring in 45s MUST proactively refresh inside 60s window"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn standalone_env_supports_auto_7d_reset_mode_and_respects_reset_priority() {
        struct RoutingFleet {
            routing: parking_lot::RwLock<Value>,
        }
        impl FleetSnapshotStore for RoutingFleet {
            fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
                Arc::new(gateway_store::RoutingSnapshot {
                    raw: self.routing.read().clone(),
                    ..Default::default()
                })
            }
            fn get_vm(&self, _id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![]
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<gateway_store::ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, _: &Path) -> Result<Arc<str>, gateway_store::StoreError> {
                Err(gateway_store::StoreError::NotFound("none".into()))
            }
        }

        let dir = temp_data_dir("standalone-auto-weight");
        let store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();
        let fleet = Arc::new(RoutingFleet {
            routing: parking_lot::RwLock::new(serde_json::json!({
                "pool": { "reset_priority": true }
            })),
        });
        store.set_fleet_store(fleet.clone());

        let clock = Arc::new(scheduler_core::ManualClock::new(1_700_000_000_000));
        let engine =
            SchedulerEngine::with_clock(scheduler_core::EngineOptions::default(), clock.clone());
        engine.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);
        let now = clock.current_ms();

        // 1. Legacy JSON with numeric schedule_level deserializes as manual Some(7); omitted is auto None.
        let legacy: StandaloneGoogleAiPlanEnv = serde_json::from_value(serde_json::json!({
            "id": "legacy-man",
            "name": "Legacy Manual",
            "schedule_level": 7
        }))
        .unwrap();
        assert_eq!(legacy.schedule_level, Some(7));
        let modern_auto: StandaloneGoogleAiPlanEnv = serde_json::from_value(serde_json::json!({
            "id": "auto-1",
            "name": "Auto One"
        }))
        .unwrap();
        assert_eq!(modern_auto.schedule_level, None);

        store.upsert_standalone_env(modern_auto).await.unwrap();
        store.upsert_standalone_env(legacy).await.unwrap();
        for env_id in ["auto-1", "legacy-man"] {
            store
                .save_credential(
                    env_id,
                    StoredGoogleAiPlanCredential {
                        access_token: "tok".to_owned(),
                        refresh_token: "rt".to_owned(),
                        expires_at_ms: now + 3_600_000,
                        dpop_key: generate_dpop_key().unwrap(),
                        dpop_nonce: None,
                        granted_scopes: vec!["openid".to_owned()],
                        email: None,
                        sub: None,
                        reauth_required: false,
                        last_error: None,
                        updated_at_ms: now,
                    },
                )
                .await
                .unwrap();
        }
        store.sync_standalone_envs_to_scheduler(&engine);

        let snap1 = engine.config_snapshot();
        let auto_node = snap1
            .raw
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:auto-1")
            .unwrap();
        let man_node = snap1
            .raw
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:legacy-man")
            .unwrap();
        assert_eq!(auto_node.weight_tier_mode, WeightTierMode::Auto7dReset);
        assert_eq!(auto_node.weight_tier, 1);
        assert_eq!(auto_node.auto_weight_tier, Some(1));
        assert_eq!(man_node.weight_tier_mode, WeightTierMode::Manual);
        assert_eq!(man_node.weight_tier, 7);
        assert_eq!(man_node.auto_weight_tier, None);

        // 2. Pushing live quota_reset_7d_at_ms (2d remaining -> tier 5) raises auto-1's live tier.
        let reset_2d = now + 2 * scheduler_proto::AUTO_WEIGHT_TIER_DAY_MS + 3_600_000;
        engine.update_telemetry_from(
            scheduler_proto::TelemetrySource::ControlPlane,
            scheduler_proto::TelemetryBatchRequest {
                source: scheduler_proto::TelemetrySource::ControlPlane,
                nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                    node_key: CompactString::const_new("gemini_env:auto-1"),
                    quota_reset_7d_at_ms: Some(Some(reset_2d)),
                    ..Default::default()
                }],
            },
        );
        let live_after_tel = engine.live_snapshot();
        let n_live = live_after_tel
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:auto-1")
            .unwrap();
        assert_eq!(n_live.quota_reset_7d_at_ms, Some(reset_2d));
        assert_eq!(n_live.weight_tier, 5);

        // Re-syncing captures computed auto_weight_tier = Some(5).
        store.sync_standalone_envs_to_scheduler(&engine);
        let snap2 = engine.config_snapshot();
        let auto_node2 = snap2
            .raw
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:auto-1")
            .unwrap();
        assert_eq!(auto_node2.weight_tier_mode, WeightTierMode::Auto7dReset);
        assert_eq!(auto_node2.weight_tier, 5);
        assert_eq!(auto_node2.auto_weight_tier, Some(5));

        // 3. Disabling routing.pool.reset_priority flattens auto-1 to Manual tier 1 while leaving manual tier 7 intact.
        *fleet.routing.write() = serde_json::json!({ "pool": { "reset_priority": false } });
        store.sync_standalone_envs_to_scheduler(&engine);
        let snap3 = engine.config_snapshot();
        let auto_off = snap3
            .raw
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:auto-1")
            .unwrap();
        let man_off = snap3
            .raw
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:legacy-man")
            .unwrap();
        assert_eq!(auto_off.weight_tier_mode, WeightTierMode::Manual);
        assert_eq!(auto_off.weight_tier, 1);
        assert_eq!(auto_off.auto_weight_tier, None);
        assert_eq!(man_off.weight_tier_mode, WeightTierMode::Manual);
        assert_eq!(man_off.weight_tier, 7);

        // 4. Migrated vendor schema (no top-level /pool/reset_priority) honors vendors.google.scheduler.reset_priority.
        *fleet.routing.write() = serde_json::json!({
            "vendors": {
                "google": { "scheduler": { "reset_priority": false } },
                "anthropic": { "scheduler": { "reset_priority": true } }
            }
        });
        assert!(!store.reset_priority_enabled());
        *fleet.routing.write() = serde_json::json!({
            "vendors": {
                "google": { "scheduler": { "reset_priority": true } },
                "anthropic": { "scheduler": { "reset_priority": false } }
            }
        });
        assert!(store.reset_priority_enabled());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resolve_proxy_url_blocks_ipv6_when_ipv6_egress_disabled() {
        let dir = std::env::temp_dir().join(format!("gap-ipv6-{}", uuid::Uuid::new_v4().simple()));
        let store = GoogleAiPlanStore::new(dir.clone(), None).unwrap();
        let err = store
            .resolve_proxy_url("env-1", Some("socks5h://[2001:db8::1]:1080"))
            .await
            .expect_err("IPv6 proxy must fail closed when ipv6_enabled is false");
        assert!(
            err.contains("ipv6_disabled"),
            "expected ipv6_disabled error, got: {err}"
        );
        // IPv4 proxies remain unaffected.
        let ok = store
            .resolve_proxy_url("env-1", Some("socks5h://127.0.0.1:1080"))
            .await
            .expect("IPv4 proxy must pass");
        assert_eq!(ok.as_deref(), Some("socks5h://127.0.0.1:1080"));
        let _ = fs::remove_dir_all(&dir);
    }
}
