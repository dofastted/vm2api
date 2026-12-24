//! `panel.buildProbeOne` (admin/panel-api.mjs:1670-2097, Claude slots): one official usage probe of a slot and
//! everything Node does with its answer, plus `buildProbeAll` (:2098), `queryActiveUsage`
//! (oauth/active-usage-query.mjs) and `resolveUsageWindows` (protocol/user-count-tokens.mjs:607).
//!
//! The probe itself is [`crate::usage_probe::probe_account`] behind [`crate::usage_cache::UsageCache`]; every
//! side effect is a [`ProbeHost`] call in Node's order: account rows (`accountQuota`, in vm2d the data plane's
//! `QuotaBook` and its `QuotaFlusher`), slot record writes (`markUnschedulable`, `markVmRefreshError`,
//! `persistVmSubscription*`, `persistAccountTier`: the slot's record writer), slot registry / lifecycle,
//! `syncTierConcurrencyIfInherited`, the availability verdict. The usage cache is the same object for the
//! monitor, the panel and count_tokens (Node's `getUsageCache()`).
//!
//! Codex slots are gone (Rust scope); setup-token slots' Fable hop goes through the same port as the probe.

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::sync::Arc;

use crate::js::{self, truthy};
use crate::mode::{can_official_usage, normalize_mode_value};
use crate::usage_cache::{FetchMeta, Fetched, UsageCache};
use crate::usage_probe::{
    FABLE_TIER_MODELS, PASSIVE_HEADER_SOURCE, ProbeExec, UsagePorts,
    is_official_usage_rate_limited, probe_account, probe_fable_entitlement,
    probe_from_passive_headers, should_hop_official_usage, should_probe_fable, usage_error_text,
};

/// What `buildProbeOne` reads and writes outside the probe.
#[async_trait]
pub trait ProbeHost: Send + Sync {
    /// `getVm(projectRoot, id)`.
    fn vm(&self, id: &str) -> Option<Value>;
    /// `accountQuota.repo.get(id)`.
    fn account(&self, id: &str) -> Option<Value>;
    /// `accountQuota.ensure({ account_id, vm_id, email, max_concurrency, max_rpm })`.
    fn ensure_account(
        &self,
        id: &str,
        vm_id: &str,
        email: Option<&str>,
        max_concurrency: Option<&Value>,
        max_rpm: &Value,
    );
    /// `accountQuota.rebindToVm(uuid, vmId, { email })`.
    fn rebind_to_vm(&self, uuid: &str, vm_id: &str, email: Option<&str>);
    /// `accountQuota.resetGenerations(id)`.
    fn reset_generations(&self, id: &str) -> Value;
    /// `accountQuota.ingestOAuthUsage(id, result, { startedAt, resetGenerations })`.
    fn ingest_oauth_usage(&self, id: &str, result: &Value, meta: Option<&FetchMeta>);
    /// `accountQuota.ingestOAuthUsage(id, result, { startedAt, now, resetGenerations, activeCalibration,
    /// forceReconcile, onCalibration })` → the calibration summary.
    fn ingest_active(
        &self,
        id: &str,
        result: &Value,
        started_at: i64,
        reset_generations: &Value,
        active: bool,
        force: bool,
    ) -> Option<Value>;
    /// `accountQuota.setAccountTier(id, tier, { source })`.
    fn set_account_tier(&self, id: &str, tier: &str, source: &str);
    /// `accountQuota.repo.save(row)`.
    fn save_account(&self, row: &Value);
    /// `accountQuota.tiers` / `config` / `concurrency` (`resolveTierPolicy` + vm quota policy inputs).
    fn quota_config(&self) -> Value;
    /// The panel's `quotaFromAccount(acc)`.
    fn quota_from_account(&self, acc: Option<&Value>) -> Value;
    /// `inferClaudeTier(vm, quota).key`.
    fn infer_tier(&self, vm: &Value, quota: &Value) -> String;
    /// `evaluateAccount({ vm, account, ..., policy })` with `buildProbeOne`'s policy (tier + vm overrides).
    fn availability(&self, vm: &Value, account: &Value, quota: &Value, tier: &str) -> Value;
    /// `credStatusFromAvailability(availability)`.
    fn cred_status(&self, availability: &Value) -> Value;
    /// `markUnschedulable(project, id, 'organization_disabled', detail, { lifecycleTracker, deadSlotReapConfig })`.
    /// `false` = [`failure_applies`] refused `result`, read with `original`; checked under the record lock.
    async fn mark_org_disabled(
        &self,
        id: &str,
        original: &Value,
        result: &Value,
        detail: Value,
    ) -> bool;
    /// Guarded worker exchange, including credential publication on success.
    async fn force_refresh(&self, vm: &Value) -> Value;
    /// `error` is what gets recorded; the rest as in [`Self::mark_org_disabled`].
    async fn mark_refresh_error(
        &self,
        id: &str,
        original: &Value,
        result: &Value,
        error: Value,
    ) -> bool;
    /// `persistVmSubscriptionProfile(project, id, profile)` → saved.
    async fn persist_subscription_profile(
        &self,
        id: &str,
        profile: &Value,
        verified_usage: bool,
    ) -> Option<Value>;
    /// `persistVmSubscription(project, id, profile, { accountUuid, orgUuid })` → the updated record.
    async fn persist_subscription(
        &self,
        id: &str,
        profile: &Value,
        account_uuid: Option<&str>,
        org_uuid: Option<&str>,
    ) -> Option<Value>;
    /// `persistAccountTier(project, id, tier, { source })`.
    async fn persist_account_tier(&self, id: &str, tier: &str, source: &str);
    /// `slotRegistry.syncSlotMetadata({ rawId, provider: 'anthropic', email })`.
    fn sync_slot_metadata(&self, id: &str, email: &str);
    /// `lifecycleTracker.getSlotLifecycleSummary(id)`.
    fn lifecycle_summary(&self, id: &str) -> Option<Value>;
    /// `lifecycleTracker.onCredentialLoaded({ slotId, provider, credentialKey, authMethod, externalAccountId, email })`.
    fn lifecycle_loaded(
        &self,
        id: &str,
        credential_key: &Value,
        auth_method: &Value,
        external: Option<&str>,
        email: &str,
    );
    /// `syncTierConcurrencyIfInherited({ vm, vmId, tier, routingConfig, accountQuota, applyVmConcurrency, applyVmRpm })`.
    fn sync_tier_concurrency(&self, vm: &Value, id: &str, tier: &str) -> bool;
    /// `readWorkerCredentialFile(homeDir)` (credential rotation check around a fatal probe).
    fn worker_credential(&self, id: &str) -> Option<Value>;
    /// `guardUsageTier(tier, rateLimitTier)`.
    fn guard_usage_tier(&self, tier: &str, rate_limit_tier: Option<&str>) -> String;
    /// `isOrganizationDisabledUsageResult(result)`.
    fn org_disabled(&self, result: &Value) -> bool;
    /// `ProbeExec` for the slot.
    fn exec(&self, vm: &Value) -> ProbeExec;
    /// `Date.now()`.
    fn now_ms(&self) -> i64;
    /// `isCodexVm(vm)` (vm/vm-kind.mjs `normalizeVmKind(vm).kind === 'codex'`).
    fn is_codex_vm(&self, vm: &Value) -> bool;
    /// `queryOpenaiQuota({ projectRoot, vmId, rotate: true, policy, userAgent })` → `{ ok: true, quota,
    /// windows, credits, reset_credits, fetched_at, ... }` or `{ ok: false, status, error, message }`.
    async fn query_openai_quota(&self, id: &str) -> Value;
    /// `accountQuota.recordLastProbe(id, { ok, source, at, error?, status? })`.
    fn record_last_probe(&self, id: &str, probe: &Value);
}

