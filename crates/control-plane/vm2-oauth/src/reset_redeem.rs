//! The Claude reset-credit query and redeem flow around the projection in [`crate::reset_credits`]:
//! oauth/claude-reset-credits.mjs `queryClaudeResetCredits` (:572), `redeemClaudeResetCredit` (:587),
//! `redeemOnce` (:651), `loadAccount` (:259), `normalizeKey` (:282), `normalizeCard` (:483),
//! `fenceBlocks` (:491), `persistCredits` / `persistedCredits` (:508/:525), the state file
//! (`data/claude-reset-state.json`: `readState` / `writeState` / `mutateState`, per-file serial), the
//! account and organization leases (90 s, in process), `fetchBlock` (:384), `fetchOrg` (:404),
//! `publicOutcome` / `storedOutcome` (:415/:428).
//!
//! "Two kinds of reset card" (fable vs full, 11-13): Node picks `next_grant_id` when no card is given and the
//! operator's card (`ref`) otherwise; both paths are kept exactly.
//!
//! Every upstream call is a [`ResetTransport`] call (`runSlotOauth(exec, op, { timeoutMs: 25000, body })`); in
//! vm2d that is the [`crate::refresh::RefreshCoordinator`] single writer (refresh-first when due). Slot record
//! writes (`claude_reset_credits`) go through [`ResetHost::persist_credits`] (the slot's record writer).

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use crate::js::{self, truthy};
use crate::mode::{is_api_key_mode, normalize_mode_value};
use crate::reset_credits::{
    CALL_TIMEOUT_MS, canonical_uuid, claim_not_sent, claim_outcome, claude_reset_card_ref,
    claude_reset_grant_kind, claude_reset_grant_redeemable, claude_reset_operation_id,
    claude_reset_org_id, parse_claude_reset_status, project_claude_reset_credits, redeem_body,
    worker_problem,
};

const LEASE_TTL_MS: i64 = 90_000;
const UNKNOWN_FENCE_MS: i64 = 24 * 60 * 60 * 1000;
const UNAVAILABLE_FENCE_MS: i64 = 15 * 60 * 1000;
const KNOWN_WINDOWS: [&str; 3] = ["five_hour", "seven_day", "seven_day_overage_included"];
const CARD_KINDS: [&str; 4] = ["session", "weekly", "fable", "full"];

/// `fail(code, message, status, extra)`.
pub fn fail(code: &str, message: &str, status: u16) -> Value {
    json!({ "ok": false, "error": code, "message": message, "status": status })
}

fn is_fail(v: &Value) -> bool {
    v.get("ok") == Some(&Value::Bool(false))
}

/// `runSlotOauth(exec, op, { timeoutMs, body })` for `reset-status` / `profile` / `reset-redeem`.
#[async_trait]
pub trait ResetTransport: Send + Sync {
    /// `Err(())` = the call threw (`{ ok:false, status:0, transportError:true, body:null }`).
    async fn call(
        &self,
        vm_id: &str,
        op: &str,
        body: Option<&Value>,
        timeout_ms: u64,
    ) -> Result<Value, ()>;
}

/// What the flow needs from the host besides the transport.
pub trait ResetHost: Send + Sync {
    /// `getVm(projectRoot, vmId)`.
    fn vm(&self, vm_id: &str) -> Option<Value>;
    /// `persistCredits(projectRoot, vmId, credits)`: `vm.claude_reset_credits = persistedCredits(view)`,
    /// `vm.updated_at = now` under the slot's record writer.
    fn persist_credits(&self, vm_id: &str, persisted: &Value);
    /// `<project>/data/claude-reset-state.json`.
    fn state_path(&self) -> PathBuf;
    /// `Date.now()`.
    fn now_ms(&self) -> i64;
    /// `crypto.randomUUID()` (lease owners).
    fn uuid(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }
}

/// `onResetConfirmed({ vmId, accountId, receiptAccountId, operationId, cleared, at, replayed })`.
pub struct ResetConfirmed {
    pub vm_id: String,
    pub account_id: String,
    pub receipt_account_id: Option<String>,
    pub operation_id: String,
    pub cleared: Vec<String>,
    pub at: Option<String>,
    pub replayed: bool,
}

/// The in-process leases (`leases`) and per-state-file serial (`fileLocks`), shared by every call.
#[derive(Default)]
pub struct ResetLocks {
    leases: Mutex<HashMap<String, (String, i64)>>,
    files: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
}

