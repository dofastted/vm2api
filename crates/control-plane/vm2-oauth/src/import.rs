//! Credential import commit and the vm.json metadata mirror.
//!
//! Ports oauth/import-commit.mjs `importedCredentialFromOauth` (:96) and oauth-credentials.mjs
//! `stripCredentialSecrets` (:371), `persistOauthToVm` (:1271), `restoreScheduleAfterLiveCredential` (:1260),
//! the temp-park helpers `setVmTempPark`/`clearVmTempPark`/`clearClaudeAuthCooldown`/`isQuotaParkReason`
//! (:1404-1530) and `mirrorWorkerCredentialsToVm` (:1248).
//!
//! vm.json never receives a token: only presence flags, expiry, identity and mode. The slot actor applies
//! these transforms and writes the file. `ensureVmSlotMachineProfile` (identity package, S2) is a hook.

use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::credfile::{expires_at_to_ms, normalize_oauth};
use crate::js::{self, or, truthy};
use crate::lifecycle::{LifecycleEvent, TrackerCall};
use crate::mode::{
    self, credential_mode_from_oauth, flatten_oauth_identity, is_official_setup_token_mode,
    is_setup_token_mode,
};
use crate::revocation;
use crate::worker::{WorkerExecutor, WorkerTarget};

const SENSITIVE_CREDENTIAL_KEYS: [&str; 10] = [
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

/// `stripCredentialSecrets` (in place).
pub fn strip_credential_secrets(claude: &mut Value) {
    if let Value::Object(m) = claude {
        for k in SENSITIVE_CREDENTIAL_KEYS {
            m.shift_remove(k);
        }
    }
}

static QUOTA_PARK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^quota_\d+[mhd]|account_quota_exhausted|^rate_limited$").expect("regex")
});

pub fn is_quota_park_reason(reason: Option<&Value>) -> bool {
    QUOTA_PARK.is_match(&js::str_or_empty(reason))
}

fn parse_temp_park_until_ms(raw: Option<&Value>) -> i64 {
    match raw {
        None | Some(Value::Null) => 0,
        Some(Value::String(s)) if s.is_empty() => 0,
        Some(v) => {
            let n = js::to_number(Some(v));
            if n.is_finite() && n > 0.0 {
                return n.floor() as i64;
            }
            if let Value::String(s) = v
                && let Some(p) = js::date_parse(s)
                && p > 0
            {
                return p;
            }
            0
        }
    }
}

