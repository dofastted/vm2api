//! `vms`: PostgreSQL mirror of `vms/<id>.json`. Port of `src/lib/db/repos/vms-repo.mjs` and the
//! credential-free VM metadata loader of `account-runtime-repo.mjs:134-219` (`decodeVmRow`).
//!
//! The vm.json files are the source of truth during the rollback window (architecture §8.8):
//! this table only mirrors identity / expiry / presence flags (`buildSafeVmRowParams` never stores
//! a token). Deleting a slot — including moving it to the slot trash (plan §6.2) — must call
//! [`VmsRepo::remove`], otherwise a Node rollback would resurrect the slot from `vm_json`.

use super::{Committed, committed, committed_if, text_param};
use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{js_trim, json_stringify, to_js_string, truthy};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio_postgres::Row;

pub const ACTIVE_VM_KEY: &str = "active_vm";
const LIVE_VM_COLUMNS: &str = "id, name, status, schedulable, email, account_uuid, org_uuid, \
     oauth_expires_at, oauth_source, proxy_id, claude_code_version, timezone, locale, \
     owner_user_id, origin, vm_json, encrypted, file_mtime_ms, synced_at, created_at, updated_at, \
     prompt_mask_override";

/// `SENSITIVE_CREDENTIAL_KEYS` (oauth-credentials.mjs:303).
const SENSITIVE_CREDENTIAL_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "session_key",
    "accessToken",
    "refreshToken",
    "sessionKey",
    "id_token",
    "idToken",
    "api_key",
    "apiKey",
];
const CODEX_SECRET_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "id_token",
    "accessToken",
    "refreshToken",
    "idToken",
    "OPENAI_API_KEY",
    "openai_api_key",
    "api_key",
    "apiKey",
];
const MAX_SANITIZE_DEPTH: usize = 16;

fn strip_credential_secrets(mut m: Map<String, Value>) -> Map<String, Value> {
    for k in SENSITIVE_CREDENTIAL_KEYS {
        m.shift_remove(*k);
    }
    m
}

/// `hasAccessPresence(claude)`.
fn has_access_presence(c: &Map<String, Value>) -> bool {
    [
        "has_access",
        "has_api_key",
        "access_token",
        "accessToken",
        "api_key",
        "apiKey",
    ]
    .iter()
    .any(|k| c.get(*k).is_some_and(truthy))
}

/// `hasRefreshPresence(claude)`.
fn has_refresh_presence(c: &Map<String, Value>) -> bool {
    ["has_refresh", "refresh_token", "refreshToken"]
        .iter()
        .any(|k| c.get(*k).is_some_and(truthy))
}

fn non_empty_secret(v: &Value) -> bool {
    v.as_str().is_some_and(|s| !js_trim(s).is_empty())
}

