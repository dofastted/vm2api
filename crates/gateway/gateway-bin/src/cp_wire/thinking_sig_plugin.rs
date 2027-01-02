//! Control-plane plugin wrapper for `anthropic-thinking-signature`.
//!
//! - Stores key material exclusively in `<data_dir>/.thinking-signature-keys.json` (0600, atomic rename).
//! - Boot, blue-green standby promotion, and backup restore are strictly read-only on disk.
//! - PG `plugins` table stores only non-sensitive metadata (`enabled`, `active_key_id`,
//!   `strip_unencrypted_inbound`, `key_rotated_at`) plus `last_run_summary_json` (`today` + `last_self_test`).

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64_STD;
use gateway_proto::thinking_sig_cipher::{
    ALGORITHM_NAME, ActiveKeyMaterial, CipherConfigInput, DailyStatsSnapshot, ENVELOPE_VERSION,
    MAX_RETIRED_KEYS, NONCE_SCHEME, PLUGIN_CATEGORY, PLUGIN_ID, PLUGIN_NAME, PLUGIN_VERSION,
    RawKeyBytes, RetiredKeyMaterial, SelfTestReport, ThinkingSigCipher, now_epoch_ms,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use vm2_panel::handlers::plugins::PluginApiError;
use vm2_store::repos::plugins::{PluginRecord, PluginsRepo};
use zeroize::Zeroize;

pub const KEY_FILE_NAME: &str = ".thinking-signature-keys.json";
pub const KEY_STORAGE_LABEL: &str = "data/.thinking-signature-keys.json (0600 · 本地 VPS 独占)";
const PLUGIN_DESCRIPTION: &str = "为 Anthropic 协议回传的 thinking.signature 执行本地 VPS 密钥 AES-256-GCM 无损加密，入站自动还原明文，防止思考签名被抓包提取解密或跨机复用。未开启时保持现状；密钥仅保存在本地 VPS，不入数据库与备份。";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedConfig {
    #[serde(default)]
    active_key_id: Option<String>,
    #[serde(default)]
    strip_unencrypted_inbound: bool,
    #[serde(default)]
    key_rotated_at: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedSummary {
    #[serde(default)]
    today: Option<DailyStatsSnapshot>,
    #[serde(default)]
    last_self_test: Option<SelfTestReport>,
}

#[derive(Serialize, Deserialize)]
struct DiskKeyEntry {
    key_id: String,
    fingerprint_sha256: String,
    created_at: String,
    #[serde(default)]
    retired_at: Option<String>,
    key_b64: String,
}

impl Drop for DiskKeyEntry {
    fn drop(&mut self) {
        self.key_b64.zeroize();
    }
}

#[derive(Serialize, Deserialize)]
struct DiskKeyringFile {
    version: u32,
    active: DiskKeyEntry,
    #[serde(default)]
    retired: Vec<DiskKeyEntry>,
}

struct LoadedKeyring {
    active: ActiveKeyMaterial,
    retired: Vec<RetiredKeyMaterial>,
}

#[derive(Clone, Default)]
struct PluginMetaState {
    enabled: bool,
    config: PersistedConfig,
    last_self_test: Option<SelfTestReport>,
    last_run_at: Option<String>,
    updated_at: Option<String>,
}

pub struct ThinkingSignaturePlugin {
    cipher: Arc<ThinkingSigCipher>,
    store: vm2_store::Store,
    key_path: PathBuf,
    routing: Arc<dyn Fn() -> Value + Send + Sync>,
    state: Mutex<PluginMetaState>,
    flush_lock: Mutex<()>,
    reload_loop_running: AtomicBool,
}

impl ThinkingSignaturePlugin {
    pub fn new(
        cipher: Arc<ThinkingSigCipher>,
        store: vm2_store::Store,
        data_dir: PathBuf,
        routing: Arc<dyn Fn() -> Value + Send + Sync>,
    ) -> Self {
        Self {
            cipher,
            store,
            key_path: data_dir.join(KEY_FILE_NAME),
            routing,
            state: Mutex::new(PluginMetaState::default()),
            flush_lock: Mutex::new(()),
            reload_loop_running: AtomicBool::new(false),
        }
    }

    pub fn cipher(&self) -> &Arc<ThinkingSigCipher> {
        &self.cipher
    }

    /// Lock-free fail-safe trigger used when PG/disk reload fails or times out.
    pub fn mark_load_failed(&self) {
        self.cipher.mark_load_failed();
    }

    pub fn try_start_reload_loop(&self) -> bool {
        self.reload_loop_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub fn finish_reload_loop(&self) {
        self.reload_loop_running.store(false, Ordering::Release);
    }

    /// Strictly read-only on disk (safe for startup, blue-green standby promotion, and restore).
    pub async fn load(&self) -> Result<(), String> {
        let mut st = self.state.lock().await;
        let rec = PluginsRepo::new(self.store.clone())
            .get_plugin(PLUGIN_ID)
            .await
            .map_err(|e| format!("load {PLUGIN_ID} from PG failed: {e}"))?;
        let now_ms = now_epoch_ms();
        let (enabled, cfg, summary, last_run_at, updated_at) = match rec {
            Some(r) => {
                let cfg: PersistedConfig =
                    serde_json::from_value(r.config.clone()).unwrap_or_default();
                let summary: PersistedSummary = r
                    .last_run_summary
                    .clone()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                (r.enabled, cfg, summary, r.last_run_at, Some(r.updated_at))
            }
            None => (
                false,
                PersistedConfig::default(),
                PersistedSummary::default(),
                None,
                None,
            ),
        };

        if let Some(today) = summary.today.clone() {
            self.cipher.set_persisted_base(today, now_ms);
        }

        let keyring = read_keyring_readonly(&self.key_path)?;
        let (key_missing, active_key, retired_keys) =
            resolve_key_state(enabled, cfg.active_key_id.as_deref(), keyring);
        if key_missing {
            tracing::warn!(
                expected_key_id = cfg.active_key_id.as_deref().unwrap_or(""),
                "[plugin:anthropic-thinking-signature] local key file missing or key_id mismatch; fail-safe disabled until regenerated"
            );
        }
        self.cipher
            .apply_config(CipherConfigInput {
                configured_enabled: enabled,
                strip_unencrypted_inbound: cfg.strip_unencrypted_inbound,
                key_missing,
                active_key,
                retired_keys,
            })
            .map_err(str::to_owned)?;

        st.enabled = enabled;
        st.config = cfg;
        st.last_self_test = summary.last_self_test;
        st.last_run_at = last_run_at;
        st.updated_at = updated_at;
        Ok(())
    }

    pub async fn summary(&self) -> Result<Value, PluginApiError> {
        let now_ms = now_epoch_ms();
        let snap = self.cipher.snapshot();
        let today = self.cipher.today_stats(now_ms);
        let st = self.state.lock().await.clone();
        let routing_doc = (self.routing)();
        let routing_compat = extract_routing_compat(&routing_doc);
        let status = if snap.load_error {
            "load_error"
        } else if snap.key_missing {
            "key_missing"
        } else if snap.effective_enabled {
            "active"
        } else {
            "disabled"
        };
        let active_key_json = snap
            .active_meta()
            .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
            .unwrap_or(Value::Null);
        let retired_keys_json =
            serde_json::to_value(snap.retired_meta()).unwrap_or_else(|_| json!([]));

        let config_json = json!({
            "active_key_id": st.config.active_key_id,
            "strip_unencrypted_inbound": st.config.strip_unencrypted_inbound,
            "key_rotated_at": st.config.key_rotated_at,
        });
        let default_config_json = json!({
            "active_key_id": Value::Null,
            "strip_unencrypted_inbound": false,
            "key_rotated_at": Value::Null,
        });
        let stats_json = json!({
            "status": status,
            "effective_enabled": snap.effective_enabled,
            "algorithm": ALGORITHM_NAME,
            "envelope_version": ENVELOPE_VERSION,
            "nonce_scheme": NONCE_SCHEME,
            "key_storage": KEY_STORAGE_LABEL,
            "active_key": active_key_json,
            "retired_keys": retired_keys_json,
            "routing_compat": routing_compat,
            "today": today,
            "last_self_test": st.last_self_test,
        });

        Ok(json!({
            "id": PLUGIN_ID,
            "name": PLUGIN_NAME,
            "description": PLUGIN_DESCRIPTION,
            "version": PLUGIN_VERSION,
            "category": PLUGIN_CATEGORY,
            "builtin": true,
            "enabled": st.enabled,
            "running": snap.effective_enabled,
            "config": config_json,
            "default_config": default_config_json,
            "last_run_at": st.last_run_at,
            "last_run_summary": {
                "today": today,
                "last_self_test": st.last_self_test,
            },
            "updated_at": st.updated_at,
            "stats": stats_json,
        }))
    }

    pub async fn update(self: &Arc<Self>, body: &Value) -> Result<Value, PluginApiError> {
        let this = Arc::clone(self);
        let body = body.clone();
        // Run disk + PG commit inside a detached task so HTTP client disconnects cannot
        // abort between keyring write and PG upsert.
        tokio::spawn(async move { this.update_inner(&body).await })
            .await
            .map_err(|e| PluginApiError::internal(format!("更新任务异常终止: {e}")))?
    }

    async fn update_inner(&self, body: &Value) -> Result<Value, PluginApiError> {
        let action = body
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let req_enabled = body.get("enabled").and_then(Value::as_bool);
        let req_strip = body
            .get("strip_unencrypted_inbound")
            .and_then(Value::as_bool)
            .or_else(|| {
                body.pointer("/config/strip_unencrypted_inbound")
                    .and_then(Value::as_bool)
            });

        let mut st = self.state.lock().await;
        let now_iso = self.store.now_iso();
        let next_enabled = req_enabled.unwrap_or(st.enabled);
        let mut next_cfg = st.config.clone();
        if let Some(strip) = req_strip {
            next_cfg.strip_unencrypted_inbound = strip;
        }

        let existing_keyring = read_keyring_readonly(&self.key_path)
            .map_err(|e| PluginApiError::internal(format!("读取本地密钥文件失败: {e}")))?;

        let mut rollback_guard = KeyringRollbackGuard::capture(&self.key_path)
            .map_err(|e| PluginApiError::internal(format!("读取本地密钥文件快照失败: {e}")))?;

        let (key_missing, active_key, retired_keys) = match action {
            Some("generate_key") | Some("rotate_key") => {
                let fresh = generate_active_key(now_iso.clone())
                    .map_err(|e| PluginApiError::internal(format!("生成密钥失败: {e}")))?;
                let mut retired = Vec::new();
                if let Some(prev) = existing_keyring {
                    retired.push(RetiredKeyMaterial {
                        key_id: prev.active.key_id,
                        fingerprint_sha256: prev.active.fingerprint_sha256,
                        created_at: prev.active.created_at,
                        retired_at: now_iso.clone(),
                        raw: prev.active.raw,
                    });
                    for old in prev.retired {
                        if retired.len() >= MAX_RETIRED_KEYS {
                            break;
                        }
                        if old.key_id != fresh.key_id {
                            retired.push(old);
                        }
                    }
                }
                rollback_guard.arm();
                write_keyring_atomic(&self.key_path, &fresh, &retired)
                    .map_err(|e| PluginApiError::internal(format!("写入本地密钥文件失败: {e}")))?;
                next_cfg.active_key_id = Some(fresh.key_id.clone());
                next_cfg.key_rotated_at = Some(now_iso.clone());
                (false, Some(fresh), retired)
            }
            Some("prune_retired_keys") => {
                let Some(prev) = existing_keyring else {
                    return Err(PluginApiError::conflict(
                        "thinking_sig_key_missing",
                        "本地密钥文件不存在，请先生成密钥",
                    ));
                };
                if !active_key_matches_expected(next_cfg.active_key_id.as_deref(), &prev.active) {
                    return Err(PluginApiError::conflict(
                        "thinking_sig_key_missing",
                        "本机主密钥与数据库配置不一致，请先重新生成本地密钥后再清理历史旧密钥",
                    ));
                }
                rollback_guard.arm();
                write_keyring_atomic(&self.key_path, &prev.active, &[])
                    .map_err(|e| PluginApiError::internal(format!("更新本地密钥文件失败: {e}")))?;
                (false, Some(prev.active), Vec::new())
            }
            Some(other) => {
                return Err(PluginApiError::bad_request(
                    "invalid_action",
                    format!("不支持的操作: {other}"),
                ));
            }
            None => {
                let had_expected_key = next_cfg
                    .active_key_id
                    .as_deref()
                    .is_some_and(|s| !s.is_empty());
                if next_enabled && existing_keyring.is_none() && !had_expected_key {
                    // First-ever enable: generate the initial VPS-local 256-bit key automatically.
                    let fresh = generate_active_key(now_iso.clone())
                        .map_err(|e| PluginApiError::internal(format!("生成密钥失败: {e}")))?;
                    rollback_guard.arm();
                    write_keyring_atomic(&self.key_path, &fresh, &[]).map_err(|e| {
                        PluginApiError::internal(format!("写入本地密钥文件失败: {e}"))
                    })?;
                    next_cfg.active_key_id = Some(fresh.key_id.clone());
                    next_cfg.key_rotated_at = Some(now_iso.clone());
                    (false, Some(fresh), Vec::new())
                } else {
                    let (missing, active, retired) = resolve_key_state(
                        next_enabled,
                        next_cfg.active_key_id.as_deref(),
                        existing_keyring,
                    );
                    if next_enabled && missing {
                        return Err(PluginApiError::conflict(
                            "thinking_sig_key_missing",
                            "本机缺少与配置匹配的密钥文件，请先点击“重新生成本地密钥”",
                        ));
                    }
                    (missing, active, retired)
                }
            }
        };

        let pg_cfg = serde_json::to_value(&next_cfg).unwrap_or_else(|_| json!({}));
        let rec = PluginRecord {
            id: PLUGIN_ID.to_owned(),
            enabled: next_enabled,
            config: pg_cfg,
            last_run_at: st.last_run_at.clone(),
            last_run_summary: None,
            updated_at: now_iso.clone(),
        };
        let saved = PluginsRepo::new(self.store.clone())
            .upsert_plugin(&rec)
            .await
            .map_err(|e| PluginApiError::internal(format!("保存插件配置失败: {e}")))?
            .publish(self.store.cache().as_ref());

        self.cipher
            .apply_config(CipherConfigInput {
                configured_enabled: next_enabled,
                strip_unencrypted_inbound: next_cfg.strip_unencrypted_inbound,
                key_missing,
                active_key,
                retired_keys,
            })
            .map_err(|e| PluginApiError::internal(format!("应用加密快照失败: {e}")))?;

        rollback_guard.disarm();
        st.enabled = next_enabled;
        st.config = next_cfg;
        st.updated_at = Some(saved.updated_at);
        drop(st);
        self.summary().await
    }

    pub async fn run_self_test(&self) -> Result<Value, PluginApiError> {
        let tested_at = self.store.now_iso();
        let report = self.cipher.self_test(tested_at.clone()).map_err(|code| {
            if code == "thinking_sig_key_missing" {
                PluginApiError::conflict(code, "本机尚未生成有效密钥，请先生成密钥后再执行自检")
            } else {
                PluginApiError::internal(format!("无损往返自检失败: {code}"))
            }
        })?;

        // Persist self-test report through the same drain+merge path to avoid double-counting.
        let _fg = self.flush_lock.lock().await;
        if let Err(error) = self
            .persist_summary_locked(Some((report.clone(), tested_at.clone())))
            .await
        {
            tracing::warn!(
                %error,
                "[plugin:anthropic-thinking-signature] persist self-test summary failed"
            );
        }
        let mut st = self.state.lock().await;
        st.last_self_test = Some(report.clone());
        st.last_run_at = Some(tested_at);
        Ok(json!({
            "plugin_id": PLUGIN_ID,
            "report": report,
        }))
    }

    /// Flushes dirty in-memory daily counters to PG `plugins.last_run_summary_json`.
    pub async fn flush_stats(&self) -> Result<bool, String> {
        let _fg = self.flush_lock.lock().await;
        self.persist_summary_locked(None).await
    }

    async fn persist_summary_locked(
        &self,
        self_test_update: Option<(SelfTestReport, String)>,
    ) -> Result<bool, String> {
        let now_ms = now_epoch_ms();
        let drained = self.cipher.take_pending_deltas(now_ms);
        if drained.is_none() && self_test_update.is_none() {
            return Ok(false);
        }
        let mut guard = DeltaRollbackGuard {
            cipher: &self.cipher,
            delta: drained,
        };
        let repo = PluginsRepo::new(self.store.clone());
        let existing = repo
            .get_plugin(PLUGIN_ID)
            .await
            .map_err(|e| format!("read {PLUGIN_ID} before flush failed: {e}"))?;
        let mut summary: PersistedSummary = existing
            .as_ref()
            .and_then(|r| r.last_run_summary.clone())
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let fallback_base = self.cipher.persisted_base_for_today(now_ms);
        let (next_today, newly_merged_today) = merge_persisted_summary_today(
            summary.today.take(),
            guard.delta.as_ref(),
            fallback_base,
        );
        summary.today = Some(next_today);
        if let Some((ref report, _)) = self_test_update {
            summary.last_self_test = Some(report.clone());
        }

        let (enabled, default_cfg, last_run_at) = {
            let st = self.state.lock().await;
            if summary.last_self_test.is_none() {
                summary.last_self_test = st.last_self_test.clone();
            }
            let ts = self_test_update
                .as_ref()
                .map(|(_, ts)| ts.clone())
                .or_else(|| st.last_run_at.clone())
                .unwrap_or_else(|| self.store.now_iso());
            (
                st.enabled,
                serde_json::to_value(&st.config).unwrap_or_else(|_| json!({})),
                ts,
            )
        };
        let summary_val = serde_json::to_value(&summary).unwrap_or_else(|_| json!({}));
        let committed = repo
            .update_plugin_last_run(PLUGIN_ID, enabled, &default_cfg, &last_run_at, &summary_val)
            .await
            .map_err(|e| format!("flush {PLUGIN_ID} stats failed: {e}"))?;
        committed.publish(self.store.cache().as_ref());
        if let Some(merged) = newly_merged_today {
            self.cipher.set_persisted_base(merged, now_epoch_ms());
        }
        guard.disarm();
        Ok(true)
    }
}

struct DeltaRollbackGuard<'a> {
    cipher: &'a ThinkingSigCipher,
    delta: Option<DailyStatsSnapshot>,
}

impl DeltaRollbackGuard<'_> {
    fn disarm(&mut self) {
        self.delta = None;
    }
}

impl Drop for DeltaRollbackGuard<'_> {
    fn drop(&mut self) {
        if let Some(ref d) = self.delta {
            self.cipher.restore_deltas_on_flush_err(d, now_epoch_ms());
        }
    }
}