impl ResetLocks {
    fn try_acquire(&self, key: &str, owner: &str, now: i64) -> bool {
        let mut l = self.leases.lock();
        if let Some((cur, until)) = l.get(key) {
            if *until > now && cur != owner {
                return false;
            }
        }
        l.insert(key.to_owned(), (owner.to_owned(), now + LEASE_TTL_MS));
        true
    }
    fn release(&self, key: &str, owner: &str) {
        let mut l = self.leases.lock();
        if l.get(key).is_some_and(|(o, _)| o == owner) {
            l.remove(key);
        }
    }
    fn file_lock(&self, p: &Path) -> Arc<tokio::sync::Mutex<()>> {
        self.files
            .lock()
            .entry(p.to_path_buf())
            .or_default()
            .clone()
    }
}

/// The process-wide locks (Node's module-level maps).
pub static LOCKS: LazyLock<ResetLocks> = LazyLock::new(ResetLocks::default);

fn iso(ms: i64) -> String {
    let s = js::iso_from_ms(ms);
    s.strip_suffix(".000Z")
        .map(|p| format!("{p}Z"))
        .unwrap_or(s)
}

fn scope_text(vm: &Value) -> String {
    let claude = vm.get("claude");
    if let Some(Value::Array(s)) = js::get(claude, "scopes") {
        if !s.is_empty() {
            return s
                .iter()
                .map(|x| js::to_string(Some(x)))
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    js::str_or_empty(js::get(claude, "scope"))
}

pub(crate) fn is_codex_vm(vm: &Value) -> bool {
    let p = js::str_or_empty(vm.get("platform")).to_lowercase();
    let f = js::str_or_empty(vm.get("family")).to_lowercase();
    p == "openai" || f == "openai" || f == "codex"
}

/// `loadAccount(projectRoot, vmId)` → `(vm, accountId)` or the failure.
fn load_account(host: &dyn ResetHost, vm_id: &str) -> Result<(Value, String), Value> {
    let Some(vm) = host.vm(vm_id) else {
        return Err(fail("vm_not_found", "VM not found", 404));
    };
    let mode = normalize_mode_value(
        js::or(&[
            vm.get("credential_mode"),
            js::get(vm.get("claude"), "mode"),
            vm.get("claude_mode"),
        ])
        .filter(|v| truthy(Some(v))),
    );
    if is_codex_vm(&vm) || is_api_key_mode(mode) {
        return Err(fail(
            "CLAUDE_RESET_OAUTH_REQUIRED",
            "只有 Claude 完整 OAuth 槽可以兑换原生限额重置",
            400,
        ));
    }
    if !scope_text(&vm)
        .split_whitespace()
        .any(|s| s == "user:profile")
    {
        return Err(fail(
            "CLAUDE_RESET_PROFILE_SCOPE_REQUIRED",
            "当前凭证缺少 user:profile，无法查询原生限额重置",
            400,
        ));
    }
    let account = vm2_sched_helpers::claude::account_session_key_for_vm(&vm);
    Ok((vm, account))
}

/// `normalizeKey(raw)`.
pub fn normalize_key(raw: Option<&str>) -> Result<String, Value> {
    let Some(k) = raw else {
        return Err(fail(
            "IDEMPOTENCY_KEY_REQUIRED",
            "缺少 Idempotency-Key",
            400,
        ));
    };
    let t = k.trim();
    if t.is_empty() {
        return Err(fail(
            "IDEMPOTENCY_KEY_REQUIRED",
            "缺少 Idempotency-Key",
            400,
        ));
    }
    if t.encode_utf16().count() > 128 || t.chars().any(|c| (c as u32) < 33 || (c as u32) > 126) {
        return Err(fail("IDEMPOTENCY_KEY_INVALID", "Idempotency-Key 无效", 400));
    }
    Ok(t.to_owned())
}

/// `normalizeCard(raw)`.
pub fn normalize_card(raw: &Value) -> Result<String, Value> {
    match raw {
        Value::Null => Ok(String::new()),
        Value::String(s) if s.is_empty() => Ok(String::new()),
        Value::String(s)
            if s.len() == 24
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
        {
            Ok(s.clone())
        }
        _ => Err(fail("CLAUDE_RESET_CARD_INVALID", "重置卡标识无效", 400)),
    }
}

async fn call_worker(t: &dyn ResetTransport, vm_id: &str, op: &str, body: Option<&Value>) -> Value {
    t.call(vm_id, op, body, CALL_TIMEOUT_MS)
        .await
        .unwrap_or_else(
            |_| json!({ "ok": false, "status": 0, "transportError": true, "body": null }),
        )
}

/// `fetchBlock(transport, exec)` → `Ok(block)` / the failure.
async fn fetch_block(t: &dyn ResetTransport, vm_id: &str) -> Result<Option<Value>, Value> {
    let res = call_worker(t, vm_id, "reset-status", None).await;
    if let Some((code, msg, st)) = worker_problem(&res) {
        return Err(fail(code, msg, st));
    }
    let status = js::num_or_zero(res.get("status"));
    if truthy(res.get("transportError")) || status == 0.0 {
        return Err(fail(
            "CLAUDE_RESET_QUERY_FAILED",
            "限额重置状态查询失败",
            502,
        ));
    }
    if status != 200.0 {
        return Err(fail(
            "CLAUDE_RESET_QUERY_FAILED",
            &format!("限额重置状态上游 HTTP {}", js::to_string(res.get("status"))),
            502,
        ));
    }
    parse_claude_reset_status(res.get("body").unwrap_or(&Value::Null))
        .map_err(|_| fail("CLAUDE_RESET_STATUS_INVALID", "限额重置状态无效", 502))
}

/// `fetchOrg(transport, exec)`.
async fn fetch_org(t: &dyn ResetTransport, vm_id: &str) -> Result<String, Value> {
    let res = call_worker(t, vm_id, "profile", None).await;
    if let Some((code, msg, st)) = worker_problem(&res) {
        return Err(fail(code, msg, st));
    }
    if truthy(res.get("transportError")) || res.get("status").and_then(Value::as_f64) != Some(200.0)
    {
        return Err(fail(
            "CLAUDE_RESET_PROFILE_FAILED",
            "OAuth 组织信息不可用",
            502,
        ));
    }
    let org = canonical_uuid(js::get(js::get(res.get("body"), "organization"), "uuid"));
    if org.is_empty() {
        return Err(fail(
            "CLAUDE_RESET_ORGANIZATION_INVALID",
            "OAuth 组织信息无效",
            502,
        ));
    }
    Ok(org)
}

fn percent_used(v: Option<&Value>) -> Value {
    let mut out = Map::new();
    if let Some(Value::Object(m)) = v {
        for (k, raw) in m {
            if !KNOWN_WINDOWS.contains(&k.as_str()) {
                continue;
            }
            let n = js::to_number(Some(raw));
            if n.is_finite() && (0.0..=100.0).contains(&n) {
                out.insert(k.clone(), js::num(n));
            }
        }
    }
    Value::Object(out)
}

fn windows(v: Option<&Value>) -> Value {
    Value::Array(
        v.and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|x| x.as_str().is_some_and(|s| KNOWN_WINDOWS.contains(&s)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default(),
    )
}

/// `persistedCredits(view)`.
pub fn persisted_credits(view: &Value, now_iso: &str) -> Value {
    let nz = |v: Option<&Value>| {
        let n = js::to_number(v);
        js::num(if n.is_nan() || n == 0.0 { 0.0 } else { n }.max(0.0))
    };
    let credits: Vec<Value> = view
        .get("credits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|c| {
            let mut o = Map::new();
            let r = js::str_or_empty(c.get("ref"));
            if r.len() == 24
                && r.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                o.insert("ref".into(), json!(r));
            }
            let kind = c
                .get("kind")
                .and_then(Value::as_str)
                .filter(|k| CARD_KINDS.contains(k))
                .unwrap_or("full");
            o.insert("kind".into(), json!(kind));
            let state = c
                .get("state")
                .and_then(Value::as_str)
                .filter(|s| *s == "ready" || *s == "cooldown")
                .unwrap_or("unavailable");
            o.insert("state".into(), json!(state));
            o.insert(
                "gives_back_weekly".into(),
                json!(c.get("gives_back_weekly") == Some(&Value::Bool(true))),
            );
            o.insert("label".into(), json!(js::str_or_empty(c.get("label"))));
            o.insert("resets_left".into(), nz(c.get("resets_left")));
            if truthy(c.get("starts_at")) {
                o.insert("starts_at".into(), c["starts_at"].clone());
            }
            if truthy(c.get("expires_at")) {
                o.insert("expires_at".into(), c["expires_at"].clone());
            }
            o.insert("clears".into(), windows(c.get("clears")));
            o.insert("percent_used".into(), percent_used(c.get("percent_used")));
            o.insert("blocking".into(), windows(c.get("blocking")));
            o.insert(
                "use_requires_limit".into(),
                json!(c.get("use_requires_limit") == Some(&Value::Bool(true))),
            );
            o.insert(
                "redeemable".into(),
                json!(c.get("redeemable") == Some(&Value::Bool(true))),
            );
            Value::Object(o)
        })
        .collect();
    let mut out = Map::new();
    out.insert(
        "eligible".into(),
        json!(view.get("eligible") == Some(&Value::Bool(true))),
    );
    out.insert("available_count".into(), nz(view.get("available_count")));
    out.insert("held_count".into(), nz(view.get("held_count")));
    out.insert("credits".into(), Value::Array(credits));
    if truthy(view.get("cooldown_until")) {
        out.insert("cooldown_until".into(), view["cooldown_until"].clone());
    }
    if truthy(view.get("weekly_resets_at")) {
        out.insert("weekly_resets_at".into(), view["weekly_resets_at"].clone());
    }
    out.insert(
        "fetched_at".into(),
        if truthy(view.get("fetched_at")) {
            view["fetched_at"].clone()
        } else {
            json!(now_iso)
        },
    );
    Value::Object(out)
}

// ---------------------------------------------------------------------------------------------- state file

fn read_state(file: &Path) -> Option<Value> {
    match std::fs::read_to_string(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Some(json!({ "operations": {}, "fences": {} }))
        }
        Err(_) => None,
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(m)) => {
                let pick = |k: &str| match m.get(k) {
                    Some(v @ Value::Object(_)) | Some(v @ Value::Array(_)) => v.clone(),
                    _ => json!({}),
                };
                Some(json!({ "operations": pick("operations"), "fences": pick("fences") }))
            }
            Ok(_) => Some(json!({ "operations": {}, "fences": {} })),
            // JSON.parse threw: not ENOENT → the store is unreadable.
            Err(_) => None,
        },
    }
}