/// `sanitizeCodexNode`.
fn sanitize_codex_node(v: &Value, flags: &mut (bool, bool), depth: usize) -> Value {
    if depth > MAX_SANITIZE_DEPTH {
        return Value::Null;
    }
    match v {
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|i| sanitize_codex_node(i, flags, depth + 1))
                .collect(),
        ),
        Value::Object(o) => {
            let mut out = Map::new();
            for (k, val) in o {
                match k.as_str() {
                    "__proto__" | "constructor" | "prototype" => continue,
                    "access_token" | "accessToken" => {
                        if non_empty_secret(val) {
                            flags.0 = true;
                        }
                        continue;
                    }
                    "refresh_token" | "refreshToken" => {
                        if non_empty_secret(val) {
                            flags.1 = true;
                        }
                        continue;
                    }
                    k2 if CODEX_SECRET_KEYS.contains(&k2) => continue,
                    _ => {}
                }
                out.insert(k.clone(), sanitize_codex_node(val, flags, depth + 1));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// `stripCodexSecrets(codex)`.
fn strip_codex_secrets(codex: &Value) -> Value {
    let Value::Object(o) = codex else {
        return codex.clone();
    };
    let mut flags = (
        o.get("has_access").is_some_and(truthy),
        o.get("has_refresh").is_some_and(truthy),
    );
    let Value::Object(mut out) = sanitize_codex_node(codex, &mut flags, 0) else {
        return Value::Null;
    };
    out.insert("has_access".into(), Value::Bool(flags.0));
    out.insert("has_refresh".into(), Value::Bool(flags.1));
    Value::Object(out)
}

fn label(vm: &Map<String, Value>, k: &str) -> String {
    vm.get(k)
        .filter(|v| truthy(v))
        .map(|v| js_trim(&to_js_string(v)).to_lowercase())
        .unwrap_or_default()
}

/// `isCodexVm(vm)` (`vm/vm-kind.mjs:normalizeVmKind`). Codex slots are out of scope for vm2d,
/// but a leftover vm.json must still be mirrored without its secrets.
pub fn is_codex_vm(vm: &Map<String, Value>) -> bool {
    let codex = |s: &str| {
        matches!(
            s,
            "openai" | "codex" | "codex_vm" | "openai_oauth" | "gpt" | "chatgpt"
        )
    };
    let claude = |s: &str| matches!(s, "anthropic" | "claude" | "claude_vm");
    let platform = label(vm, "platform");
    let family = label(vm, "family");
    let mut kind = label(vm, "kind");
    if kind.is_empty() {
        kind = label(vm, "credential_kind");
    }
    if kind.is_empty() {
        kind = label(vm, "node_type");
    }
    if codex(&platform) || codex(&family) || codex(&kind) {
        return true;
    }
    if claude(&platform) || claude(&family) || claude(&kind) {
        return false;
    }
    if vm.get("codex_kernel") == Some(&Value::Bool(true))
        || (vm.get("codex").is_some_and(Value::is_object) && !vm.get("claude").is_some_and(truthy))
    {
        return true;
    }
    if label(vm, "inference_engine") == "codex" {
        return true;
    }
    vm.get("runtime")
        .and_then(|r| r.get("codex_kernel"))
        .filter(|v| truthy(v))
        .is_some_and(|v| js_trim(&to_js_string(v)) == "1")
}

/// `normalizeOwnerId(id)`.
pub fn normalize_owner_id(v: Option<&Value>) -> Option<String> {
    let s = match v {
        Some(v) if truthy(v) => js_trim(&to_js_string(v)).to_string(),
        _ => String::new(),
    };
    (!s.is_empty()).then_some(s)
}

/// `vmOriginOf(vm)`.
pub fn vm_origin_of(vm: &Map<String, Value>) -> String {
    let origin = vm
        .get("origin")
        .filter(|v| truthy(v))
        .map(|v| js_trim(&to_js_string(v)).to_string())
        .unwrap_or_default();
    if matches!(
        origin.as_str(),
        "admin_assigned" | "user_created" | "platform"
    ) {
        return origin;
    }
    if normalize_owner_id(vm.get("owner_user_id")).is_some() {
        "admin_assigned".into()
    } else {
        "platform".into()
    }
}

/// Row parameters of the mirror (`buildSafeVmRowParams(vm, mtimeMs, now)`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SafeVmRow {
    pub id: String,
    pub name: Option<String>,
    pub status: Option<String>,
    pub schedulable: i32,
    pub email: Option<String>,
    pub account_uuid: Option<String>,
    pub org_uuid: Option<String>,
    pub oauth_expires_at: Option<String>,
    pub oauth_source: Option<String>,
    pub proxy_id: Option<String>,
    pub claude_code_version: Option<String>,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub owner_user_id: Option<String>,
    pub origin: String,
    pub vm_json: String,
    pub encrypted: i32,
    pub file_mtime_ms: Option<i64>,
    pub synced_at: String,
    pub created_at: Option<String>,
    pub updated_at: String,
    pub prompt_mask_override: Option<String>,
}

/// `buildSafeVmRowParams(vm, mtimeMs, now)`: credential-free mirror row. `encrypt` is
/// `maybeEncrypt` when a DB secret is configured (`None` = encryption off).
pub fn build_safe_vm_row(
    vm: &Map<String, Value>,
    mtime_ms: Option<f64>,
    now: &str,
    encrypt: Option<&dyn Fn(&str) -> String>,
) -> SafeVmRow {
    let empty = Map::new();
    let c: &Map<String, Value> = match vm.get("claude") {
        Some(Value::Object(o)) => o,
        _ => &empty,
    };
    let mut claude = c.clone();
    claude.insert("has_access".into(), Value::Bool(has_access_presence(c)));
    claude.insert("has_refresh".into(), Value::Bool(has_refresh_presence(c)));
    let safe_claude = strip_credential_secrets(claude);
    let codex = is_codex_vm(vm);
    let safe_codex: Option<Value> = vm.get("codex").map(|cx| match cx {
        Value::Object(_) => strip_codex_secrets(cx),
        other => other.clone(),
    });
    let mut safe_vm = vm.clone();
    safe_vm.insert("claude".into(), Value::Object(safe_claude.clone()));
    if let Some(sc) = &safe_codex {
        safe_vm.insert("codex".into(), sc.clone());
    }
    let mut safe_vm = strip_credential_secrets(safe_vm);
    for k in CODEX_SECRET_KEYS {
        safe_vm.shift_remove(*k);
    }
    let sc_get = |k: &str| safe_codex.as_ref().and_then(|v| v.get(k));
    let email = if codex {
        sc_get("email")
            .filter(|v| truthy(v))
            .or_else(|| vm.get("email").filter(|v| truthy(v)))
            .and_then(|v| text_param(Some(v)))
    } else {
        text_param(safe_claude.get("email"))
    };
    let account_uuid = if codex {
        None
    } else {
        text_param(safe_claude.get("account_uuid"))
    };
    let org_uuid = if codex {
        sc_get("chatgpt_account_id")
            .filter(|v| truthy(v))
            .and_then(|v| text_param(Some(v)))
    } else {
        text_param(safe_claude.get("org_uuid"))
    };
    let expires_raw: Option<&Value> = if codex {
        sc_get("expires_at")
            .filter(|v| !v.is_null())
            .or_else(|| vm.get("expires_at"))
    } else {
        c.get("expires_at")
    };
    let oauth_expires_at = match expires_raw {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => Some(to_js_string(v)),
    };
    let oauth_source = if codex {
        Some("codex-credentials".to_string())
    } else {
        text_param(safe_claude.get("source"))
    };
    let json = json_stringify(&Value::Object(safe_vm));
    let (vm_json, encrypted) = match encrypt {
        Some(f) => (f(&json), 1),
        None => (json, 0),
    };
    SafeVmRow {
        id: vm
            .get("id")
            .map(to_js_string)
            .unwrap_or_else(|| "undefined".into()),
        name: text_param(vm.get("name")),
        status: text_param(vm.get("status")),
        schedulable: if vm.get("schedulable") == Some(&Value::Bool(false)) {
            0
        } else {
            1
        },
        email,
        account_uuid,
        org_uuid,
        oauth_expires_at,
        oauth_source,
        proxy_id: text_param(vm.get("proxy").and_then(|p| p.get("id"))),
        claude_code_version: text_param(vm.get("claude_code_version")),
        timezone: text_param(vm.get("timezone")),
        locale: text_param(vm.get("locale")),
        owner_user_id: normalize_owner_id(vm.get("owner_user_id")),
        origin: vm_origin_of(vm),
        vm_json,
        encrypted,
        file_mtime_ms: mtime_ms.filter(|m| m.is_finite()).map(|m| m.floor() as i64),
        synced_at: now.to_string(),
        created_at: match vm.get("created_at") {
            None | Some(Value::Null) => Some(now.to_string()),
            v => text_param(v),
        },
        updated_at: now.to_string(),
        prompt_mask_override: vm
            .get("prompt_mask_override")
            .filter(|v| truthy(v))
            .map(|v| js_trim(&to_js_string(v)).to_lowercase())
            .filter(|s| !s.is_empty()),
    }
}

/// Decoded mirror row (`_decode(row)`): metadata plus the parsed vm.json (`vm`, `null` when it
/// cannot be decrypted/parsed). Legacy token columns always read back as `null`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VmMirror {
    pub id: String,
    pub name: Option<String>,
    pub status: Option<String>,
    pub schedulable: bool,
    pub email: Option<String>,
    pub account_uuid: Option<String>,
    pub org_uuid: Option<String>,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub session_key: Option<String>,
    pub oauth_expires_at: Option<String>,
    pub oauth_source: Option<String>,
    pub proxy_id: Option<String>,
    pub claude_code_version: Option<String>,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub owner_user_id: Option<String>,
    pub origin: Option<String>,
    pub encrypted: bool,
    pub file_mtime_ms: Option<i64>,
    pub synced_at: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub prompt_mask_override: Option<String>,
    pub vm: Option<Value>,
}