fn trimmed(v: Option<&Value>) -> Option<String> {
    let s = js::str_or_empty(v).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn claude_mut(vm: &mut Value) -> &mut Map<String, Value> {
    if !vm.is_object() {
        *vm = json!({});
    }
    let m = vm.as_object_mut().expect("object");
    let entry = m.entry("claude").or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    entry.as_object_mut().expect("object")
}

/// `setVmTempPark(vm, { until, reason, now })`: both mirrors kept identical.
pub fn set_vm_temp_park(vm: &mut Value, until: Option<&Value>, reason: Option<&str>, now_ms: i64) {
    let until_ms = parse_temp_park_until_ms(until);
    let why = reason.map(str::trim).unwrap_or("").to_string();
    {
        let c = claude_mut(vm);
        if until_ms > now_ms {
            c.insert("temp_unschedulable_until".into(), json!(until_ms));
        } else {
            c.shift_remove("temp_unschedulable_until");
        }
        if !why.is_empty() {
            c.insert("temp_unschedulable_reason".into(), json!(why));
        } else {
            c.shift_remove("temp_unschedulable_reason");
        }
    }
    let m = vm.as_object_mut().expect("object");
    if until_ms > now_ms {
        m.insert("temp_unschedulable_until".into(), json!(until_ms));
    } else {
        m.shift_remove("temp_unschedulable_until");
    }
    if !why.is_empty() {
        m.insert("temp_unschedulable_reason".into(), json!(why));
    } else {
        m.shift_remove("temp_unschedulable_reason");
    }
}

/// `clearVmTempPark(vm, { clearGeneration })`.
pub fn clear_vm_temp_park(vm: &mut Value, clear_generation: bool) {
    let Some(m) = vm.as_object_mut() else { return };
    if let Some(Value::Object(c)) = m.get_mut("claude") {
        c.shift_remove("temp_unschedulable_until");
        c.shift_remove("temp_unschedulable_reason");
        if clear_generation {
            c.shift_remove("oauth_401_generation");
        }
    }
    m.shift_remove("temp_unschedulable_until");
    m.shift_remove("temp_unschedulable_reason");
}

fn find_preserved_quota_park(vm: &Value, now_ms: i64) -> Option<(i64, Option<String>)> {
    let top_until = parse_temp_park_until_ms(vm.get("temp_unschedulable_until"));
    let claude_until =
        parse_temp_park_until_ms(js::get(vm.get("claude"), "temp_unschedulable_until"));
    let top_reason = trimmed(vm.get("temp_unschedulable_reason"));
    let claude_reason = trimmed(js::get(vm.get("claude"), "temp_unschedulable_reason"));
    let is_q = |r: &Option<String>| {
        is_quota_park_reason(r.as_ref().map(|s| Value::String(s.clone())).as_ref())
    };
    let top_q = is_q(&top_reason) && (top_until > now_ms || top_until == 0);
    let claude_q = is_q(&claude_reason) && (claude_until > now_ms || claude_until == 0);
    match (top_q, claude_q) {
        (true, true) => Some(if top_until >= claude_until {
            (top_until, top_reason)
        } else {
            (claude_until, claude_reason)
        }),
        (true, false) => Some((top_until, top_reason)),
        (false, true) => Some((claude_until, claude_reason)),
        _ => None,
    }
}

/// `clearClaudeAuthCooldown`: drop the auth park, keep a quota park.
pub fn clear_claude_auth_cooldown(vm: &mut Value, now_ms: i64) {
    if let Some((until, reason)) = find_preserved_quota_park(vm, now_ms) {
        let until_v = if until != 0 {
            json!(until)
        } else {
            Value::Null
        };
        set_vm_temp_park(vm, Some(&until_v), reason.as_deref(), now_ms);
        if let Some(Value::Object(c)) = vm.get_mut("claude") {
            c.shift_remove("oauth_401_generation");
        }
        return;
    }
    clear_vm_temp_park(vm, true);
}

/// A verified grant can also undo a legacy usage-401 park. Presence alone cannot.
pub fn restore_schedule_after_live_credential(
    vm: &mut Value,
    operator_import: bool,
    live_grant: bool,
    now_ms: i64,
) {
    if !crate::monitor::has_credential_presence(vm.get("claude")) {
        return;
    }
    revocation::migrate_schedule_record(vm);
    if !truthy(vm.get("unschedulable")) {
        return;
    }
    if !operator_import
        && live_grant
        && js::get(vm.get("unschedulable"), "reason") == Some(&json!("oauth_revoked"))
    {
        revocation::apply_clear_unschedulable(vm, "recover_ok", now_ms);
        return;
    }
    revocation::apply_clear_unschedulable(
        vm,
        if operator_import {
            "credential_import"
        } else {
            "credential_present"
        },
        now_ms,
    );
    if truthy(vm.get("unschedulable")) {
        return;
    }
    let status = js::str_or_empty(vm.get("status")).to_lowercase();
    if ["stopped", "paused", "disabled"].contains(&status.as_str())
        && let Some(m) = vm.as_object_mut()
    {
        m.insert("status".into(), json!("running"));
    }
}

/// `ensureVmSlotMachineProfile` + timezone/locale fill (identity package).
pub type MachineProfileHook = Arc<dyn Fn(&mut Value) + Send + Sync>;

#[derive(Clone, Default)]
pub struct PersistOptions {
    pub accept_live_grant: bool,
    pub operator_import: bool,
    pub actor: Option<String>,
    pub machine_profile: Option<MachineProfileHook>,
}

static PREV_REVOKED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)oauth_revoked|token has been revoked|token_revoked|invalidated oauth token")
        .expect("regex")
});