fn write_state(file: &Path, state: &Value) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = js::stringify_pretty(state);
    crate::credfile::atomic_write(file, format!("{text}\n").as_bytes(), 0o600)
}

/// `mutateState(projectRoot, fn)`: `fn` returns `(write, value)`.
async fn mutate_state<F>(host: &dyn ResetHost, f: F) -> Result<Value, Value>
where
    F: FnOnce(&mut Value) -> (bool, Value),
{
    let file = host.state_path();
    let lock = LOCKS.file_lock(&file);
    let _g = lock.lock().await;
    let Some(mut state) = read_state(&file) else {
        return Err(fail(
            "CLAUDE_RESET_STORE_UNAVAILABLE",
            "重置状态无法读取",
            503,
        ));
    };
    let (write, value) = f(&mut state);
    if write && write_state(&file, &state).is_err() {
        return Err(fail(
            "CLAUDE_RESET_STORE_UNAVAILABLE",
            "重置状态无法保存",
            503,
        ));
    }
    Ok(value)
}

// ---------------------------------------------------------------------------------------------- outcomes

/// `publicOutcome(outcome)`.
fn public_outcome(o: &Value) -> Value {
    let mut out = Map::new();
    out.insert(
        "outcome".into(),
        o.get("outcome").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "replayed".into(),
        json!(o.get("replayed") == Some(&Value::Bool(true))),
    );
    if let Some(k) = o
        .get("kind")
        .and_then(Value::as_str)
        .filter(|k| CARD_KINDS.contains(k))
    {
        out.insert("kind".into(), json!(k));
    }
    if truthy(o.get("reason")) {
        out.insert("reason".into(), o["reason"].clone());
    }
    if let Some(Value::Array(c)) = o.get("cleared") {
        if !c.is_empty() {
            out.insert("cleared".into(), Value::Array(c.clone()));
        }
    }
    if truthy(o.get("cooldown_until")) {
        out.insert("cooldown_until".into(), o["cooldown_until"].clone());
    }
    if truthy(o.get("credits")) {
        out.insert("claude_reset_credits".into(), o["credits"].clone());
    }
    Value::Object(out)
}