/// `buildProbeOne`'s Codex branch (panel-api.mjs:1739-1785): the GPT slot's quota comes from the
/// ChatGPT `wham/usage` hop, the outcome lands on the account row's `last_probe` either way, and a
/// failure answers `gptQuotaFail(result)`.
async fn build_codex_probe_one(host: &dyn ProbeHost, id: &str) -> Value {
    let result = host.query_openai_quota(id).await;
    let ok = truthy(result.get("ok"));
    let at = js::or(&[result.get("fetched_at")])
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!(js::iso_from_ms(host.now_ms())));
    let mut probe = json!({ "ok": ok, "source": "vm-oauth-usage", "at": at });
    if !ok {
        probe["error"] = js::or(&[result.get("message"), result.get("error")])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!("GPT quota probe failed"));
        probe["status"] = result
            .get("status")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null);
    }
    host.record_last_probe(id, &probe);
    if !ok {
        return gpt_quota_fail(&result);
    }
    let q = result.get("quota");
    let qv = |k: &str| js::get(q, k).cloned().unwrap_or(Value::Null);
    let q_or_null = |k: &str| {
        js::get(q, k)
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let or_null = |k: &str| {
        result
            .get(k)
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    json!({
        "ok": true,
        "data": {
            "vm_id": id,
            "account_uuid": null,
            "source": "openai-wham-usage",
            "via": "socks5",
            "five_hour": {
                "utilization": qv("utilization_5h"),
                "resets_at": q_or_null("reset_5h"),
                "status": q_or_null("status_5h"),
            },
            "seven_day": {
                "utilization": qv("utilization_7d"),
                "resets_at": q_or_null("reset_7d"),
                "status": q_or_null("status_7d"),
            },
            "quota": result.get("quota").cloned().unwrap_or(Value::Null),
            "reset_credits": or_null("reset_credits"),
            "credits": or_null("credits"),
            "windows": result.get("windows").filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| json!([])),
            "probed_at": at,
            "ok": true,
        }
    })
}

/// `gptQuotaFail(result)` (panel-api.mjs:1500).
fn gpt_quota_fail(result: &Value) -> Value {
    let st = js::to_number(result.get("status"));
    let status = if st.is_finite() && st > 0.0 {
        st as u16
    } else {
        400
    };
    let ty = if status == 404 {
        "not_found_error"
    } else if status >= 500 || status == 429 {
        "upstream_error"
    } else {
        "invalid_request_error"
    };
    let code = s(result.get("error")).unwrap_or_else(|| "openai_quota_failed".into());
    let message = s(result.get("message")).unwrap_or_else(|| "GPT 额度查询失败".into());
    fail(status, ty, &code, &message)
}

/// `fail(makeError({ type, code, message, status }))`.
fn fail(status: u16, ty: &str, code: &str, message: &str) -> Value {
    json!({ "status": status, "body": { "ok": false, "error": { "type": ty, "code": code, "message": message } } })
}

fn s(v: Option<&Value>) -> Option<String> {
    v.filter(|x| truthy(Some(x)))
        .map(|x| js::to_string(Some(x)))
}

fn credential_mode_of_vm(vm: &Value) -> &'static str {
    normalize_mode_value(
        js::or(&[
            vm.get("credential_mode"),
            js::get(vm.get("claude"), "mode"),
            vm.get("claude_mode"),
        ])
        .filter(|v| truthy(Some(v))),
    )
}

fn is_setup_token_mode(m: &str) -> bool {
    crate::mode::is_setup_token_mode(m)
}

/// `vmHasClaudeCredential(vm)` = `hasCredentialPresence(vm.claude)`.
fn has_claude_credential(vm: &Value) -> bool {
    crate::monitor::has_credential_presence(vm.get("claude"))
}

/// `current` is still the slot and account `result` was read for with `original`. An identity field
/// that was empty may have been filled in meanwhile; a known one may not change.
fn same_probe_record(current: &Value, original: &Value, result: &Value) -> bool {
    current["created_at"] == original["created_at"]
        && ["account_uuid", "org_uuid"].iter().all(|key| {
            let stored = &current["claude"][*key];
            let before = &original["claude"][*key];
            let reported = &result["subscription_profile"][*key];
            if truthy(Some(stored)) && truthy(Some(reported)) && stored != reported {
                return false;
            }
            stored == before
                || !truthy(Some(before))
                    && (stored == reported || same_credential(current, original))
        })
}

fn same_credential(current: &Value, original: &Value) -> bool {
    ["refreshed_at", "_token_version"]
        .iter()
        .all(|key| current["claude"][*key] == original["claude"][*key])
}

/// Whether a failure read with `original` may be written to `current`: same slot, account and credential.
pub fn failure_applies(current: &Value, original: &Value, result: &Value) -> bool {
    same_probe_record(current, original, result) && same_credential(current, original)
}

/// The account id `result` belongs to now, `None` when the slot was bound to something else.
fn settled_account(
    host: &dyn ProbeHost,
    id: &str,
    original: &Value,
    result: &Value,
    account_id: &str,
) -> Option<String> {
    let current = host.vm(id)?;
    if host.is_codex_vm(&current) || !same_probe_record(&current, original, result) {
        return None;
    }
    Some(s(js::get(current.get("claude"), "account_uuid")).unwrap_or_else(|| account_id.to_owned()))
}