/// `persistOauthToVm` on the parsed vm.json. Returns the lifecycle calls Node makes (auto-close cancelled).
pub fn persist_oauth_to_vm(
    vm: &mut Value,
    cred: &Value,
    opts: &PersistOptions,
    now_ms: i64,
) -> Vec<TrackerCall> {
    if !vm.is_object() {
        *vm = json!({});
    }
    let prev = vm
        .get("claude")
        .filter(|c| truthy(Some(c)))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let prev_revoked = PREV_REVOKED.is_match(&js::str_or_empty(or(&[
        prev.get("refresh_error"),
        prev.get("temp_unschedulable_reason"),
        vm.get("schedule_disabled_reason"),
    ])));
    let prev_exp = expires_at_to_ms(prev.get("expires_at"));
    let n = normalize_oauth(cred, now_ms);
    let next_exp = expires_at_to_ms(n.get("expires_at"));
    let rotated = (next_exp != 0.0 && prev_exp != 0.0 && next_exp > prev_exp + 2000.0)
        || (truthy(n.get("_token_version"))
            && truthy(prev.get("_token_version"))
            && js::to_number(n.get("_token_version")) > js::to_number(prev.get("_token_version")));
    let mut probe = cred.as_object().cloned().unwrap_or_default();
    probe.insert(
        "mode".into(),
        or(&[cred.get("mode"), cred.get("type"), prev.get("mode")])
            .cloned()
            .unwrap_or(Value::Null),
    );
    let mode = credential_mode_from_oauth(&Value::Object(probe));
    let mut claude = prev.clone();
    strip_credential_secrets(&mut claude);
    let c = claude.as_object_mut().expect("object");
    let differs = |k: &str| truthy(n.get(k)) && truthy(prev.get(k)) && n.get(k) != prev.get(k);
    if opts.operator_import || differs("account_uuid") || differs("org_uuid") {
        c.shift_remove("subscription_type");
        c.shift_remove("rate_limit_tier");
        c.shift_remove("subscription_profile");
    }
    // Rotated credential files can still carry the plan from the original login.
    if !truthy(c.get("subscription_type")) && !truthy(c.get("subscription_profile")) {
        for k in ["subscription_type", "rate_limit_tier"] {
            if truthy(n.get(k)) {
                c.insert(k.into(), n[k].clone());
            }
        }
    }
    if truthy(or(&[
        n.get("access_token"),
        cred.get("has_access"),
        cred.get("has_api_key"),
        cred.get("api_key"),
    ])) {
        c.insert("has_access".into(), json!(true));
    }
    if truthy(or(&[n.get("refresh_token"), cred.get("has_refresh")])) {
        c.insert("has_refresh".into(), json!(true));
    }
    for k in ["expires_at", "email", "account_uuid", "org_uuid"] {
        if truthy(n.get(k)) {
            c.insert(k.into(), n[k].clone());
        }
    }
    if is_official_setup_token_mode(mode) {
        c.insert("scope".into(), json!("user:inference"));
    } else if truthy(n.get("scope")) {
        let s = n["scope"].clone();
        c.insert(
            "scope".into(),
            if is_setup_token_mode(mode) && s == json!("inference") {
                json!("user:inference")
            } else {
                s
            },
        );
    } else if is_setup_token_mode(mode) {
        c.insert("scope".into(), json!("user:inference"));
    }
    if truthy(n.get("source")) {
        c.insert("source".into(), n["source"].clone());
    }
    c.insert("mode".into(), json!(mode));
    if opts.operator_import {
        let reg = if cred.get("oauth_registration") == Some(&json!("console")) {
            "console"
        } else {
            "oauth"
        };
        c.insert("oauth_registration".into(), json!(reg));
    }
    if mode != "apikey" && c.get("account_tier") != Some(&json!("max")) {
        c.insert("account_tier".into(), json!("pro"));
        let src = or(&[c.get("account_tier_source"), Some(&json!("default"))])
            .cloned()
            .unwrap_or(json!("default"));
        c.insert("account_tier_source".into(), src);
    }
    let scheme = mode::resolve_auth_scheme(
        mode,
        or(&[
            cred.get("auth_scheme"),
            cred.get("authScheme"),
            prev.get("auth_scheme"),
        ]),
    );
    c.insert("auth_scheme".into(), json!(scheme));
    if mode == "apikey" {
        c.insert("has_api_key".into(), json!(true));
        c.insert("has_refresh".into(), json!(false));
        c.shift_remove("expires_at");
        c.shift_remove("scope");
    } else if is_official_setup_token_mode(mode)
        || (is_setup_token_mode(mode) && !truthy(n.get("refresh_token")))
    {
        c.shift_remove("has_api_key");
        c.insert("has_refresh".into(), json!(false));
    } else {
        c.shift_remove("has_api_key");
    }
    vm.as_object_mut()
        .expect("object")
        .insert("claude".into(), claude);
    let wants_profile = truthy(js::get(vm.get("claude"), "account_uuid"))
        || truthy(js::get(vm.get("claude"), "email"))
        || truthy(vm.get("machine_profile"));
    if wants_profile && let Some(hook) = &opts.machine_profile {
        hook(vm);
    }
    let iso_now = js::iso_from_ms(now_ms);
    let rejected = truthy(vm.pointer("/unschedulable/detail/grant_rejected"));
    let live_grant = truthy(n.get("access_token"))
        && (opts.accept_live_grant || (rotated && next_exp > now_ms as f64 && !rejected));
    if prev_revoked && !live_grant && !opts.operator_import {
        let keep = or(&[prev.get("refresh_error"), Some(&json!("oauth_revoked"))])
            .cloned()
            .unwrap_or(json!("oauth_revoked"));
        claude_mut(vm).insert("refresh_error".into(), keep);
        vm.as_object_mut()
            .expect("object")
            .insert("updated_at".into(), json!(iso_now));
        return Vec::new();
    }
    {
        let c = claude_mut(vm);
        c.insert("refresh_error".into(), Value::Null);
        c.insert("refreshed_at".into(), json!(iso_now));
        let tv = if truthy(n.get("_token_version")) {
            n["_token_version"].clone()
        } else {
            json!(now_ms)
        };
        c.insert("_token_version".into(), tv);
    }
    let prev_auto_stop = revocation::sanitize_auto_stop(vm.get("auto_stop"));
    clear_claude_auth_cooldown(vm, now_ms);
    restore_schedule_after_live_credential(vm, opts.operator_import, live_grant, now_ms);
    {
        let m = vm.as_object_mut().expect("object");
        // operatorImport: clearAutoStop; otherwise clearPendingAutoStop.
        if opts.operator_import
            || (!truthy(m.get("unschedulable"))
                && js::get(m.get("auto_stop"), "state") == Some(&json!("pending")))
        {
            m.shift_remove("auto_stop");
        }
        m.insert("updated_at".into(), json!(iso_now));
    }
    let mut calls = Vec::new();
    if let Some(prev_stop) = prev_auto_stop
        && prev_stop.get("state") == Some(&json!("pending"))
        && js::get(vm.get("auto_stop"), "state") != Some(&json!("pending"))
    {
        let slot_id = js::str_or_empty(vm.get("id"));
        let cancel_reason = if opts.operator_import {
            "credential_import"
        } else {
            "refresh_recovered"
        };
        let provider = if vm.get("platform") == Some(&json!("openai"))
            || vm.get("family") == Some(&json!("openai"))
        {
            "openai"
        } else {
            "anthropic"
        };
        let nz = |v: Option<&Value>| v.filter(|v| truthy(Some(v))).cloned();
        calls.push(TrackerCall::RecordEvent(LifecycleEvent {
            slot_id: slot_id.clone(),
            provider: provider.into(),
            slot_code: nz(vm.get("slot_code")),
            email: nz(or(&[js::get(vm.get("claude"), "email"), vm.get("email")])),
            owner_user_id: nz(vm.get("owner_user_id")),
            event_type: "auto_close_cancelled".into(),
            reason: Some(cancel_reason.into()),
            detail: prev_stop
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_string),
            actor: opts.actor.clone().unwrap_or_else(|| {
                if opts.operator_import {
                    "operator".into()
                } else {
                    "system".into()
                }
            }),
            meta: json!({
                "death_reason": prev_stop.get("reason"),
                "detected_at": prev_stop.get("detected_at"),
                "previous_due_at": prev_stop.get("due_at"),
            }),
            idempotency_key: format!(
                "auto_close_cancelled:{slot_id}:{}:{cancel_reason}",
                js::str_or_empty(prev_stop.get("detected_at"))
            ),
        }));
    }
    calls
}