struct KeyringRollbackGuard {
    path: PathBuf,
    prev_bytes: Option<Vec<u8>>,
    armed: bool,
}

impl KeyringRollbackGuard {
    fn capture(path: &Path) -> Result<Self, String> {
        let prev_bytes = match fs::read(path) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        Ok(Self {
            path: path.to_path_buf(),
            prev_bytes,
            armed: false,
        })
    }

    fn arm(&mut self) {
        self.armed = true;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for KeyringRollbackGuard {
    fn drop(&mut self) {
        if self.armed {
            match self.prev_bytes.as_deref() {
                Some(bytes) => {
                    if let Err(err) = write_raw_bytes_atomic(&self.path, bytes) {
                        tracing::error!(
                            %err,
                            path = %self.path.display(),
                            "[plugin:anthropic-thinking-signature] failed to roll back keyring file"
                        );
                    }
                }
                None => {
                    let _ = fs::remove_file(&self.path);
                }
            }
        }
        if let Some(ref mut bytes) = self.prev_bytes {
            bytes.zeroize();
        }
    }
}

fn active_key_matches_expected(expected_key_id: Option<&str>, active: &ActiveKeyMaterial) -> bool {
    expected_key_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none_or(|want| want == active.key_id)
}

fn merge_persisted_summary_today(
    existing_today: Option<DailyStatsSnapshot>,
    delta: Option<&DailyStatsSnapshot>,
    fallback_base: DailyStatsSnapshot,
) -> (DailyStatsSnapshot, Option<DailyStatsSnapshot>) {
    if let Some(d) = delta {
        let mut base = existing_today
            .filter(|t| t.date == d.date)
            .unwrap_or_else(|| DailyStatsSnapshot::empty_for_date(d.date.clone()));
        base.merge_from(d);
        (base.clone(), Some(base))
    } else {
        (existing_today.unwrap_or(fallback_base), None)
    }
}

fn generate_active_key(created_at: String) -> Result<ActiveKeyMaterial, &'static str> {
    let raw = RawKeyBytes::generate()?;
    let key_id = raw.key_id();
    let fingerprint_sha256 = raw.fingerprint_sha256();
    Ok(ActiveKeyMaterial {
        key_id,
        fingerprint_sha256,
        created_at,
        raw,
    })
}

fn resolve_key_state(
    _configured_enabled: bool,
    expected_key_id: Option<&str>,
    keyring: Option<LoadedKeyring>,
) -> (bool, Option<ActiveKeyMaterial>, Vec<RetiredKeyMaterial>) {
    let expected = expected_key_id.map(str::trim).filter(|s| !s.is_empty());
    match (expected, keyring) {
        (Some(want), Some(kr)) => {
            if kr.active.key_id == want {
                (false, Some(kr.active), kr.retired)
            } else if kr.retired.iter().any(|r| r.key_id == want) {
                // Local keyring still holds the expected key as retired; treat as mismatch/missing.
                (true, None, kr.retired)
            } else {
                (true, None, Vec::new())
            }
        }
        (Some(_), None) => (true, None, Vec::new()),
        (None, Some(kr)) => (false, Some(kr.active), kr.retired),
        (None, None) => (false, None, Vec::new()),
    }
}

fn extract_routing_compat(routing: &Value) -> Value {
    let preserve = routing
        .pointer("/compatibility/preserve_thinking_signatures")
        .and_then(Value::as_bool)
        == Some(true);
    let preserve_on_switch = routing
        .pointer("/compatibility/preserve_thinking_signatures_on_switch")
        .and_then(Value::as_bool)
        == Some(true);
    let pool_enabled = routing
        .pointer("/anthropic/thinking_signature_pool/enabled")
        .or_else(|| routing.pointer("/vendors/anthropic/anthropic/thinking_signature_pool/enabled"))
        .and_then(Value::as_bool)
        == Some(true);
    json!({
        "preserve_thinking_signatures": preserve,
        "preserve_thinking_signatures_on_switch": preserve_on_switch,
        "thinking_signature_pool_enabled": pool_enabled,
    })
}

fn decode_key_entry(entry: &DiskKeyEntry) -> Result<RawKeyBytes, String> {
    let mut raw_vec = B64_STD
        .decode(entry.key_b64.trim())
        .map_err(|e| format!("invalid base64 key material: {e}"))?;
    if raw_vec.len() != 32 {
        raw_vec.zeroize();
        return Err("invalid key length (expected 32 bytes)".to_owned());
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&raw_vec);
    raw_vec.zeroize();
    let raw = RawKeyBytes::from_bytes(arr);
    arr.zeroize();
    if raw.key_id() != entry.key_id {
        return Err("key_id integrity mismatch".to_owned());
    }
    Ok(raw)
}

fn read_keyring_readonly(path: &Path) -> Result<Option<LoadedKeyring>, String> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let disk: DiskKeyringFile =
        serde_json::from_slice(&bytes).map_err(|e| format!("corrupt keyring JSON: {e}"))?;
    let active_raw = decode_key_entry(&disk.active)?;
    let active = ActiveKeyMaterial {
        key_id: disk.active.key_id.clone(),
        fingerprint_sha256: disk.active.fingerprint_sha256.clone(),
        created_at: disk.active.created_at.clone(),
        raw: active_raw,
    };
    let mut retired = Vec::with_capacity(disk.retired.len());
    for r in &disk.retired {
        if let Ok(raw) = decode_key_entry(r) {
            retired.push(RetiredKeyMaterial {
                key_id: r.key_id.clone(),
                fingerprint_sha256: r.fingerprint_sha256.clone(),
                created_at: r.created_at.clone(),
                retired_at: r.retired_at.clone().unwrap_or_else(|| r.created_at.clone()),
                raw,
            });
        }
    }
    Ok(Some(LoadedKeyring { active, retired }))
}