fn decode_json_column(store: &Store, raw: Option<&str>) -> Option<Value> {
    let plain = store.secret().maybe_decrypt(raw).ok()??;
    serde_json::from_str(&plain).ok()
}

impl VmMirror {
    fn from_row(store: &Store, r: &Row) -> Self {
        let vm = decode_json_column(store, r.get::<_, Option<&str>>("vm_json"));
        let prompt_mask_override = r
            .try_get::<_, Option<String>>("prompt_mask_override")
            .ok()
            .flatten()
            .or_else(|| {
                vm.as_ref()
                    .and_then(|v| v.get("prompt_mask_override"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        VmMirror {
            id: r.get("id"),
            name: r.get("name"),
            status: r.get("status"),
            schedulable: r.get::<_, Option<i32>>("schedulable").unwrap_or(0) != 0,
            email: r.get("email"),
            account_uuid: r.get("account_uuid"),
            org_uuid: r.get("org_uuid"),
            access_token: None,
            refresh_token: None,
            session_key: None,
            oauth_expires_at: r.get("oauth_expires_at"),
            oauth_source: r.get("oauth_source"),
            proxy_id: r.get("proxy_id"),
            claude_code_version: r.get("claude_code_version"),
            timezone: r.get("timezone"),
            locale: r.get("locale"),
            owner_user_id: r.get("owner_user_id"),
            origin: r.get("origin"),
            encrypted: r.get::<_, Option<i32>>("encrypted").unwrap_or(0) != 0,
            file_mtime_ms: r.get("file_mtime_ms"),
            synced_at: r.get("synced_at"),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
            prompt_mask_override,
            vm,
        }
    }
}

/// `decodeVmRow(row)` (account-runtime-repo.mjs:134): the parsed vm.json with row fallbacks, or a
/// minimal object rebuilt from the columns.
fn decode_vm_metadata(store: &Store, r: &Row) -> Option<Value> {
    let id: String = r.get("id");
    if id.is_empty() {
        return None;
    }
    let raw: Option<&str> = r.get("vm_json");
    let encrypted = r.get::<_, Option<i32>>("encrypted").unwrap_or(0) != 0;
    let parsed: Option<Value> = raw.filter(|s| !s.is_empty()).and_then(|s| {
        let json = if encrypted {
            store.secret().maybe_decrypt(Some(s)).ok()??
        } else {
            s.to_string()
        };
        serde_json::from_str(&json).ok()
    });
    let status: Option<String> = r.get("status");
    let schedulable: Option<i32> = r.get("schedulable");
    let owner: Option<String> = r.get("owner_user_id");
    let origin: Option<String> = r.get("origin");
    let prompt_mask_override: Option<String> = r
        .try_get::<_, Option<String>>("prompt_mask_override")
        .ok()
        .flatten();
    if let Some(Value::Object(mut p)) = parsed {
        let pid = p
            .get("id")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(Value::String(id));
        p.insert("id".into(), pid);
        if p.get("status").is_none_or(Value::is_null) {
            if let Some(s) = status {
                p.insert("status".into(), Value::String(s));
            }
        }
        if !p.contains_key("schedulable") {
            if let Some(s) = schedulable {
                p.insert("schedulable".into(), Value::Bool(s != 0));
            }
        }
        if !p.contains_key("owner_user_id") {
            if let Some(o) = owner {
                p.insert("owner_user_id".into(), Value::String(o));
            }
        }
        if !p.contains_key("origin") {
            if let Some(o) = origin {
                p.insert("origin".into(), Value::String(o));
            }
        }
        if !p.contains_key("prompt_mask_override") {
            if let Some(m) = prompt_mask_override {
                p.insert("prompt_mask_override".into(), Value::String(m));
            }
        }
        return Some(Value::Object(p));
    }
    let s = |c: &str| {
        r.get::<_, Option<String>>(c)
            .map(Value::String)
            .unwrap_or(Value::Null)
    };
    Some(serde_json::json!({
        "id": id,
        "name": s("name"),
        "status": status.unwrap_or_else(|| "unknown".into()),
        "schedulable": schedulable.is_none_or(|v| v != 0),
        "email": s("email"),
        "account_uuid": s("account_uuid"),
        "org_uuid": s("org_uuid"),
        "proxy_id": s("proxy_id"),
        "timezone": s("timezone"),
        "locale": s("locale"),
        "owner_user_id": owner,
        "origin": origin.unwrap_or_else(|| "platform".into()),
        "prompt_mask_override": prompt_mask_override,
        "claude": {
            "email": s("email"),
            "account_uuid": s("account_uuid"),
            "org_uuid": s("org_uuid"),
            "expires_at": s("oauth_expires_at"),
            "source": s("oauth_source"),
        },
    }))
}

pub struct VmsRepo {
    store: Store,
}

impl VmsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// `upsertFromVmJsonAsync(vm, { mtimeMs })`.
    pub async fn upsert_from_vm_json(
        &self,
        vm: &Map<String, Value>,
        mtime_ms: Option<f64>,
    ) -> Result<Committed<Option<VmMirror>>> {
        if !vm.get("id").is_some_and(truthy) {
            return Ok(Committed::new(None, super::Invalidation::none()));
        }
        let sb = self.store.secret().clone();
        let enc = |s: &str| sb.maybe_encrypt(Some(s)).unwrap_or_default();
        let p = build_safe_vm_row(
            vm,
            mtime_ms,
            &self.store.now_iso(),
            if sb.enabled() { Some(&enc) } else { None },
        );
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                &format!(
                    "INSERT INTO vms (id, name, status, schedulable, email, account_uuid, org_uuid, oauth_expires_at, \
                     oauth_source, proxy_id, claude_code_version, timezone, locale, owner_user_id, origin, vm_json, \
                     encrypted, file_mtime_ms, synced_at, created_at, updated_at, prompt_mask_override) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22) \
                     ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name, status = EXCLUDED.status, \
                     schedulable = EXCLUDED.schedulable, email = EXCLUDED.email, account_uuid = EXCLUDED.account_uuid, \
                     org_uuid = EXCLUDED.org_uuid, oauth_expires_at = EXCLUDED.oauth_expires_at, \
                     oauth_source = EXCLUDED.oauth_source, proxy_id = EXCLUDED.proxy_id, \
                     claude_code_version = EXCLUDED.claude_code_version, timezone = EXCLUDED.timezone, \
                     locale = EXCLUDED.locale, owner_user_id = EXCLUDED.owner_user_id, origin = EXCLUDED.origin, \
                     vm_json = EXCLUDED.vm_json, encrypted = EXCLUDED.encrypted, file_mtime_ms = EXCLUDED.file_mtime_ms, \
                     synced_at = EXCLUDED.synced_at, updated_at = EXCLUDED.updated_at, \
                     prompt_mask_override = EXCLUDED.prompt_mask_override RETURNING {LIVE_VM_COLUMNS}"
                ),
                &[
                    &p.id,
                    &p.name,
                    &p.status,
                    &p.schedulable,
                    &p.email,
                    &p.account_uuid,
                    &p.org_uuid,
                    &p.oauth_expires_at,
                    &p.oauth_source,
                    &p.proxy_id,
                    &p.claude_code_version,
                    &p.timezone,
                    &p.locale,
                    &p.owner_user_id,
                    &p.origin,
                    &p.vm_json,
                    &p.encrypted,
                    &p.file_mtime_ms,
                    &p.synced_at,
                    &p.created_at,
                    &p.updated_at,
                    &p.prompt_mask_override,
                ],
            )
            .await?;
        Ok(committed(
            row.map(|r| VmMirror::from_row(&self.store, &r)),
            &["vms"],
        ))
    }

    pub async fn get(&self, id: &str) -> Result<Option<VmMirror>> {
        let c = self.store.db().hot().await?;
        Ok(c.query_opt(
            &format!("SELECT {LIVE_VM_COLUMNS} FROM vms WHERE id = $1"),
            &[&id],
        )
        .await?
        .map(|r| VmMirror::from_row(&self.store, &r)))
    }

    pub async fn list(&self) -> Result<Vec<VmMirror>> {
        let c = self.store.db().heavy().await?;
        Ok(c.query(
            &format!("SELECT {LIVE_VM_COLUMNS} FROM vms ORDER BY id"),
            &[],
        )
        .await?
        .iter()
        .map(|r| VmMirror::from_row(&self.store, r))
        .collect())
    }

    /// Candidates only: the mirror can lag behind an ownership change on disk.
    pub async fn ids_by_owner(&self, owner: &str) -> Result<Vec<String>> {
        let c = self.store.db().hot().await?;
        Ok(
            c.query("SELECT id FROM vms WHERE owner_user_id = $1", &[&owner])
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect(),
        )
    }

    pub async fn ids(&self) -> Result<Vec<String>> {
        let c = self.store.db().hot().await?;
        Ok(c.query("SELECT id FROM vms ORDER BY id", &[])
            .await?
            .iter()
            .map(|r| r.get(0))
            .collect())
    }

    /// `removeAsync(id)` + `deleteVmRowsPg`: atomically removes the slot's `vms` row AND every
    /// per-slot scheduler/runtime/plugin row (`vm_pool_members`, `account_runtime`,
    /// `sticky_sessions`, `plugin_slot_states`, `scheduler_node_penalties`,
    /// `scheduler_sticky_bindings`, `scheduler_pool_members`) and bumps
    /// `scheduler_pools.config_version` for affected pools
    /// (2.0.214-slot-lifecycle/vm/vm-db-sync.mjs).
    pub async fn remove(&self, id: &str) -> Result<Committed<bool>> {
        const SLOT_NODE_TYPES: &[&str] = &["claude_vm", "codex_vm"];
        const DELETE_VM_ROWS_SQL: &str = "WITH
  vms_gone AS (DELETE FROM vms WHERE id = $1 RETURNING 1),
  vm_pool_members_gone AS (DELETE FROM vm_pool_members WHERE vm_id = $1 RETURNING 1),
  account_runtime_gone AS (DELETE FROM account_runtime WHERE vm_id = $1 RETURNING 1),
  sticky_sessions_gone AS (DELETE FROM sticky_sessions WHERE vm_id = $1 RETURNING 1),
  plugin_slot_states_gone AS (DELETE FROM plugin_slot_states WHERE vm_id = $1 RETURNING 1),
  scheduler_node_penalties_gone AS (
    DELETE FROM scheduler_node_penalties WHERE node_type = ANY($2::text[]) AND node_id = $1 RETURNING 1),
  scheduler_sticky_bindings_gone AS (
    DELETE FROM scheduler_sticky_bindings WHERE node_type = ANY($2::text[]) AND node_id = $1 RETURNING 1),
  scheduler_pool_members_gone AS (
    DELETE FROM scheduler_pool_members WHERE node_type = ANY($2::text[]) AND node_id = $1 RETURNING pool_id),
  scheduler_pools_gone AS (
    UPDATE scheduler_pools SET config_version = config_version + 1, updated_at = $3
    WHERE id IN (SELECT pool_id FROM scheduler_pool_members_gone) RETURNING 1)
SELECT
  (SELECT count(*) FROM vms_gone)::int AS vms,
  (SELECT count(*) FROM vm_pool_members_gone)::int AS vm_pool_members,
  (SELECT count(*) FROM account_runtime_gone)::int AS account_runtime,
  (SELECT count(*) FROM sticky_sessions_gone)::int AS sticky_sessions,
  (SELECT count(*) FROM plugin_slot_states_gone)::int AS plugin_slot_states,
  (SELECT count(*) FROM scheduler_node_penalties_gone)::int AS scheduler_node_penalties,
  (SELECT count(*) FROM scheduler_sticky_bindings_gone)::int AS scheduler_sticky_bindings,
  (SELECT count(*) FROM scheduler_pool_members_gone)::int AS scheduler_pool_members,
  (SELECT count(*) FROM scheduler_pools_gone)::int AS scheduler_pools";
        let now_iso = crate::jscompat_local::iso_from_ms(self.store.now_ms());
        let c = self.store.db().write().await?;
        let row = c
            .query_one(DELETE_VM_ROWS_SQL, &[&id, &SLOT_NODE_TYPES, &now_iso])
            .await?;
        let vms_n: i32 = row.get("vms");
        let mut tables: Vec<&'static str> = Vec::new();
        for col in [
            "vms",
            "vm_pool_members",
            "account_runtime",
            "sticky_sessions",
            "plugin_slot_states",
            "scheduler_node_penalties",
            "scheduler_sticky_bindings",
            "scheduler_pool_members",
            "scheduler_pools",
        ] {
            if row.get::<_, i32>(col) > 0 {
                tables.push(col);
            }
        }
        let changed = !tables.is_empty();
        Ok(committed_if(vms_n > 0, changed, &tables))
    }

    /// Scan per-slot child tables (`vm_pool_members`, `account_runtime`, `sticky_sessions`,
    /// `plugin_slot_states`, `scheduler_node_penalties`, `scheduler_sticky_bindings`,
    /// `scheduler_pool_members`) for distinct `(table, slot_id, node_type)` entries so `D1`
    /// reconciliation can detect orphan child rows without ever touching `vms`, `accounts`, or
    /// `slot_identities`.
    pub async fn list_d1_child_refs(&self) -> Result<Vec<(String, String, Option<String>)>> {
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT 'vm_pool_members'::text AS tbl, vm_id AS slot_id, NULL::text AS node_type FROM vm_pool_members \
                 UNION \
                 SELECT 'account_runtime'::text, vm_id, NULL::text FROM account_runtime \
                 UNION \
                 SELECT 'sticky_sessions'::text, vm_id, NULL::text FROM sticky_sessions WHERE vm_id IS NOT NULL \
                 UNION \
                 SELECT 'plugin_slot_states'::text, vm_id, NULL::text FROM plugin_slot_states \
                 UNION \
                 SELECT 'scheduler_node_penalties'::text, node_id, node_type FROM scheduler_node_penalties WHERE node_type IN ('claude_vm', 'codex_vm') \
                 UNION \
                 SELECT 'scheduler_sticky_bindings'::text, node_id, node_type FROM scheduler_sticky_bindings WHERE node_type IN ('claude_vm', 'codex_vm') \
                 UNION \
                 SELECT 'scheduler_pool_members'::text, node_id, node_type FROM scheduler_pool_members WHERE node_type IN ('claude_vm', 'codex_vm')",
                &[],
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let tbl: String = r.get("tbl");
            let slot_id: String = r.get("slot_id");
            let node_type: Option<String> = r.get("node_type");
            if !slot_id.is_empty() {
                out.push((tbl, slot_id, node_type));
            }
        }
        Ok(out)
    }

    /// Delete orphan child rows for `id` across per-slot child tables, atomically guarded by
    /// `NOT EXISTS (SELECT 1 FROM vms WHERE id = $1)` so an `E1` row in `vms` (or any row in
    /// `accounts`/`slot_identities`) is NEVER touched!
    pub async fn remove_orphan_child_rows(&self, id: &str) -> Result<Committed<usize>> {
        const SLOT_NODE_TYPES: &[&str] = &["claude_vm", "codex_vm"];
        const SQL: &str = "WITH
  guard AS (SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM vms WHERE id = $1)),
  vm_pool_members_gone AS (DELETE FROM vm_pool_members WHERE vm_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING 1),
  account_runtime_gone AS (DELETE FROM account_runtime WHERE vm_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING 1),
  sticky_sessions_gone AS (DELETE FROM sticky_sessions WHERE vm_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING 1),
  plugin_slot_states_gone AS (DELETE FROM plugin_slot_states WHERE vm_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING 1),
  scheduler_node_penalties_gone AS (
    DELETE FROM scheduler_node_penalties WHERE node_type = ANY($2::text[]) AND node_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING 1),
  scheduler_sticky_bindings_gone AS (
    DELETE FROM scheduler_sticky_bindings WHERE node_type = ANY($2::text[]) AND node_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING 1),
  scheduler_pool_members_gone AS (
    DELETE FROM scheduler_pool_members WHERE node_type = ANY($2::text[]) AND node_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING pool_id),
  scheduler_pools_gone AS (
    UPDATE scheduler_pools SET config_version = config_version + 1, updated_at = $3
    WHERE id IN (SELECT pool_id FROM scheduler_pool_members_gone) RETURNING 1)
SELECT
  (SELECT count(*) FROM vm_pool_members_gone)::int AS vm_pool_members,
  (SELECT count(*) FROM account_runtime_gone)::int AS account_runtime,
  (SELECT count(*) FROM sticky_sessions_gone)::int AS sticky_sessions,
  (SELECT count(*) FROM plugin_slot_states_gone)::int AS plugin_slot_states,
  (SELECT count(*) FROM scheduler_node_penalties_gone)::int AS scheduler_node_penalties,
  (SELECT count(*) FROM scheduler_sticky_bindings_gone)::int AS scheduler_sticky_bindings,
  (SELECT count(*) FROM scheduler_pool_members_gone)::int AS scheduler_pool_members,
  (SELECT count(*) FROM scheduler_pools_gone)::int AS scheduler_pools";
        let now_iso = crate::jscompat_local::iso_from_ms(self.store.now_ms());
        let c = self.store.db().write().await?;
        let row = c.query_one(SQL, &[&id, &SLOT_NODE_TYPES, &now_iso]).await?;
        let mut tables: Vec<&'static str> = Vec::new();
        let mut total = 0usize;
        for col in [
            "vm_pool_members",
            "account_runtime",
            "sticky_sessions",
            "plugin_slot_states",
            "scheduler_node_penalties",
            "scheduler_sticky_bindings",
            "scheduler_pool_members",
            "scheduler_pools",
        ] {
            let n = row.get::<_, i32>(col);
            if n > 0 {
                tables.push(col);
                if col != "scheduler_pools" {
                    total += n as usize;
                }
            }
        }
        Ok(committed_if(total, !tables.is_empty(), &tables))
    }