/// import-commit.mjs `importedCredentialFromOauth(oauth, existing)`: what an import hands the credential writer.
pub fn imported_credential_from_oauth(oauth: &Value, existing: &Value, now_ms: i64) -> Value {
    let mode = credential_mode_from_oauth(oauth);
    let scheme = mode::resolve_auth_scheme(
        mode,
        or(&[
            oauth.get("auth_scheme"),
            oauth.get("authScheme"),
            js::get(oauth.get("extra"), "anthropic_apikey_auth_scheme"),
            js::get(oauth.get("extra"), "auth_scheme"),
        ]),
    );
    let identity = flatten_oauth_identity(oauth);
    let ex = |k: &str| {
        js::get(existing.get("claude"), k)
            .filter(|v| truthy(Some(v)))
            .cloned()
    };
    let pick = |id: Option<String>, k: &str| {
        id.map(Value::String)
            .or_else(|| ex(k))
            .unwrap_or(Value::Null)
    };
    if mode == "apikey" {
        let api_key = js::str_or_empty(or(&[
            oauth.get("api_key"),
            oauth.get("apiKey"),
            oauth.get("access_token"),
            oauth.get("accessToken"),
        ]))
        .trim()
        .to_string();
        let base = json!("https://api.anthropic.com");
        return json!({
            "type": "apikey",
            "mode": "apikey",
            "api_key": api_key,
            "access_token": api_key,
            "refresh_token": null,
            "expires_at": null,
            "base_url": or(&[oauth.get("base_url"), oauth.get("baseUrl"), Some(&base)]),
            "email": pick(identity.email, "email"),
            "account_uuid": pick(identity.account_uuid, "account_uuid"),
            "org_uuid": pick(identity.org_uuid, "org_uuid"),
            "scopes": [],
            "auth_scheme": scheme,
        });
    }
    let expires_at = if truthy(or(&[oauth.get("expires_at"), oauth.get("expiresAt")])) {
        or(&[oauth.get("expires_at"), oauth.get("expiresAt")])
            .cloned()
            .unwrap_or(Value::Null)
    } else if truthy(oauth.get("expires_in")) {
        js::num((now_ms as f64 / 1000.0).floor() + js::to_number(oauth.get("expires_in")))
    } else {
        Value::Null
    };
    let scopes = match oauth.get("scopes") {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => Value::Array(
            js::str_or_empty(oauth.get("scope"))
                .split_whitespace()
                .map(|s| json!(s))
                .collect(),
        ),
    };
    let tier = mode::normalize_subscription_type(js::get(existing.get("claude"), "account_tier"))
        .unwrap_or("pro");
    let mut out = Map::new();
    out.insert("type".into(), json!(mode));
    out.insert("mode".into(), json!(mode));
    // `oauth.access_token || oauth.accessToken` — undefined drops the key from JSON.
    if let Some(v) = or(&[oauth.get("access_token"), oauth.get("accessToken")]) {
        out.insert("access_token".into(), v.clone());
    }
    out.insert(
        "refresh_token".into(),
        or(&[
            oauth.get("refresh_token"),
            oauth.get("refreshToken"),
            Some(&Value::Null),
        ])
        .cloned()
        .unwrap_or(Value::Null),
    );
    out.insert("expires_at".into(), expires_at);
    out.insert("email".into(), pick(identity.email, "email"));
    out.insert(
        "account_uuid".into(),
        pick(identity.account_uuid, "account_uuid"),
    );
    out.insert("org_uuid".into(), pick(identity.org_uuid, "org_uuid"));
    if let Some(t) = identity.subscription_type {
        out.insert("subscription_type".into(), json!(t));
    } else {
        out.insert("subscription_type".into(), Value::Null);
    }
    out.insert(
        "rate_limit_tier".into(),
        identity
            .rate_limit_tier
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    out.insert("account_tier".into(), json!(tier));
    out.insert("scopes".into(), scopes);
    out.insert("auth_scheme".into(), json!(scheme));
    Value::Object(out)
}

/// What `POST /vms/import` does with its body (admin/panel-routes.mjs:9926-10080, the Claude branches).
#[derive(Debug, Clone, PartialEq)]
pub enum ImportPlan {
    /// Console API key or pasted access token: the oauth object to commit (identity enrichment still runs for
    /// a pasted access token, as in Node).
    Direct(Value),
    /// Cookie import: run `session_key` through kin-oauth-auth, then apply [`finish_session_key_import`].
    SessionKey {
        session_key: String,
        inference: bool,
    },
    /// sub2api / vm2api-vm-package export document (not ported yet: oauth/sub2api-account.mjs).
    Sub2apiExport,
    /// 400 with this message.
    Reject(String),
}

fn requested_inference(requested_type: &str, body: &Value) -> bool {
    let t = requested_type.to_lowercase();
    t == "inference"
        || t == "setup-token"
        || t == "setup_token"
        || js::str_or_empty(body.get("scope")).to_lowercase() == "inference"
}

/// The pure half of the Claude import route: which credential kind the body carries and its oauth object.
/// `is_export` is `isSub2apiAccountExport` over `[body.sub2api, body.account, body]`.
pub fn plan_import(body: &Value, is_export: bool, now_ms: i64) -> ImportPlan {
    let session_key = js::str_or_empty(or(&[
        body.get("sessionKey"),
        body.get("session_key"),
        body.get("sid"),
    ]));
    let access_token = js::str_or_empty(or(&[body.get("access_token"), body.get("token")]));
    let api_key_raw = js::str_or_empty(or(&[body.get("api_key"), body.get("apiKey")]));
    let requested_type = js::str_or_empty(or(&[
        body.get("type"),
        body.get("credential_mode"),
        body.get("scope"),
    ]));
    let first = [&api_key_raw, &session_key, &access_token]
        .into_iter()
        .find(|s| !s.is_empty())
        .cloned()
        .unwrap_or_default();
    let wants_api_key = mode::looks_like_console_api_key(Some(&json!(first)))
        || requested_type.to_lowercase() == "apikey"
        || requested_type.to_lowercase() == "console";
    if !wants_api_key && session_key.is_empty() && !is_export && access_token.is_empty() {
        return ImportPlan::Reject("sessionKey or access_token required".into());
    }
    let mut oauth = if wants_api_key
        && (!api_key_raw.is_empty()
            || !session_key.is_empty()
            || !access_token.is_empty()
            || !is_export)
    {
        let api_key = first.trim().to_string();
        if !mode::looks_like_console_api_key(Some(&json!(api_key))) {
            return ImportPlan::Reject("需要 sk-ant-api03-… Console API Key".into());
        }
        let base = json!("https://api.anthropic.com");
        let mut o = json!({
            "type": "apikey",
            "mode": "apikey",
            "api_key": api_key,
            "access_token": api_key,
            "base_url": or(&[body.get("base_url"), body.get("baseUrl"), Some(&base)]),
            "source": "console-api-key",
        });
        if let Some(s) = or(&[body.get("auth_scheme"), body.get("authScheme")]) {
            o["auth_scheme"] = s.clone();
        }
        o
    } else if !session_key.is_empty() {
        return ImportPlan::SessionKey {
            session_key: session_key.trim().to_string(),
            inference: requested_inference(&requested_type, body),
        };
    } else if is_export {
        return ImportPlan::Sub2apiExport;
    } else if !access_token.is_empty() {
        let inference = requested_inference(&requested_type, body);
        let nn = |v: Option<&Value>| {
            v.filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null)
        };
        let mut o = json!({
            "access_token": access_token.trim(),
            "refresh_token": nn(body.get("refresh_token")),
            "expires_at": nn(body.get("expires_at")),
            "email": nn(body.get("email")),
            "account_uuid": nn(body.get("account_uuid")),
            "org_uuid": nn(body.get("org_uuid")),
            "scope": if truthy(body.get("scope")) { body["scope"].clone() } else if inference { json!("user:inference") } else { Value::Null },
            "source": if truthy(body.get("source")) { body["source"].clone() } else if inference { json!("claude-setup-token") } else { json!("access-token") },
        });
        let rt_blank = js::str_or_empty(body.get("refresh_token"))
            .trim()
            .is_empty();
        if crate::setup_token::looks_like_official_setup_token(&access_token)
            || (inference && rt_blank)
        {
            o["type"] = json!("official-setup-token");
            o["mode"] = json!("official-setup-token");
            o["refresh_token"] = json!("");
            o["scope"] = json!("user:inference");
            o["source"] = if truthy(body.get("source")) {
                body["source"].clone()
            } else {
                json!("claude-setup-token")
            };
            if !truthy(o.get("expires_at")) {
                o["expires_at"] = json!(now_ms + 365 * 24 * 60 * 60 * 1000);
            }
        } else if inference {
            o["type"] = json!("setup-token");
            o["mode"] = json!("setup-token");
        }
        o
    } else {
        return ImportPlan::Reject("sessionKey or access_token required".into());
    };
    if let Some(s) =
        or(&[body.get("auth_scheme"), body.get("authScheme")]).filter(|v| truthy(Some(v)))
    {
        oauth["auth_scheme"] = s.clone();
    }
    ImportPlan::Direct(oauth)
}