fn write_keyring_atomic(
    path: &Path,
    active: &ActiveKeyMaterial,
    retired: &[RetiredKeyMaterial],
) -> Result<(), String> {
    let disk = DiskKeyringFile {
        version: 1,
        active: DiskKeyEntry {
            key_id: active.key_id.clone(),
            fingerprint_sha256: active.fingerprint_sha256.clone(),
            created_at: active.created_at.clone(),
            retired_at: None,
            key_b64: B64_STD.encode(active.raw.as_bytes()),
        },
        retired: retired
            .iter()
            .take(MAX_RETIRED_KEYS)
            .map(|r| DiskKeyEntry {
                key_id: r.key_id.clone(),
                fingerprint_sha256: r.fingerprint_sha256.clone(),
                created_at: r.created_at.clone(),
                retired_at: Some(r.retired_at.clone()),
                key_b64: B64_STD.encode(r.raw.as_bytes()),
            })
            .collect(),
    };
    let mut json_bytes = serde_json::to_vec_pretty(&disk).map_err(|e| e.to_string())?;
    let res = write_raw_bytes_atomic(path, &json_bytes);
    json_bytes.zeroize();
    res
}

fn write_raw_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "keyring path has no parent dir".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| format!("create data dir: {e}"))?;

    let suffix = format!(
        ".tmp.{}.{}",
        std::process::id(),
        now_epoch_ms().max(0) as u64
    );
    let tmp_path = parent.join(format!("{KEY_FILE_NAME}{suffix}"));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let write_res = (|| -> Result<(), std::io::Error> {
        let mut f = opts.open(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, path)?;
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyring_atomic_0600_integrity_fail_safe_and_routing_compat() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "vm2api-tsig-unit-{}-{}",
            std::process::id(),
            now_epoch_ms().max(0) as u64
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();
        let key_path = tmp_dir.join(KEY_FILE_NAME);

        let active = generate_active_key("2027-01-02T00:00:00.000Z".to_owned()).unwrap();
        let r1 = generate_active_key("2027-01-01T00:00:00.000Z".to_owned()).unwrap();
        let r2 = generate_active_key("2026-12-31T00:00:00.000Z".to_owned()).unwrap();
        let r3 = generate_active_key("2026-12-30T00:00:00.000Z".to_owned()).unwrap();
        let r4 = generate_active_key("2026-12-29T00:00:00.000Z".to_owned()).unwrap();
        let retired: Vec<RetiredKeyMaterial> = [r1, r2, r3, r4]
            .into_iter()
            .map(|k| RetiredKeyMaterial {
                key_id: k.key_id,
                fingerprint_sha256: k.fingerprint_sha256,
                created_at: k.created_at,
                retired_at: "2027-01-02T00:00:00.000Z".to_owned(),
                raw: k.raw,
            })
            .collect();

        write_keyring_atomic(&key_path, &active, &retired).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "keyring file must be 0600");
        }

        let loaded = read_keyring_readonly(&key_path).unwrap().expect("keyring");
        assert_eq!(loaded.active.key_id, active.key_id);
        assert_eq!(loaded.retired.len(), MAX_RETIRED_KEYS);

        // Matching expected key_id succeeds; missing file or wrong id fails safe to key_missing=true.
        let (miss_ok, act_ok, _) = resolve_key_state(true, Some(&active.key_id), Some(loaded));
        assert!(!miss_ok);
        assert!(act_ok.is_some());

        let (miss_none, act_none, _) = resolve_key_state(true, Some(&active.key_id), None);
        assert!(miss_none);
        assert!(act_none.is_none());

        let loaded2 = read_keyring_readonly(&key_path).unwrap().expect("keyring");
        let (miss_bad, act_bad, _) = resolve_key_state(true, Some("dead0000"), Some(loaded2));
        assert!(miss_bad);
        assert!(act_bad.is_none());

        // Tampered key_id on disk must fail integrity verification.
        let mut raw_json: Value = serde_json::from_slice(&fs::read(&key_path).unwrap()).unwrap();
        raw_json["active"]["key_id"] = json!("00000000");
        fs::write(&key_path, serde_json::to_vec(&raw_json).unwrap()).unwrap();
        let err = read_keyring_readonly(&key_path)
            .err()
            .expect("tampered key_id must be rejected");
        assert!(err.contains("key_id integrity mismatch"), "got: {err}");

        // Routing compatibility snapshot reads exact runtime JSON pointers.
        let compat = extract_routing_compat(&json!({
            "compatibility": {
                "preserve_thinking_signatures": true,
                "preserve_thinking_signatures_on_switch": false
            },
            "anthropic": {
                "thinking_signature_pool": { "enabled": true }
            }
        }));
        assert_eq!(
            compat,
            json!({
                "preserve_thinking_signatures": true,
                "preserve_thinking_signatures_on_switch": false,
                "thinking_signature_pool_enabled": true,
            })
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn rollback_guard_prune_mismatch_load_error_and_delta_guards() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "vm2api-tsig-guards-{}-{}",
            std::process::id(),
            now_epoch_ms().max(0) as u64
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();
        let key_path = tmp_dir.join(KEY_FILE_NAME);

        // P1-2: KeyringRollbackGuard restores previous bytes on drop and deletes new file if none existed.
        {
            let mut guard = KeyringRollbackGuard::capture(&key_path).unwrap();
            guard.arm();
            let first = generate_active_key("2027-01-02T00:00:00.000Z".to_owned()).unwrap();
            write_keyring_atomic(&key_path, &first, &[]).unwrap();
            assert!(key_path.exists());
            // Dropped armed without disarm -> removes newly created file.
        }
        assert!(!key_path.exists());

        let old_key = generate_active_key("2027-01-01T00:00:00.000Z".to_owned()).unwrap();
        write_keyring_atomic(&key_path, &old_key, &[]).unwrap();
        let original_bytes = fs::read(&key_path).unwrap();
        {
            let mut guard = KeyringRollbackGuard::capture(&key_path).unwrap();
            guard.arm();
            let new_key = generate_active_key("2027-01-02T00:00:00.000Z".to_owned()).unwrap();
            write_keyring_atomic(&key_path, &new_key, &[]).unwrap();
            assert_ne!(fs::read(&key_path).unwrap(), original_bytes);
            // Dropped armed without disarm -> restores original keyring bytes atomically.
        }
        assert_eq!(fs::read(&key_path).unwrap(), original_bytes);

        // P1-3: prune_retired_keys guard rejects mismatched active_key_id.
        assert!(active_key_matches_expected(None, &old_key));
        assert!(active_key_matches_expected(Some(&old_key.key_id), &old_key));
        assert!(!active_key_matches_expected(Some("deadbeef"), &old_key));

        // P1-4: mark_load_failed disables active cipher and sets load_error; apply_config clears it.
        let cipher = Arc::new(ThinkingSigCipher::new());
        cipher
            .apply_config(CipherConfigInput {
                configured_enabled: true,
                strip_unencrypted_inbound: true,
                key_missing: false,
                active_key: Some(old_key.clone()),
                retired_keys: Vec::new(),
            })
            .unwrap();
        assert!(cipher.snapshot().effective_enabled);
        assert!(!cipher.snapshot().load_error);

        cipher.mark_load_failed();
        assert!(!cipher.snapshot().effective_enabled);
        assert!(!cipher.snapshot().strip_unencrypted_inbound);
        assert!(cipher.snapshot().load_error);

        cipher
            .apply_config(CipherConfigInput {
                configured_enabled: true,
                strip_unencrypted_inbound: false,
                key_missing: false,
                active_key: Some(old_key),
                retired_keys: Vec::new(),
            })
            .unwrap();
        assert!(cipher.snapshot().effective_enabled);
        assert!(!cipher.snapshot().load_error);

        // P2-9 & P2-10: DeltaRollbackGuard restores counters on drop (simulating cancelled .await)
        // and self-test merge path never double-counts pending traffic.
        let now_ms = now_epoch_ms();
        let _ = cipher.encrypt_outbound("SIG_ONE", gateway_ir::VendorProto::Anthropic, None, false);
        assert_eq!(cipher.today_stats(now_ms).encrypted_count, 1);

        {
            let drained = cipher.take_pending_deltas(now_ms);
            assert!(drained.is_some());
            assert_eq!(cipher.today_stats(now_ms).encrypted_count, 0);
            let _guard = DeltaRollbackGuard {
                cipher: &cipher,
                delta: drained,
            };
            // Dropped without disarm -> delta restored.
        }
        assert_eq!(cipher.today_stats(now_ms).encrypted_count, 1);

        let drained = cipher.take_pending_deltas(now_ms).expect("pending delta");
        let (merged, newly_merged) = merge_persisted_summary_today(
            Some(cipher.persisted_base_for_today(now_ms)),
            Some(&drained),
            cipher.persisted_base_for_today(now_ms),
        );
        assert_eq!(merged.encrypted_count, 1);
        assert!(newly_merged.is_some());
        cipher.set_persisted_base(merged.clone(), now_ms);
        assert_eq!(cipher.today_stats(now_ms).encrypted_count, 1);

        // Self-test save with no new deltas preserves persisted base without doubling.
        let (after_selftest, updated_base) = merge_persisted_summary_today(
            Some(merged),
            None,
            cipher.persisted_base_for_today(now_ms),
        );
        assert!(updated_base.is_none());
        assert_eq!(after_selftest.encrypted_count, 1);

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