async fn mark_org_disabled(
    host: &dyn ProbeHost,
    id: &str,
    original: &Value,
    result: &Value,
    account_id: &str,
) -> bool {
    let msg = js::or(&[
        js::get(result.get("usage_error"), "message"),
        result.get("usage_error"),
        result.get("error"),
    ])
    .filter(|v| truthy(Some(v)))
    .map(|v| js::to_string(Some(v)))
    .unwrap_or_default();
    let st = js::to_number(
        js::or(&[result.get("usage_status"), result.get("status")]).filter(|v| truthy(Some(v))),
    );
    host.mark_org_disabled(
        id,
        original,
        result,
        json!({
            "status": if st.is_finite() && st != 0.0 { js::num(st) } else { Value::Null },
            "message": js::slice_utf16(&msg, 500),
            "account_id": account_id,
            "at": js::iso_from_ms(host.now_ms()),
        }),
    )
    .await
}

/// Replaces the plan `result` reports with the one the slot record accepted.
pub fn adopt_verified_plan(host: &dyn ProbeHost, id: &str, result: &mut Value) {
    let Some(current) = host.vm(id) else {
        return;
    };
    let Some(plan) = crate::probe_host::verified_plan(&current) else {
        return;
    };
    result["account_tier"] = json!(plan);
    result["account_tier_source"] = json!("profile");
    if truthy(result.get("subscription_type")) {
        result["subscription_type"] = json!(plan);
        result["rate_limit_tier"] =
            current["claude"]["subscription_profile"]["rate_limit_tier"].clone();
    }
}

/// Writes a profile plan to the slot record, then to the quota row unless the record holds another one.
pub async fn apply_profile_tier(
    host: &dyn ProbeHost,
    id: &str,
    account_id: &str,
    tier: &str,
) -> bool {
    host.persist_account_tier(id, tier, "profile").await;
    let accepted = host
        .vm(id)
        .and_then(|vm| crate::probe_host::verified_plan(&vm))
        .is_none_or(|plan| plan == tier);
    if accepted {
        host.set_account_tier(account_id, tier, "profile");
    }
    accepted
}

async fn persist_probe_profile(
    host: &dyn ProbeHost,
    vm: &Value,
    id: &str,
    result: &Value,
    started: i64,
) -> Option<Value> {
    let profile = result
        .get("subscription_profile")
        .filter(|value| value.is_object())?;
    let observed = profile["observed_at"].as_i64()?;
    if observed > host.now_ms() {
        return None;
    }
    let verified_usage = observed >= started
        && result["source"] == "official-cc-usage"
        && result["ok"] == true
        && result["usage_status"].as_f64() == Some(200.0)
        && result["limits_present"] == true
        && !is_official_usage_rate_limited(result)
        && !truthy(result.get("usage_scope_missing"))
        && ["account_uuid", "org_uuid"]
            .iter()
            .all(|key| profile[*key] == vm["claude"][*key]);
    host.persist_subscription_profile(id, profile, verified_usage)
        .await
}

/// Access rejection can race credential rotation, even when the message says revoked.
fn usage_credential_failure(r: &Value) -> bool {
    if r.get("ok") == Some(&Value::Bool(true)) || truthy(r.get("usage_scope_missing")) {
        return false;
    }
    let st = js::or(&[r.get("usage_status"), r.get("status")]);
    let st = if truthy(st) { js::to_number(st) } else { 0.0 };
    let text = js::str_or_empty(js::or(&[
        r.get("usage_error"),
        r.get("error"),
        js::get(r.get("fable"), "error"),
    ]))
    .to_lowercase();
    st == 401.0
        || [
            "oauth_revoked",
            "token has been revoked",
            "token_revoked",
            "invalidated oauth token",
            "invalid_grant",
            "oauth_invalid_grant",
            "refresh token not found",
        ]
        .iter()
        .any(|p| text.contains(p))
}

struct CredSnap {
    access: String,
    refresh: String,
    version: Value,
    expires: Value,
    vm_refreshed: Value,
    vm_version: Value,
    vm_expires: Value,
    lifecycle_refreshed: Value,
}

fn snapshot_cred(host: &dyn ProbeHost, id: &str, vm: &Value) -> CredSnap {
    let cred = host.worker_credential(id);
    let c = cred.as_ref();
    let claude = vm.get("claude");
    let nz = |v: Option<&Value>| v.filter(|x| !x.is_null()).cloned().unwrap_or(Value::Null);
    CredSnap {
        access: js::str_or_empty(js::get(c, "access_token")),
        refresh: js::str_or_empty(js::get(c, "refresh_token")),
        version: nz(js::get(c, "_token_version")),
        // did_rotate compares JSON values. Stringifying numeric timestamps fakes a rotation.
        expires: nz(js::get(c, "expires_at")),
        vm_refreshed: s(js::get(claude, "refreshed_at"))
            .map(Value::String)
            .unwrap_or(Value::Null),
        vm_version: nz(js::get(claude, "_token_version")),
        vm_expires: nz(js::get(claude, "expires_at")),
        lifecycle_refreshed: host
            .lifecycle_summary(id)
            .and_then(|l| s(l.get("last_refreshed_at")))
            .map(Value::String)
            .unwrap_or(Value::Null),
    }
}

/// `didProbeCredentialRotate(before, { exec, projectRoot, id, lifecycleTracker })`.
fn did_rotate(host: &dyn ProbeHost, id: &str, b: &CredSnap) -> bool {
    if let Some(after) = host.worker_credential(id) {
        let a = |k: &str| js::str_or_empty(after.get(k));
        if !b.access.is_empty() && !a("access_token").is_empty() && a("access_token") != b.access {
            return true;
        }
        if !b.refresh.is_empty()
            && !a("refresh_token").is_empty()
            && a("refresh_token") != b.refresh
        {
            return true;
        }
        let av = after.get("_token_version").filter(|v| !v.is_null());
        if !b.version.is_null() && av.is_some_and(|v| *v != b.version) {
            return true;
        }
        if truthy(Some(&b.expires))
            && truthy(after.get("expires_at"))
            && after.get("expires_at") != Some(&b.expires)
        {
            return true;
        }
    }
    if let Some(after_vm) = host.vm(id) {
        let c = after_vm.get("claude").filter(|c| truthy(Some(c)));
        if let Some(c) = c {
            if truthy(c.get("refreshed_at")) && c.get("refreshed_at") != Some(&b.vm_refreshed) {
                return true;
            }
            let v = c.get("_token_version").filter(|v| !v.is_null());
            if !b.vm_version.is_null() && v.is_some_and(|v| *v != b.vm_version) {
                return true;
            }
            if truthy(Some(&b.vm_expires))
                && truthy(c.get("expires_at"))
                && c.get("expires_at") != Some(&b.vm_expires)
            {
                return true;
            }
        }
    }
    if let Some(l) = host
        .lifecycle_summary(id)
        .and_then(|l| s(l.get("last_refreshed_at")))
    {
        if Value::String(l) != b.lifecycle_refreshed {
            return true;
        }
    }
    false
}