/// After a cookie import's `session_key` exchange (`sessionKeyToOAuth` return + the route's inference relabel).
pub fn finish_session_key_import(credential: &Value, inference: bool, body: &Value) -> Value {
    let mut out = crate::oauth_auth::session_key_result(credential, inference);
    if inference {
        out["type"] = json!("setup-token");
        out["mode"] = json!("setup-token");
        out["oauth_registration"] = json!("console");
    }
    if let Some(s) =
        or(&[body.get("auth_scheme"), body.get("authScheme")]).filter(|v| truthy(Some(v)))
    {
        out["auth_scheme"] = s.clone();
    }
    out
}

/// oauth-identity.mjs `applyOauthIdentity(cred, identity)`.
pub fn apply_oauth_identity(cred: &Value, id: &mode::OauthIdentity) -> Value {
    let mut next = cred.as_object().cloned().unwrap_or_default();
    if let Some(e) = &id.email {
        next.insert("email".into(), json!(e));
        next.insert("email_address".into(), json!(e));
    }
    let mut set = |k: &str, v: Option<String>| {
        if let Some(v) = v {
            next.insert(k.into(), json!(v));
        }
    };
    set("account_uuid", id.account_uuid.clone());
    set("org_uuid", id.org_uuid.clone());
    set(
        "subscription_type",
        id.subscription_type.map(str::to_string),
    );
    set("rate_limit_tier", id.rate_limit_tier.clone());
    set("organization_role", id.organization_role.clone());
    set(
        "subscription_created_at",
        id.subscription_created_at.clone(),
    );
    Value::Object(next)
}