fn with_ok(v: Value) -> Value {
    let mut m = Map::new();
    m.insert("ok".into(), json!(true));
    if let Value::Object(o) = v {
        for (k, x) in o {
            m.insert(k, x);
        }
    }
    Value::Object(m)
}

/// `fenceBlocks(fence, now)`.
fn fence_blocks(fence: &Value, now: i64) -> Option<Value> {
    if fence.get("outcome").and_then(Value::as_str) != Some("unknown") {
        return None;
    }
    let unresolved = || {
        fail(
            "CLAUDE_RESET_UNRESOLVED",
            "上一次重置结果未确认，暂时不能再兑换",
            409,
        )
    };
    let Some(at) = js::date_parse(&js::str_or_empty(fence.get("at"))) else {
        return Some(unresolved());
    };
    if fence.get("reason").and_then(Value::as_str) == Some("upstream_unavailable") {
        if now < at + UNAVAILABLE_FENCE_MS {
            return Some(fail(
                "CLAUDE_RESET_UPSTREAM_UNAVAILABLE",
                "重置服务暂不可用，请稍后再试",
                409,
            ));
        }
        return None;
    }
    (now < at + UNKNOWN_FENCE_MS).then(unresolved)
}

fn pick_grant<'a>(
    block: Option<&'a Value>,
    now: i64,
    vm_id: &str,
    card: &str,
) -> Option<&'a Value> {
    let block = block?;
    let grants = block.get("grants")?.as_array()?;
    grants.iter().find(|g| {
        let chosen = if card.is_empty() {
            g.get("id").is_some() && g.get("id") == block.get("next_grant_id")
        } else {
            crate::reset_credits::held_pub(g, now)
                && claude_reset_card_ref(vm_id, &js::to_string(g.get("id"))) == card
        };
        chosen && claude_reset_grant_redeemable(block, g, now)
    })
}