/// `applyFableProbeResult(accountQuota, accountId, found)`.
fn apply_fable_probe_result(host: &dyn ProbeHost, id: &str, found: &Value) {
    let tier = js::str_or_empty(found.get("tier"));
    if tier != "pro" && tier != "max" {
        return;
    }
    let Some(mut saved) = host.account(id) else {
        return;
    };
    let Some(fb) = found.get("fable").filter(|f| truthy(Some(f))) else {
        return;
    };
    let prev = js::get(saved.get("unified"), "fable")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(json!({}));
    let mut f = prev.as_object().cloned().unwrap_or_default();
    f.insert(
        "ok".into(),
        json!(prev.get("ok") == Some(&Value::Bool(true))),
    );
    f.insert(
        "plan_denied".into(),
        json!(prev.get("plan_denied") == Some(&Value::Bool(true))),
    );
    f.insert(
        "limited".into(),
        json!(truthy(fb.get("limited")) && tier != "max"),
    );
    f.insert("banned".into(), json!(false));
    f.insert(
        "status".into(),
        if truthy(fb.get("status")) {
            fb["status"].clone()
        } else {
            json!(0)
        },
    );
    f.insert(
        "model".into(),
        js::or(&[fb.get("model"), prev.get("model")])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    f.insert(
        "error".into(),
        js::or(&[fb.get("error"), prev.get("error")])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    let nn = |v: Option<&Value>| v.filter(|x| !x.is_null()).cloned();
    f.insert(
        "utilization".into(),
        nn(fb.get("utilization"))
            .or_else(|| nn(prev.get("utilization")))
            .unwrap_or(Value::Null),
    );
    f.insert(
        "reset".into(),
        js::or(&[fb.get("reset_at"), prev.get("reset")])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    f.insert("probed_at".into(), json!(js::iso_from_ms(host.now_ms())));
    if !saved.get("unified").is_some_and(Value::is_object) {
        saved["unified"] = json!({});
    }
    saved["unified"]["fable"] = Value::Object(f);
    host.save_account(&saved);
}

/// `panel.buildProbeOne({ id, force, hop })` → `{ ok: true, data }` or `{ status, body }`.
#[allow(clippy::too_many_lines)]
pub async fn build_probe_one(
    host: &dyn ProbeHost,
    ports: &dyn UsagePorts,
    cache: &UsageCache,
    id: &str,
    force: bool,
    hop: bool,
) -> Value {
    let Some(vm) = host.vm(id) else {
        return fail(
            404,
            "not_found_error",
            "vm_not_found",
            &format!("VM '{id}' not found"),
        );
    };
    if host.is_codex_vm(&vm) {
        return build_codex_probe_one(host, id).await;
    }
    if !has_claude_credential(&vm) {
        return fail(
            400,
            "invalid_request_error",
            "no_oauth_token",
            "VM has no OAuth access token",
        );
    }
    let mode = credential_mode_of_vm(&vm);
    let hop = hop && can_official_usage(mode);
    let exec = host.exec(&vm);
    let claude = vm.get("claude");
    let account_id = s(js::get(claude, "account_uuid")).unwrap_or_else(|| id.to_owned());
    if let Some(uuid) = s(js::get(claude, "account_uuid")) {
        host.rebind_to_vm(&uuid, id, s(js::get(claude, "email")).as_deref());
    }
    let email = s(vm.get("email"))
        .or_else(|| s(js::get(vm.get("codex"), "email")))
        .or_else(|| s(js::get(claude, "email")));
    let pol = vm.get("policy");
    host.ensure_account(
        &account_id,
        id,
        email.as_deref(),
        js::get(pol, "maxConcurrency"),
        js::get(pol, "maxRpm")
            .filter(|v| !v.is_null())
            .unwrap_or(&json!(0)),
    );
    let acc = host.account(&account_id);
    let q = host.quota_from_account(acc.as_ref());
    let unified = js::get(acc.as_ref(), "unified");
    let stored_tier = js::or(&[
        js::get(claude, "account_tier"),
        js::get(unified, "account_tier"),
        q.get("account_tier"),
    ])
    .filter(|v| truthy(Some(v)))
    .cloned();
    let fable_in = js::or(&[q.get("fable"), js::get(unified, "fable")])
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(json!({}));
    let mut quota_view = unified
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Value::Object(qm) = &q {
        for (k, v) in qm {
            quota_view.insert(k.clone(), v.clone());
        }
    }
    let started = host.now_ms();
    let now = started as f64;
    let include_fable = should_probe_fable(
        &fable_in,
        &Value::Object(quota_view),
        stored_tier.as_ref(),
        now,
    );
    if force {
        cache.clear(Some(&account_id));
    }
    let skip_hop = !should_hop_official_usage(unified, now, hop, force);
    let header_probe = if skip_hop {
        let u = unified.cloned().unwrap_or(json!({}));
        probe_from_passive_headers(Some(&u), &js::iso_from_ms(host.now_ms()))
    } else {
        Value::Null
    };
    let run_probe = |forced: bool, exec: ProbeExec| {
        let acct = account_id.clone();
        async move {
            cache
                .load(
                    &acct,
                    || async {
                        let started_at = host.now_ms();
                        let gens = host.reset_generations(&acct);
                        let probed = probe_account(ports, &exec, include_fable, None, None).await;
                        Fetched {
                            result: probed,
                            meta: Some(FetchMeta {
                                started_at: Some(started_at),
                                reset_generations: Some(gens),
                            }),
                        }
                    },
                    forced,
                    false,
                )
                .await
        }
    };
    let pre = (!skip_hop).then(|| snapshot_cred(host, id, &vm));
    let mut fetched = if skip_hop {
        let mut r = json!({
            "ok": false,
            "error": "暂无请求响应头用量，请先完成一次请求后再检查",
            "source": PASSIVE_HEADER_SOURCE,
            "via": "passive-headers",
            "probed_at": js::iso_from_ms(host.now_ms()),
        });
        if let Value::Object(h) = &header_probe {
            for (k, v) in h {
                r[k] = v.clone();
            }
            r["error"] = Value::Null;
        }
        Fetched {
            result: r,
            meta: None,
        }
    } else {
        run_probe(force, exec.clone()).await
    };
    // The record whose credential produced `fetched`.
    let mut read_with = vm.clone();
    let reprobe = |fresh_vm: &Value| {
        cache.clear(Some(&account_id));
        run_probe(true, host.exec(fresh_vm))
    };
    // A cached or joined failure can belong to the credential this one replaced.
    let replaced = fetched
        .meta
        .as_ref()
        .and_then(|meta| meta.started_at)
        .zip(s(js::get(claude, "refreshed_at")).and_then(|at| js::date_parse(&at)))
        .is_some_and(|(read, refreshed)| read < refreshed);
    if !skip_hop
        && (replaced && host.org_disabled(&fetched.result)
            || usage_credential_failure(&fetched.result)
                && (replaced || pre.as_ref().is_some_and(|b| did_rotate(host, id, b))))
    {
        read_with = host.vm(id).unwrap_or_else(|| vm.clone());
        fetched = reprobe(&read_with).await;
    }
    let mut refreshable = false;
    let mut grant_rejected = false;
    if !skip_hop && usage_credential_failure(&fetched.result) && !host.org_disabled(&fetched.result)
    {
        let current = host.vm(id).unwrap_or_else(|| vm.clone());
        let before = snapshot_cred(host, id, &current);
        refreshable = !before.refresh.is_empty()
            || crate::monitor::has_refresh_presence(current.get("claude"))
            || truthy(current.get("has_refresh"));
        if refreshable {
            let refresh = host.force_refresh(&current).await;
            let ok = truthy(refresh.get("ok"));
            if ok || did_rotate(host, id, &before) {
                read_with = host.vm(id).unwrap_or_else(|| vm.clone());
                fetched = reprobe(&read_with).await;
            } else {
                read_with = current;
                grant_rejected = crate::revocation::classify_credential_refresh(&refresh)
                    == "fatal"
                    && matches!(
                        crate::revocation::refresh_error_code_of(&refresh).as_str(),
                        "invalid_grant" | "invalid_refresh_token" | "oauth_revoked"
                    );
            }
            // The panel also reads last_probe and Fable text as grant evidence.
            if !grant_rejected
                && usage_credential_failure(&fetched.result)
                && !host.org_disabled(&fetched.result)
            {
                let error = if ok {
                    "Usage access token rejected after refresh"
                } else {
                    "Usage credential refresh unavailable"
                };
                fetched.result["error"] = json!(error);
                fetched.result["usage_error"] = json!(error);
                fetched.result["fable"] = Value::Null;
            }
        }
    }
    let mut result = fetched.result.clone();
    let changed = || {
        fail(
            409,
            "conflict_error",
            "account_changed",
            "账号或组织已变更，请重新探测",
        )
    };
    let account_id = if skip_hop {
        account_id
    } else {
        let Some(settled) = settled_account(host, id, &vm, &result, &account_id) else {
            return changed();
        };
        if settled != account_id {
            host.ensure_account(&settled, id, email.as_deref(), None, &json!(0));
            if let Some(meta) = &mut fetched.meta {
                meta.reset_generations = None;
            }
        }
        settled
    };
    let org_disabled = host.org_disabled(&result);
    let marked = if org_disabled {
        mark_org_disabled(host, id, &read_with, &result, &account_id).await
    } else if grant_rejected {
        host.mark_refresh_error(
            id,
            &read_with,
            &result,
            json!({
                "grant_rejected": true,
                "error": { "code": "oauth_revoked", "message": "OAuth refresh grant was rejected" }
            }),
        )
        .await
    } else if !refreshable && usage_credential_failure(&result) {
        let code = if result.get("usage_status").and_then(Value::as_f64) == Some(401.0) {
            "oauth_revoked"
        } else {
            "invalid_grant"
        };
        let message = js::or(&[result.get("usage_error"), result.get("error")])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(json!("OAuth credential was rejected"));
        let error = json!({"error": {"code":code, "message":message}});
        host.mark_refresh_error(id, &read_with, &result, error)
            .await
    } else {
        true
    };
    if !marked {
        return changed();
    }
    let saved_sub = persist_probe_profile(host, &vm, id, &result, started).await;
    adopt_verified_plan(host, id, &mut result);
    let is_profile = |r: Option<&Value>| {
        r.is_some_and(|r| {
            r.get("account_tier_source") == Some(&json!("profile"))
                && matches!(
                    r.get("account_tier").and_then(Value::as_str),
                    Some("pro" | "max")
                )
        })
    };
    let profile = [Some(&result), unified, claude, Some(&vm)]
        .into_iter()
        .find(|r| is_profile(*r))
        .flatten()
        .cloned();
    if !skip_hop {
        host.ingest_oauth_usage(&account_id, &result, fetched.meta.as_ref());
    }
    let subscription = result
        .get("subscription_profile")
        .cloned()
        .unwrap_or(Value::Null);
    let binding = truthy(js::get(Some(&subscription), "account_uuid"))
        && truthy(js::get(Some(&subscription), "org_uuid"));
    let can_persist = !binding || saved_sub.is_some();
    if (truthy(result.get("subscription_type")) && can_persist)
        || truthy(result.get("email"))
        || truthy(result.get("account_uuid"))
        || truthy(result.get("org_uuid"))
    {
        let profile_arg = if can_persist {
            result.clone()
        } else {
            json!({ "email": result.get("email"), "account_uuid": result.get("account_uuid"), "org_uuid": result.get("org_uuid") })
        };
        let updated = host
            .persist_subscription(
                id,
                &profile_arg,
                s(js::get(claude, "account_uuid")).as_deref(),
                s(js::get(claude, "org_uuid")).as_deref(),
            )
            .await;
        let uc = js::get(updated.as_ref(), "claude");
        if saved_sub.is_none()
            && truthy(js::get(uc, "account_uuid"))
            && truthy(js::get(uc, "org_uuid"))
            && !subscription.is_null()
        {
            host.persist_subscription_profile(id, &subscription, false)
                .await;
        }
        let discovered = s(js::get(uc, "email")).or_else(|| s(result.get("email")));
        let resolved = s(js::get(uc, "account_uuid"))
            .or_else(|| s(js::get(claude, "account_uuid")))
            .or_else(|| s(result.get("account_uuid")));
        if let Some(email) = discovered {
            if let Some(uuid) = &resolved {
                host.rebind_to_vm(uuid, id, Some(&email));
            }
            host.sync_slot_metadata(id, &email);
            if let Some(lc) = host.lifecycle_summary(id) {
                if js::str_or_empty(lc.get("email")) != email {
                    host.lifecycle_loaded(
                        id,
                        lc.get("credential_key").unwrap_or(&Value::Null),
                        lc.get("auth_method").unwrap_or(&Value::Null),
                        resolved.as_deref(),
                        &email,
                    );
                }
            }
        }
    }
    if is_setup_token_mode(mode)
        && (force || include_fable)
        && !truthy(result.get("usage_scope_missing"))
    {
        let found = probe_fable_entitlement(ports, &exec, 20_000, None, &FABLE_TIER_MODELS).await;
        apply_fable_probe_result(host, &account_id, &found);
    }
    let after = host.account(&account_id);
    let q_after = host.quota_from_account(after.as_ref());
    let rate_limited = is_official_usage_rate_limited(&result);
    let passive = if rate_limited {
        let u = js::get(after.as_ref(), "unified")
            .or(unified)
            .cloned()
            .unwrap_or(json!({}));
        probe_from_passive_headers(Some(&u), &js::iso_from_ms(host.now_ms()))
    } else {
        Value::Null
    };
    let qa = |k: &str| q_after.get(k).cloned().unwrap_or(Value::Null);
    let cached_window = !qa("utilization_5h").is_null()
        || truthy(q_after.get("status_5h"))
        || !qa("utilization_7d").is_null()
        || truthy(passive.get("five_hour"))
        || truthy(passive.get("seven_day"));
    let after_unified = js::get(after.as_ref(), "unified")
        .cloned()
        .unwrap_or(json!({}));
    let tier_record = profile.clone().unwrap_or_else(|| after_unified.clone());
    let rate_limit_tier = s(result.get("rate_limit_tier"))
        .or_else(|| s(js::get(claude, "rate_limit_tier")))
        .or_else(|| s(vm.get("rate_limit_tier")));
    let infer_vm = json!({
        "has_token": true,
        "account_tier": s(tier_record.get("account_tier")),
        "account_tier_source": s(tier_record.get("account_tier_source")),
        "rate_limit_tier": rate_limit_tier,
        "fable": qa("fable"),
        "utilization_7d_oi": qa("utilization_7d_oi"),
        "reset_7d_oi": qa("reset_7d_oi"),
        "status_7d_oi": qa("status_7d_oi"),
        "usage_has_fable": match q_after.get("usage_has_fable") { Some(v) if !v.is_null() => v.clone(), _ => result.get("usage_has_fable").cloned().unwrap_or(Value::Null) },
    });
    let inferred = host.infer_tier(&infer_vm, &q_after);
    let complete = result.get("ok") == Some(&Value::Bool(true))
        && result.get("limits_present") == Some(&Value::Bool(true));
    let result_tier = js::str_or_empty(result.get("account_tier"));
    let tier = if let Some(p) = &profile {
        js::str_or_empty(p.get("account_tier"))
    } else if complete && (result_tier == "pro" || result_tier == "max") {
        host.guard_usage_tier(&result_tier, rate_limit_tier.as_deref())
    } else {
        inferred.clone()
    };
    let mut persisted: Option<String> = None;
    if let Some(p) = &profile {
        let t = js::str_or_empty(p.get("account_tier"));
        if can_persist && apply_profile_tier(host, id, &account_id, &t).await {
            persisted = Some(t);
        }
    } else if complete && (result_tier == "pro" || result_tier == "max") {
        let t = host.guard_usage_tier(&result_tier, rate_limit_tier.as_deref());
        host.set_account_tier(&account_id, &t, "usage");
        host.persist_account_tier(id, &t, "usage").await;
        persisted = Some(t);
    } else if complete
        && (result.get("usage_has_fable").is_some_and(|v| !v.is_null())
            || truthy(result.get("seven_day_oi")))
        && (tier == "pro" || tier == "max")
    {
        host.set_account_tier(&account_id, &tier, "usage");
        host.persist_account_tier(id, &tier, "usage").await;
        persisted = Some(tier.clone());
    }
    let mut synced = false;
    if let Some(t) = &persisted {
        let cur = host.vm(id).unwrap_or_else(|| vm.clone());
        synced = host.sync_tier_concurrency(&cur, id, t);
    }
    let vm_view = if refreshable || org_disabled || synced || saved_sub.is_some() {
        host.vm(id).unwrap_or_else(|| vm.clone())
    } else {
        vm.clone()
    };
    let availability = host.availability(
        &vm_view,
        after.as_ref().unwrap_or(&json!({})),
        &q_after,
        &tier,
    );
    let ok = truthy(result.get("ok")) || truthy(Some(&passive)) || (rate_limited && cached_window);
    let pick = |k: &str| -> Value {
        if truthy(result.get(k)) {
            return result[k].clone();
        }
        if truthy(passive.get(k)) {
            return passive[k].clone();
        }
        Value::Null
    };
    let window_fallback = |k: &str, u: &str, r: &str, st: &str| -> Value {
        let v = pick(k);
        if !v.is_null() {
            return v;
        }
        if rate_limited && !qa(u).is_null() {
            return json!({
                "utilization": qa(u),
                "resets_at": if truthy(q_after.get(r)) { qa(r) } else { Value::Null },
                "status": if truthy(q_after.get(st)) { qa(st) } else { Value::Null },
            });
        }
        Value::Null
    };
    let or_null = |v: Option<&Value>| {
        v.filter(|x| truthy(Some(x)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let error = if ok {
        Value::Null
    } else if rate_limited {
        json!("官方 /usage 限流，请稍后再试")
    } else {
        let t = usage_error_text(&json!({
            "error": js::or(&[result.get("error"), result.get("usage_error")]).cloned().unwrap_or(Value::Null),
        }));
        if t.is_empty() { Value::Null } else { json!(t) }
    };
    let fable = if truthy(result.get("usage_scope_missing")) {
        or_null(q.get("fable"))
    } else {
        js::or(&[
            after_unified.get("fable"),
            result.get("fable"),
            q.get("fable"),
        ])
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null)
    };
    let data = json!({
        "vm_id": id,
        "subscription_type": js::or(&[result.get("subscription_type"), js::get(claude, "subscription_type")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
        "rate_limit_tier": if truthy(result.get("subscription_type")) { result.get("rate_limit_tier").cloned().unwrap_or(Value::Null) } else { or_null(js::get(claude, "rate_limit_tier")) },
        "subscription_error": or_null(result.get("subscription_error")),
        "account_uuid": or_null(js::get(claude, "account_uuid")),
        "source": js::or(&[passive.get("source"), result.get("source")]).filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| result.get("source").cloned().unwrap_or(Value::Null)),
        "via": js::or(&[passive.get("via"), result.get("via")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
        "five_hour": window_fallback("five_hour", "utilization_5h", "reset_5h", "status_5h"),
        "seven_day": window_fallback("seven_day", "utilization_7d", "reset_7d", "status_7d"),
        "seven_day_sonnet": or_null(result.get("seven_day_sonnet")),
        "seven_day_oi": or_null(result.get("seven_day_oi")),
        "extra_usage": or_null(result.get("extra_usage")),
        "interpretations": or_null(result.get("interpretations")),
        "quota": {
            "utilization_5h": qa("utilization_5h"),
            "utilization_7d": qa("utilization_7d"),
            "utilization_7d_oi": qa("utilization_7d_oi"),
            "status_5h": qa("status_5h"),
            "status_7d": qa("status_7d"),
            "status_7d_oi": qa("status_7d_oi"),
            "reset_5h": qa("reset_5h"),
            "reset_7d": qa("reset_7d"),
            "reset_7d_oi": qa("reset_7d_oi"),
            "account_tier": tier,
            "usage_has_fable": qa("usage_has_fable"),
        },
        "availability": availability,
        "cred_status": host.cred_status(&availability),
        "fable": fable,
        "fable_probed": include_fable && !skip_hop && !truthy(result.get("usage_scope_missing")),
        "account_tier": tier,
        "probed_at": result.get("probed_at").cloned().unwrap_or(Value::Null),
        "ok": ok,
        "rate_limited": rate_limited,
        "error": error,
        "usage_scope_missing": result.get("usage_scope_missing") == Some(&Value::Bool(true)),
        "credential_scope_required": or_null(result.get("credential_scope_required")),
    });
    save_probe_check(host, &account_id, &data);
    json!({ "ok": true, "data": data })
}

fn save_probe_check(host: &dyn ProbeHost, account_id: &str, data: &Value) {
    if let Some(mut checked) = host.account(account_id) {
        if let Some(previous) = checked
            .pointer("/unified/last_probe_check/at")
            .and_then(Value::as_str)
            .and_then(js::date_parse)
            && data["probed_at"]
                .as_str()
                .and_then(js::date_parse)
                .is_none_or(|at| at < previous)
        {
            return;
        }
        if !checked.get("unified").is_some_and(Value::is_object) {
            checked["unified"] = json!({});
        }
        let data_at = if data["via"] == json!("passive-headers") {
            js::get(js::get(checked.get("unified"), "headers"), "sampled_at")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null)
        } else {
            data["probed_at"].clone()
        };
        checked["unified"]["last_probe_check"] = json!({
            "at": data["probed_at"],
            "ok": data["ok"],
            "source": data["source"],
            "via": data["via"],
            "error": data["error"],
            "data_at": data_at,
        });
        host.save_account(&checked);
    }
}

/// `buildProbeAll({ hop, force })`: one `buildProbeOne` per slot in list order.
pub async fn build_probe_all(
    host: &dyn ProbeHost,
    ports: &dyn UsagePorts,
    cache: &UsageCache,
    ids: &[String],
    hop: bool,
    force: bool,
) -> Value {
    let mut items = Vec::new();
    for id in ids {
        let one = build_probe_one(host, ports, cache, id, force, hop).await;
        if one.get("ok") == Some(&Value::Bool(false)) || truthy(one.get("status")) {
            let err = one
                .get("body")
                .and_then(|b| b.get("error"))
                .cloned()
                .unwrap_or(one.clone());
            let msg = js::or(&[err.get("message"), err.get("code")])
                .filter(|v| truthy(Some(v)))
                .map(|v| js::to_string(Some(v)))
                .unwrap_or_else(|| "probe_failed".into());
            items.push(json!({ "vm_id": id, "ok": false, "error": msg }));
        } else {
            items.push(one["data"].clone());
        }
    }
    json!({ "ok": true, "data": { "items": items, "total": items.len() } })
}

/// `bringUpImportedVm`'s `probe` field from a `buildProbeOne` answer.
pub fn bring_up_probe_field(probed: &Value) -> Value {
    if truthy(probed.get("status")) {
        let msg = js::or(&[
            js::get(js::get(probed.get("body"), "error"), "message"),
            js::get(js::get(probed.get("body"), "error"), "code"),
        ])
        .filter(|v| truthy(Some(v)))
        .map(|v| js::to_string(Some(v)))
        .unwrap_or_else(|| "probe_failed".into());
        return json!({ "ok": false, "error": msg });
    }
    json!({
        "ok": js::get(probed.get("data"), "ok") != Some(&Value::Bool(false)),
        "source": js::get(probed.get("data"), "source").filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
    })
}

/// `createActiveUsageQuery()(...)`: the panel's explicit «限额查询» (fresh official usage, no fallback).
pub struct ActiveUsageQuery {
    flights: parking_lot::Mutex<
        std::collections::HashMap<String, tokio::sync::watch::Receiver<Option<Value>>>,
    >,
}

impl Default for ActiveUsageQuery {
    fn default() -> Self {
        Self {
            flights: parking_lot::Mutex::new(Default::default()),
        }
    }
}

fn answer(status: u16, code: &str, message: &str) -> Value {
    json!({ "status": status, "body": { "ok": false, "error": { "code": code, "message": message } } })
}

impl ActiveUsageQuery {
    /// `query({ vm, accountQuota, forceReconcile })` → `{ status, body }`.
    pub async fn query(
        self: &Arc<Self>,
        host: Arc<dyn ProbeHost>,
        ports: Arc<dyn UsagePorts>,
        cache: Arc<UsageCache>,
        project_key: &str,
        vm: Option<&Value>,
        force_reconcile: bool,
    ) -> Value {
        let Some(vm) = vm else {
            return answer(404, "vm_not_found", "槽位不存在");
        };
        if host.is_codex_vm(vm) {
            return answer(400, "unsupported_platform", "请使用 GPT 额度查询");
        }
        if !has_claude_credential(vm) {
            return answer(400, "no_oauth_token", "请先导入账号凭证");
        }
        if !can_official_usage(credential_mode_of_vm(vm)) {
            return answer(
                400,
                "usage_scope_required",
                "当前凭证不支持官方额度查询，请导入完整 OAuth",
            );
        }
        let id = js::str_or_empty(vm.get("id"));
        let account_id = s(js::get(vm.get("claude"), "account_uuid")).unwrap_or_else(|| id.clone());
        let key = format!(
            "{project_key}:{id}:{account_id}{}",
            if force_reconcile { ":force" } else { "" }
        );
        let (rx, leader) = {
            let mut f = self.flights.lock();
            match f.get(&key) {
                Some(rx) => (rx.clone(), None),
                None => {
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    f.insert(key.clone(), rx.clone());
                    (rx, Some(tx))
                }
            }
        };
        if let Some(tx) = leader {
            let guard = FlightGuard {
                owner: Arc::clone(self),
                key: key.clone(),
            };
            let vm = vm.clone();
            tokio::spawn(async move {
                // `finally { flights.delete(key) }`: the guard drops the key even when the run
                // unwinds, so one failed run never leaves every later query of the slot joined to
                // a flight that will not answer.
                let _guard = guard;
                let out = run_active(
                    &*host,
                    &*ports,
                    &cache,
                    &vm,
                    &id,
                    &account_id,
                    force_reconcile,
                )
                .await;
                drop(_guard);
                let _ = tx.send(Some(out));
            });
        }
        let mut rx = rx;
        let got = rx.wait_for(Option::is_some).await.map(|v| v.clone());
        let out = match got {
            Ok(v) => v,
            Err(_) => rx.borrow().clone(),
        };
        // The run ended without an answer (it unwound): Node's `catch` around the probe.
        out.unwrap_or_else(|| answer(502, "usage_query_failed", "官方额度查询失败，请稍后重试"))
    }
}

/// Removes an [`ActiveUsageQuery`] flight key when the run that owns it ends, however it ends.
struct FlightGuard {
    owner: Arc<ActiveUsageQuery>,
    key: String,
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        self.owner.flights.lock().remove(&self.key);
    }
}

async fn run_active(
    host: &dyn ProbeHost,
    ports: &dyn UsagePorts,
    cache: &UsageCache,
    vm: &Value,
    id: &str,
    account_id: &str,
    force: bool,
) -> Value {
    host.ensure_account(account_id, id, None, None, &json!(0));
    let account = host.account(account_id);
    let backoff = crate::usage_probe::usage_probe_backoff_remaining_ms(
        js::get(account.as_ref(), "unified"),
        host.now_ms() as f64,
    );
    if backoff > 0.0 {
        return answer(
            429,
            "usage_rate_limited",
            &format!(
                "官方额度查询限流，请约 {} 秒后重试",
                (backoff / 1000.0).ceil() as i64
            ),
        );
    }
    let exec = host.exec(vm);
    let started = host.now_ms();
    let gens = host.reset_generations(account_id);
    let mut result = crate::usage_probe::probe_vm_usage(ports, &exec, false, 30_000, None).await;
    let changed = || answer(409, "account_changed", "账号或组织已变更，请重新查询");
    let Some(settled) = settled_account(host, id, vm, &result, account_id) else {
        return changed();
    };
    let gens = if settled == account_id {
        gens
    } else {
        host.ensure_account(&settled, id, None, None, &json!(0));
        Value::Null
    };
    let account_id = settled.as_str();
    if host.org_disabled(&result) && !mark_org_disabled(host, id, vm, &result, account_id).await {
        return changed();
    }
    let saved = persist_probe_profile(host, vm, id, &result, started).await;
    adopt_verified_plan(host, id, &mut result);
    if is_official_usage_rate_limited(&result) {
        host.ingest_active(account_id, &result, started, &gens, false, false);
        return answer(429, "usage_rate_limited", "官方额度查询限流，请稍后重试");
    }
    if !truthy(result.get("ok"))
        || result.get("usage_status").and_then(Value::as_f64) != Some(200.0)
        || result.get("limits_present") != Some(&Value::Bool(true))
    {
        let msg = if truthy(result.get("usage_scope_missing")) {
            "当前凭证缺少额度查询权限，请重新导入完整 OAuth".to_owned()
        } else {
            let t = usage_error_text(&result);
            if t.is_empty() {
                "官方接口未返回完整额度数据".into()
            } else {
                t
            }
        };
        return answer(502, "usage_query_failed", &msg);
    }
    let cal = host.ingest_active(account_id, &result, started, &gens, true, force).unwrap_or_else(|| {
        json!({
            "reconciled": true, "force_reconcile": force, "reconciled_windows": [], "retained_windows": [],
            "can_force_reconcile": false, "settle_remaining_ms": 0,
        })
    });
    if saved.is_some() {
        save_probe_check(host, account_id, &result);
    }
    cache.clear(Some(account_id));
    let mut data = Map::new();
    data.insert("vm_id".into(), json!(id));
    data.insert("source".into(), json!("official-cc-usage"));
    for k in ["probed_at", "five_hour", "seven_day", "seven_day_oi"] {
        data.insert(k.into(), result.get(k).cloned().unwrap_or(Value::Null));
    }
    for k in [
        "reconciled",
        "force_reconcile",
        "reconciled_windows",
        "retained_windows",
        "can_force_reconcile",
        "settle_remaining_ms",
    ] {
        data.insert(k.into(), cal.get(k).cloned().unwrap_or(Value::Null));
    }
    json!({ "status": 200, "body": { "ok": true, "data": Value::Object(data) } })
}

/// `resolveUsageWindows({ accountQuota, accountId, vmId, exec, vm, usageCache, probe })` → `(listed, source)`.
/// `listed_of` is the panel's `listQuotaFromHeaders(unified)`; `windows_empty` its `usageWindowsEmpty`.
pub async fn resolve_usage_windows(
    host: &dyn ProbeHost,
    ports: &dyn UsagePorts,
    cache: &UsageCache,
    vm: &Value,
    account_id: &str,
    listed_of: &(dyn Fn(Option<&Value>) -> Value + Send + Sync),
    windows_empty: &(dyn Fn(&Value) -> bool + Send + Sync),
) -> (Value, String) {
    let id = js::str_or_empty(vm.get("id"));
    let acc = match host.account(account_id) {
        Some(a) => Some(a),
        None => {
            host.ensure_account(account_id, &id, None, None, &json!(0));
            host.account(account_id)
        }
    };
    let unified = js::get(acc.as_ref(), "unified")
        .cloned()
        .unwrap_or(json!({}));
    let listed = listed_of(Some(&unified));
    if !windows_empty(&listed) {
        return (listed, "extra".into());
    }
    if !should_hop_official_usage(Some(&unified), host.now_ms() as f64, true, false) {
        return (listed, "extra".into());
    }
    let exec = host.exec(vm);
    let mut fetched = cache
        .load(
            account_id,
            || async {
                let started = host.now_ms();
                let gens = host.reset_generations(account_id);
                let probed = probe_account(ports, &exec, false, None, None).await;
                Fetched {
                    result: probed,
                    meta: Some(FetchMeta {
                        started_at: Some(started),
                        reset_generations: Some(gens),
                    }),
                }
            },
            false,
            false,
        )
        .await;
    if !fetched.result.is_object() || is_official_usage_rate_limited(&fetched.result) {
        return (listed, "extra".into());
    }
    adopt_verified_plan(host, &id, &mut fetched.result);
    host.ingest_oauth_usage(account_id, &fetched.result, fetched.meta.as_ref());
    let next = host.account(account_id).or(acc);
    (
        listed_of(js::get(next.as_ref(), "unified")),
        "oauth-usage".into(),
    )
}

#[cfg(test)]
#[path = "probe_one_tests.rs"]
mod tests;