/// `oauthIdentityComplete`: email, account and org all known.
pub fn oauth_identity_complete(id: &mode::OauthIdentity) -> bool {
    id.email.is_some() && id.account_uuid.is_some() && id.org_uuid.is_some()
}

/// The import route's condition for filling identity (panel-routes.mjs:10087): an OAuth access token, not a
/// Console key, and either exchanged on the controller or (exchanged in the slot) still missing the email
/// with a non-empty bound exit.
pub fn should_enrich_identity(
    oauth: &Value,
    wants_api_key: bool,
    exchanged_in_slot: bool,
    proxy_url: &str,
) -> bool {
    truthy(oauth.get("access_token"))
        && !wants_api_key
        && (!exchanged_in_slot || (!truthy(oauth.get("email")) && !proxy_url.is_empty()))
}

/// `enrichOauthIdentity(cred)` with the identity read by `kin-worker oauth profile` (through the slot's exit)
/// instead of Node's own bootstrap fetch: flatten first, ask upstream only when email / account / org is still
/// missing, and keep the credential unchanged on any failure. A Console key is never sent to the profile probe.
pub async fn enrich_oauth_identity(
    executor: &WorkerExecutor,
    target: &WorkerTarget,
    cred: &Value,
) -> Value {
    let from_cred = flatten_oauth_identity(cred);
    let next = apply_oauth_identity(cred, &from_cred);
    if oauth_identity_complete(&from_cred) {
        return next;
    }
    let access = js::str_or_empty(or(&[next.get("access_token"), next.get("accessToken")]));
    if access.is_empty() {
        return next;
    }
    let mode = credential_mode_from_oauth(&next);
    if mode == "apikey" {
        return next;
    }
    let doc = json!({
        "type": mode,
        "authScheme": mode::resolve_auth_scheme(mode, or(&[next.get("auth_scheme"), next.get("authScheme")])),
        "claudeAiOauth": { "accessToken": access },
    });
    let res = executor
        .run_profile_for_credential(target, &doc, None)
        .await;
    if res.get("ok") != Some(&json!(true)) {
        return next;
    }
    let fetched = flatten_oauth_identity(res.get("body").unwrap_or(&Value::Null));
    if fetched.email.is_none() && fetched.account_uuid.is_none() && fetched.org_uuid.is_none() {
        return next;
    }
    apply_oauth_identity(&next, &fetched)
}