// ---------------------------------------------------------------------------------------------- flows

/// `queryClaudeResetCredits({ projectRoot, vmId })`.
pub async fn query_reset_credits(
    host: &dyn ResetHost,
    t: &dyn ResetTransport,
    vm_id: &str,
) -> Value {
    if let Err(e) = load_account(host, vm_id) {
        return e;
    }
    let block = match fetch_block(t, vm_id).await {
        Ok(b) => b,
        Err(e) => return e,
    };
    let credits = project_claude_reset_credits(block.as_ref(), host.now_ms(), vm_id);
    host.persist_credits(
        vm_id,
        &persisted_credits(&credits, &js::iso_from_ms(host.now_ms())),
    );
    json!({ "ok": true, "claude_reset_credits": credits })
}

/// `redeemClaudeResetCredit({ projectRoot, vmId, idempotencyKey, card, onResetConfirmed })`.
pub async fn redeem_reset_credit(
    host: &dyn ResetHost,
    t: &dyn ResetTransport,
    vm_id: &str,
    idempotency_key: Option<&str>,
    card: &Value,
    on_confirmed: &(dyn Fn(ResetConfirmed) + Send + Sync),
) -> Value {
    let key = match normalize_key(idempotency_key) {
        Ok(k) => k,
        Err(e) => return e,
    };
    let card = match normalize_card(card) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let (_, account_id) = match load_account(host, vm_id) {
        Ok(a) => a,
        Err(e) => return e,
    };
    let operation = claude_reset_operation_id(vm_id, &key);
    let lease_key = format!("account:{vm_id}");
    let owner = host.uuid();
    if !LOCKS.try_acquire(&lease_key, &owner, host.now_ms()) {
        return fail("CLAUDE_RESET_BUSY", "已有一次重置正在进行", 409);
    }
    let out = redeem_leased(host, t, vm_id, &operation, &card, &account_id, on_confirmed).await;
    LOCKS.release(&lease_key, &owner);
    out
}