    pub async fn count(&self) -> Result<i64> {
        let c = self.store.db().hot().await?;
        Ok(c.query_one("SELECT COUNT(*)::int AS c FROM vms", &[])
            .await?
            .get::<_, i32>(0) as i64)
    }

    /// `listAllVmsAsync(pgPool)`: id → credential-free VM metadata (`decodeVmRow`).
    pub async fn list_all_metadata(&self) -> Result<Vec<(String, Value)>> {
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT id, name, status, schedulable, email, account_uuid, org_uuid, oauth_expires_at, oauth_source, \
                 proxy_id, claude_code_version, timezone, locale, vm_json, encrypted, file_mtime_ms, synced_at, \
                 created_at, updated_at, owner_user_id, origin, prompt_mask_override FROM vms ORDER BY id",
                &[],
            )
            .await?;
        let mut out = Vec::new();
        for r in &rows {
            if let Some(vm) = decode_vm_metadata(&self.store, r) {
                if let Some(id) = vm.get("id").filter(|v| truthy(v)).map(to_js_string) {
                    out.push((id, vm));
                }
            }
        }
        Ok(out)
    }

    pub async fn get_active_vm_id(&self) -> Result<Value> {
        self.store
            .settings()
            .get_or(ACTIVE_VM_KEY, Value::Null)
            .await
    }

    pub async fn set_active_vm_id(&self, id: &str) -> Result<()> {
        self.store
            .settings()
            .set(ACTIVE_VM_KEY, &Value::String(id.to_string()))
            .await?;
        Ok(())
    }

    pub async fn clear_active_vm_id(&self) -> Result<()> {
        self.store.settings().remove(ACTIVE_VM_KEY).await
    }
}