async fn redeem_leased(
    host: &dyn ResetHost,
    t: &dyn ResetTransport,
    vm_id: &str,
    operation: &str,
    card: &str,
    account_id: &str,
    on_confirmed: &(dyn Fn(ResetConfirmed) + Send + Sync),
) -> Value {
    let op = operation.to_owned();
    let existing = mutate_state(host, |state| {
        let record = state["operations"].get(&op).cloned().unwrap_or(Value::Null);
        if !record.is_object() || !truthy(record.get("outcome")) {
            return (false, Value::Null);
        }
        let mut r = record.as_object().cloned().unwrap_or_default();
        r.insert("replayed".into(), json!(true));
        let view = public_outcome(&Value::Object(r));
        let cleared = match record.get("cleared") {
            Some(Value::Array(a)) => Value::Array(a.clone()),
            _ => json!([]),
        };
        (
            false,
            json!({
                "view": view,
                "outcome": record["outcome"],
                "cleared": cleared,
                "at": record.get("at").filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
                "receipt": record.get("account_id").filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
            }),
        )
    })
    .await;
    let existing = match existing {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !existing.is_null() {
        if existing["outcome"] == json!("reset") {
            on_confirmed(ResetConfirmed {
                vm_id: vm_id.to_owned(),
                account_id: account_id.to_owned(),
                receipt_account_id: existing["receipt"].as_str().map(str::to_owned),
                operation_id: operation.to_owned(),
                cleared: str_vec(&existing["cleared"]),
                at: existing["at"].as_str().map(str::to_owned),
                replayed: true,
            });
        }
        return with_ok(existing["view"].clone());
    }
    let outcome = redeem_once(host, t, vm_id, operation, card).await;
    if is_fail(&outcome) {
        return outcome;
    }
    let recorded_at = iso(host.now_ms());
    let (acct, o2, at2) = (account_id.to_owned(), outcome.clone(), recorded_at.clone());
    let op2 = operation.to_owned();
    let saved = mutate_state(host, move |state| {
        let mut rec = Map::new();
        rec.insert(
            "outcome".into(),
            o2.get("outcome").cloned().unwrap_or(Value::Null),
        );
        rec.insert("account_id".into(), json!(acct));
        for k in ["kind", "reason", "cleared", "cooldown_until"] {
            if truthy(o2.get(k)) {
                rec.insert(k.into(), o2[k].clone());
            }
        }
        if truthy(o2.get("claude_reset_credits")) {
            rec.insert("credits".into(), o2["claude_reset_credits"].clone());
        }
        rec.insert("at".into(), json!(at2));
        if let Some(Value::Object(ops)) = state.get_mut("operations") {
            ops.insert(op2, Value::Object(rec));
        }
        (true, Value::Null)
    })
    .await;
    if let Err(e) = saved {
        return e;
    }
    if outcome["outcome"] == json!("reset") {
        on_confirmed(ResetConfirmed {
            vm_id: vm_id.to_owned(),
            account_id: account_id.to_owned(),
            receipt_account_id: Some(account_id.to_owned()),
            operation_id: operation.to_owned(),
            cleared: str_vec(outcome.get("cleared").unwrap_or(&json!([]))),
            at: Some(recorded_at),
            replayed: false,
        });
    }
    outcome
}

fn str_vec(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().map(|x| js::to_string(Some(x))).collect())
        .unwrap_or_default()
}

async fn write_fence(host: &dyn ResetHost, org_key: &str, marker: Value) -> Result<(), Value> {
    let k = org_key.to_owned();
    mutate_state(host, move |state| {
        if let Some(Value::Object(f)) = state.get_mut("fences") {
            f.insert(k, marker);
        }
        (true, Value::Null)
    })
    .await
    .map(|_| ())
}

/// Put back what `operation`'s fence replaced; a fence written by another operation stays.
async fn undo_fence(
    host: &dyn ResetHost,
    org_key: &str,
    operation: &str,
    previous: Value,
) -> Result<(), Value> {
    let (k, op) = (org_key.to_owned(), operation.to_owned());
    mutate_state(host, move |state| {
        if state["fences"][&k]["operation"] != json!(op) {
            return (false, Value::Null);
        }
        if let Some(Value::Object(f)) = state.get_mut("fences") {
            if previous.is_null() {
                f.remove(&k);
            } else {
                f.insert(k, previous);
            }
        }
        (true, Value::Null)
    })
    .await
    .map(|_| ())
}

/// `redeemOnce({ projectRoot, vmId, operation, card, exec, transport, now })`.
async fn redeem_once(
    host: &dyn ResetHost,
    t: &dyn ResetTransport,
    vm_id: &str,
    operation: &str,
    card: &str,
) -> Value {
    let org = match fetch_org(t, vm_id).await {
        Ok(o) => o,
        Err(e) => return e,
    };
    let org_key = claude_reset_org_id(&org);
    let owner = host.uuid();
    if !LOCKS.try_acquire(&org_key, &owner, host.now_ms()) {
        return fail("CLAUDE_RESET_BUSY", "已有一次重置正在进行", 409);
    }
    let out = redeem_org_leased(host, t, vm_id, operation, card, &org, &org_key).await;
    LOCKS.release(&org_key, &owner);
    out
}

#[allow(clippy::too_many_arguments)]
async fn redeem_org_leased(
    host: &dyn ResetHost,
    t: &dyn ResetTransport,
    vm_id: &str,
    operation: &str,
    card: &str,
    org: &str,
    org_key: &str,
) -> Value {
    let k = org_key.to_owned();
    let fence = match mutate_state(host, move |state| {
        (
            false,
            state["fences"].get(&k).cloned().unwrap_or(Value::Null),
        )
    })
    .await
    {
        Ok(f) => f,
        Err(e) => return e,
    };
    if truthy(Some(&fence)) && (!fence.is_object() || !truthy(fence.get("operation"))) {
        return fail(
            "CLAUDE_RESET_UNRESOLVED",
            "上一次重置结果未确认，暂时不能再兑换",
            409,
        );
    }
    if fence.get("operation").and_then(Value::as_str) == Some(operation) {
        let o = json!({
            "outcome": if truthy(fence.get("outcome")) { fence["outcome"].clone() } else { json!("unknown") },
            "reason": fence.get("reason").cloned().unwrap_or(Value::Null),
            "replayed": true,
        });
        return with_ok(public_outcome(&o));
    }
    if fence.is_object() {
        if let Some(b) = fence_blocks(&fence, host.now_ms()) {
            return b;
        }
    }
    let block = match fetch_block(t, vm_id).await {
        Ok(b) => b,
        Err(e) => return e,
    };
    let Some(grant) = pick_grant(block.as_ref(), host.now_ms(), vm_id, card).cloned() else {
        return if card.is_empty() {
            fail(
                "CLAUDE_RESET_NOT_AVAILABLE",
                "当前没有可兑换的限额重置",
                409,
            )
        } else {
            fail(
                "CLAUDE_RESET_NOT_AVAILABLE",
                "这张重置卡现在不能用，请先点限额查询刷新",
                409,
            )
        };
    };
    let kind = claude_reset_grant_kind(&grant);
    if let Err(e) = write_fence(
        host,
        org_key,
        json!({ "operation": operation, "outcome": "unknown", "reason": "claim_unconfirmed", "at": iso(host.now_ms()) }),
    )
    .await
    {
        return e;
    }
    let body = redeem_body(org, &js::to_string(grant.get("id")), operation);
    let res = call_worker(t, vm_id, "reset-redeem", Some(&body)).await;
    if let Some((code, msg, st)) = claim_not_sent(&res) {
        return match undo_fence(host, org_key, operation, fence).await {
            Ok(()) => fail(code, msg, st),
            Err(e) => e,
        };
    }
    let mut claimed = claim_outcome(&res);
    claimed["kind"] = json!(kind);
    let mut marker = Map::new();
    marker.insert("operation".into(), json!(operation));
    marker.insert("outcome".into(), claimed["outcome"].clone());
    if truthy(claimed.get("reason")) {
        marker.insert("reason".into(), claimed["reason"].clone());
    }
    marker.insert("at".into(), json!(iso(host.now_ms())));
    if write_fence(host, org_key, Value::Object(marker))
        .await
        .is_err()
    {
        return json!({ "ok": true, "outcome": "unknown", "reason": "result_persistence_failed", "replayed": false });
    }
    if claimed["outcome"] != json!("unknown") {
        if let Ok(fresh) = fetch_block(t, vm_id).await {
            let credits = project_claude_reset_credits(fresh.as_ref(), host.now_ms(), vm_id);
            host.persist_credits(
                vm_id,
                &persisted_credits(&credits, &js::iso_from_ms(host.now_ms())),
            );
            claimed["credits"] = credits;
        }
    }
    with_ok(public_outcome(&claimed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// `data/` is shared: the Gemini host's unprivileged sandbox must be able to pass through it.
    #[test]
    fn write_state_keeps_the_shared_data_dir_mode() {
        let dir = std::env::temp_dir().join(format!("vm2-reset-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = dir.join("claude-reset-state.json");

        write_state(&file, &json!({ "operations": {}, "fences": {} })).unwrap();

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let got = (mode(&dir), mode(&file));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, (0o755, 0o600));
    }
}
