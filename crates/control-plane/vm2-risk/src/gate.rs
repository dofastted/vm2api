//! The gate steps that read or write risk state, with the Node decision objects field for field.
//!
//! Ports:
//! - core/refusal-guard.mjs:1246 `matchStoredRefusal` (device ban, then exact fingerprint, then
//!   the MinHash near match) against the [`RiskIndex`].
//! - protocol/intercept-gate.mjs: `activeCooldownBlock` :449, `storedRefusalBlock` :470, the
//!   stored-refusal stage :702-717 (own JEV/regex block memories ignored), the auto-mode
//!   classifier hold :588-597, `commitProtocolBlock` :238 (hit / remember / local cooldown ladder /
//!   timed device ban, and the disposition reported to Sub2), `commitAndStamp` :417,
//!   `jevPenaltyEnabled` :107 (`KIN_JEV_PENALTY=1`; default off = a JEV or JEV hard-rule finding
//!   only blocks: no strike, no cooldown, no ban).
//! - protocol/handle-protocol.mjs: `rememberRefusal` :1284 and `coolUpstreamRefusalDevice` :1238
//!   (an upstream content refusal: remember the prompt, 30-minute device cooldown).

use crate::copy::{
    Disposition, DispositionInput, ErrorResult, RefusalMatch, gate_verdict, policy_disposition,
    refusal_guard_error, with_policy_disposition,
};
use crate::fingerprint::{
    refusal_fingerprint, refusal_preview, refusal_prompt_signature, refusal_request_signature,
};
use crate::identity::inbound_refusal_device_id;
use crate::index::{GuardLookup, cooldown_record_value, device_record_value, guard_record_value};
use crate::js::{self, Obj, get, rs, vs_opt};
use crate::policy::RefusalPolicy;
use crate::store::{RiskReads, RiskWrites};
use crate::upstream::is_upstream_refusal;
use crate::writer::RiskWriter;
use gateway_store::REFUSAL_GUARD_TTL_MS;
use gateway_store::vm2_risk_repo::js_compat::iso_from_ms;
use gateway_store::vm2_risk_repo::policy_device_cooldowns::UpstreamMarkerReceipt;
use gateway_store::vm2_risk_repo::policy_device_cooldowns::{
    CooldownRecord, ViolationInput as CooldownViolation,
};
use gateway_store::vm2_risk_repo::refusal_device_blocks::TimedBlockInput;
use gateway_store::vm2_risk_repo::refusal_guards::RememberInput;
use sha2::{Digest, Sha256};
use vm2_jscompat::json::Value;
use vm2_review::refusal::is_low_signal_request;

/// The request as the gate sees it (`inbound`, the converted `body` when it differs, lower-cased
/// `headers` object).
#[derive(Clone, Copy, Debug)]
pub struct RequestView<'a> {
    pub inbound: &'a Value,
    pub body: Option<&'a Value>,
    pub headers: Option<&'a Value>,
}

impl RequestView<'_> {
    /// `body ?? inbound`.
    pub fn body(&self) -> &Value {
        self.body.unwrap_or(self.inbound)
    }
    /// `inboundRefusalDeviceId({ inbound, body, headers })`.
    pub fn device_id(&self) -> String {
        inbound_refusal_device_id(self.inbound, self.body, self.headers)
    }
}

/// `process.env.KIN_JEV_PENALTY === '1'`.
pub fn jev_penalty_enabled() -> bool {
    std::env::var("KIN_JEV_PENALTY").is_ok_and(|v| v == "1")
}

/// Configurable rollout switch for strict multi-turn-safe MinHash signature extraction
/// (`vm2_review::refusal::refusal_prompt_signature_strict`).
/// Checks `policy.risk_audit.refusal_minhash_strict` when `policy` is provided, falling back to
/// `KIN_REFUSAL_MINHASH_STRICT=1|true`.
pub fn refusal_minhash_strict_enabled(policy: Option<&RefusalPolicy>) -> bool {
    if let Some(p) = policy {
        if let Some(Value::Bool(b)) = p.risk_audit.get("refusal_minhash_strict") {
            return *b;
        }
    }
    std::env::var("KIN_REFUSAL_MINHASH_STRICT")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Compute the MinHash prompt signature, using [`crate::fingerprint::refusal_prompt_signature_strict`]
/// when `strict` is enabled to prevent multi-turn Agent MinHash degradation false positives.
pub fn compute_refusal_prompt_signature(
    inbound: &Value,
    body: Option<&Value>,
    strict: bool,
) -> Option<String> {
    if strict {
        crate::fingerprint::refusal_prompt_signature_strict(inbound, body)
    } else {
        refusal_prompt_signature(inbound, body)
    }
}

/// `sha256Hex(str)`: `''` for an empty string.
pub fn sha256_hex(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        hex::encode(Sha256::digest(text.as_bytes()))
    }
}

/// The strike identity of a JEV / hard-rule block (`decision.strike`, policy-strike.mjs).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StrikeIdentity {
    pub fingerprint: Option<String>,
    pub signature: Option<String>,
    pub grams: Option<String>,
    pub ask: Option<String>,
    pub heads: Option<Vec<serde_json::Value>>,
    pub session_title: bool,
}

/// Which Node constructor made a block (fixes the object's key order).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlockShape {
    /// `activeCooldownBlock`.
    Cooldown,
    /// `storedRefusalBlock`.
    Stored,
    /// Built elsewhere (distill / hard regex / JEV: R2, R4, R5).
    #[default]
    Other,
}

/// A blocking gate decision (`{ action: 'block', ... }`), the fields `commitProtocolBlock` reads.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GateBlock {
    pub shape: BlockShape,
    pub kind: String,
    pub via: String,
    pub final_state: String,
    pub error: Option<ErrorResult>,
    pub error_message: Option<String>,
    pub intercept: String,
    /// `decision.deviceId` (`''` = none).
    pub device_id: String,
    pub cooldown: Option<CooldownRecord>,
    pub source_request_id: Option<String>,
    pub expires_at: Option<String>,
    pub fingerprint: Option<String>,
    pub ban_device: bool,
    pub local_cooldown: bool,
    pub remember: bool,
    pub reason: Option<String>,
    pub category: Option<String>,
    pub model: Option<String>,
    pub preview: Option<String>,
    pub signature: Option<String>,
    pub strike: Option<StrikeIdentity>,
    pub strike_skip: Option<String>,
    pub strike_exempt: Option<String>,
    /// `decision.rawVerdict?.reason`.
    pub raw_verdict_reason: Option<String>,
    /// `decision.rawVerdict?.policyAudit?.unavailable === true`.
    pub raw_verdict_unavailable: bool,
    pub document_hash: Option<String>,
    /// Set by [`commit_and_stamp`].
    pub disposition: Option<Disposition>,
}

impl GateBlock {
    /// The Node block object (for `Cooldown` / `Stored` shapes, in constructor key order).
    pub fn to_value(&self) -> Value {
        let error = self
            .error
            .as_ref()
            .map_or(Value::Null, ErrorResult::to_value);
        let base = Obj::new()
            .str("action", "block")
            .str("kind", &self.kind)
            .str("via", &self.via)
            .str("final_state", &self.final_state)
            .set("error", error)
            .set("errorMessage", vs_opt(self.error_message.as_deref()))
            .str("intercept", &self.intercept)
            .str("deviceId", &self.device_id);
        match self.shape {
            BlockShape::Cooldown => base
                .set(
                    "cooldown",
                    self.cooldown
                        .as_ref()
                        .map_or(Value::Null, cooldown_record_value),
                )
                .bool("banDevice", self.ban_device)
                .bool("remember", self.remember)
                .set("reason", vs_opt(self.reason.as_deref()))
                .done(),
            _ => base
                .set("sourceRequestId", vs_opt(self.source_request_id.as_deref()))
                .set("expiresAt", vs_opt(self.expires_at.as_deref()))
                .set_if(self.fingerprint.is_some(), "fingerprint", || {
                    vs_opt(self.fingerprint.as_deref())
                })
                .bool("banDevice", self.ban_device)
                .bool("remember", self.remember)
                .set("reason", vs_opt(self.reason.as_deref()))
                .set("documentHash", vs_opt(self.document_hash.as_deref()))
                .done(),
        }
    }
}

/// Options of `matchStoredRefusal`.
#[derive(Clone, Debug)]
pub struct MatchOptions {
    pub similarity_enabled: bool,
    /// Ratio (0.8 – 0.95).
    pub similarity: f64,
    pub device_block_enabled: bool,
    /// `repo` present (fingerprints consulted).
    pub use_fingerprints: bool,
    /// `refusalFingerprint(body, inbound)` when the caller already has it.
    pub fingerprint: Option<String>,
}

/// `matchStoredRefusal(...)`, read-only.
///
/// Allowed difference (DIFFERENCES.md R3-1): Node's `repo.get` deletes an expired fingerprint row
/// only while its 60 s snapshot still holds it (after a reload the row is simply skipped), and
/// nothing else ever prunes `refusal_guards`. Rust never deletes on lookup — the row is skipped
/// exactly like Node after a reload; a later `remember` of the same prompt then merges into the
/// old row as Node does in that case.
pub fn match_stored_refusal(
    index: &(impl RiskReads + ?Sized),
    req: &RequestView<'_>,
    opts: &MatchOptions,
    now_ms: i64,
) -> Option<RefusalMatch> {
    let device_id = req.device_id();
    if opts.device_block_enabled && !device_id.is_empty() {
        if let Some(banned) = index.device_get(&device_id, now_ms) {
            return Some(RefusalMatch {
                kind: "device".into(),
                device_id,
                fingerprint: None,
                score: None,
                row: Some(device_record_value(&banned)),
            });
        }
    }
    // Device enforcement above does not depend on stored prompt guards.
    // Avoid normalizing the entire request when nothing can match it.
    if !opts.use_fingerprints || !index.has_guard_records() {
        return None;
    }
    // Rows stored before low-signal text was filtered out must not block anyone either.
    if is_low_signal_request(Some(req.inbound), req.body) {
        return None;
    }
    let fingerprint = opts
        .fingerprint
        .clone()
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| refusal_fingerprint(req.body(), Some(req.inbound)));
    if let GuardLookup::Hit(rec) = index.guard_get(&fingerprint, now_ms) {
        return Some(RefusalMatch {
            kind: "exact".into(),
            device_id,
            fingerprint: Some(fingerprint),
            score: None,
            row: Some(guard_record_value(&rec)),
        });
    }
    if !opts.similarity_enabled || !index.has_guard_signatures() {
        return None;
    }
    let signature = refusal_request_signature(req.inbound, req.body)?;
    let (rec, score) = index.guard_nearest(&signature, opts.similarity, now_ms)?;
    let mut row = guard_record_value(&rec);
    if let Value::Object(o) = &mut row {
        o.set("score", Value::Number(score));
    }
    Some(RefusalMatch {
        kind: "similar".into(),
        device_id,
        fingerprint: Some(rec.fingerprint.clone()),
        score: Some(score),
        row: Some(row),
    })
}

/// intercept-gate.mjs:449 `activeCooldownBlock`: a running local cooldown on this device (enforce
/// mode, device blocks on).
pub fn active_cooldown_block(
    index: &(impl RiskReads + ?Sized),
    enforce_mode: bool,
    device_id: &str,
    policy: &RefusalPolicy,
    request_id: Option<&str>,
    now_ms: i64,
) -> Option<GateBlock> {
    if !enforce_mode || device_id.is_empty() || !policy.enabled || !policy.device_block_enabled {
        return None;
    }
    let cd = index.cooldown_get(device_id, &iso_from_ms(now_ms))?;
    let error = refusal_guard_error(request_id, &RefusalMatch::cooldown());
    Some(GateBlock {
        shape: BlockShape::Cooldown,
        kind: "policy_cooldown".into(),
        via: "refusal-guard".into(),
        final_state: "refusal_device".into(),
        error_message: Some(error.message()),
        error: Some(error),
        intercept: gate_verdict(false, "refusal", "device_cooldown", ""),
        device_id: device_id.to_string(),
        cooldown: Some(cd),
        reason: Some("policy_cooldown".into()),
        ..GateBlock::default()
    })
}

/// intercept-gate.mjs:470 `storedRefusalBlock(match, requestId, rawDocument)`: a device ban or a
/// resend of a refused prompt — stopped, never a further offence.
pub fn stored_refusal_block(
    m: &RefusalMatch,
    request_id: Option<&str>,
    raw_document: &str,
) -> GateBlock {
    let error = refusal_guard_error(request_id, m);
    let (reason, final_state) = match m.kind.as_str() {
        "device" => ("refusal_device", "refusal_device"),
        "similar" => ("refusal_similar", "refusal_similar"),
        _ => ("refusal_guard", "refusal_guard"),
    };
    let row = m.row.as_ref();
    let device = m.kind == "device";
    let field = |k: &str| {
        if device {
            js::as_str(get(row, k)).filter(|s| !s.is_empty()).map(rs)
        } else {
            None
        }
    };
    GateBlock {
        shape: BlockShape::Stored,
        kind: m.kind.clone(),
        via: "refusal-guard".into(),
        final_state: final_state.into(),
        error_message: Some(error.message()),
        error: Some(error),
        intercept: gate_verdict(false, "refusal", &m.kind, ""),
        device_id: m.device_id.clone(),
        source_request_id: field("source_request_id"),
        expires_at: field("expires_at"),
        fingerprint: m.fingerprint.clone(),
        reason: Some(reason.into()),
        document_hash: Some(sha256_hex(raw_document)),
        ..GateBlock::default()
    }
}

/// jev-intercept.mjs:29 `isPolicyBlockMemory(message)`: our own JEV / regex block text.
pub fn is_policy_block_memory(message: Option<&Value>) -> bool {
    let t = rs(vm2_jscompat::string::trim(&js::string_or_empty(message)));
    t == "请求被协议拦截" || t.starts_with("请求被协议拦截:")
}

/// intercept-gate.mjs:702-717: stored refusal / device ban match (only when the guard is on).
/// `raw_document` is only read to build a block (the caller's UTF-8 copy of the whole document is
/// made on a match, not on every request).
pub fn stored_refusal_stage(
    index: &(impl RiskReads + ?Sized),
    req: &RequestView<'_>,
    policy: &RefusalPolicy,
    known_fingerprint: Option<String>,
    request_id: Option<&str>,
    raw_document: impl FnOnce() -> String,
    now_ms: i64,
) -> Option<GateBlock> {
    if !policy.enabled {
        return None;
    }
    let opts = MatchOptions {
        similarity_enabled: policy.similarity_enabled,
        similarity: crate::policy::similarity_ratio(policy.similarity),
        device_block_enabled: policy.device_block_enabled,
        use_fingerprints: true,
        fingerprint: known_fingerprint,
    };
    let m = match_stored_refusal(index, req, &opts, now_ms);
    let m = m.filter(|m| {
        m.kind == "device" || !is_policy_block_memory(get(m.row.as_ref(), "error_message"))
    });
    m.map(|m| stored_refusal_block(&m, request_id, &raw_document()))
}

/// intercept-gate.mjs:588-597: Claude Code's auto-mode classifier side request only answers to a
/// running cooldown or device ban (it never starts a strike).
pub fn classifier_hold(
    index: &(impl RiskReads + ?Sized),
    req: &RequestView<'_>,
    enforce_mode: bool,
    policy: &RefusalPolicy,
    request_id: Option<&str>,
    now_ms: i64,
) -> Option<GateBlock> {
    let device = req.device_id();
    if let Some(held) =
        active_cooldown_block(index, enforce_mode, &device, policy, request_id, now_ms)
    {
        return Some(held);
    }
    if policy.enabled && policy.device_block_enabled {
        let opts = MatchOptions {
            similarity_enabled: true,
            similarity: 0.9,
            device_block_enabled: true,
            use_fingerprints: false,
            fingerprint: None,
        };
        if let Some(m) = match_stored_refusal(index, req, &opts, now_ms) {
            if m.kind == "device" {
                return Some(stored_refusal_block(&m, request_id, ""));
            }
        }
    }
    None
}

fn disp(input: DispositionInput) -> Disposition {
    policy_disposition(&input)
}

fn opt(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

/// intercept-gate.mjs:238 `commitProtocolBlock(decision, { repo, devices, cooldowns, policy, requestId })`:
/// apply the decision's writes and return the disposition actually persisted for the device.
pub async fn commit_protocol_block(
    writer: &(impl RiskWrites + ?Sized),
    decision: &mut GateBlock,
    policy: &RefusalPolicy,
    request_id: Option<&str>,
    jev_penalty: bool,
    low_signal: bool,
) -> Disposition {
    let device_id = opt(&decision.device_id);
    let reject = |strikes: Option<f64>| {
        disp(DispositionInput {
            device_id: device_id.clone(),
            strike_count: strikes,
            ..Default::default()
        })
    };

    if decision.kind == "policy_cooldown" {
        if policy.enabled && policy.device_block_enabled {
            writer.cooldown_hit(&decision.device_id);
        }
        return disp(DispositionInput {
            action: Some("cooldown".into()),
            device_id: device_id.clone(),
            expires_at: decision
                .cooldown
                .as_ref()
                .map(|c| c.cooldown_expires_at.clone()),
            strike_count: decision.cooldown.as_ref().map(|c| c.strike_count as f64),
            ..Default::default()
        });
    }

    if decision.kind == "device" {
        writer.device_hit(&decision.device_id);
        return match decision.expires_at.clone().filter(|e| !e.is_empty()) {
            Some(exp) => disp(DispositionInput {
                action: Some("cooldown".into()),
                device_id,
                expires_at: Some(exp),
                ..Default::default()
            }),
            None => reject(None),
        };
    }

    let jev_finding = decision.kind == "jev" || decision.kind == "hard_regex";
    if jev_finding && !jev_penalty {
        return disp(DispositionInput {
            device_id,
            basis: Some(decision.kind.clone()),
            strike_exempt: Some("operator_no_penalty".into()),
            ..Default::default()
        });
    }

    let fingerprint = decision.fingerprint.clone().filter(|f| !f.is_empty());
    if decision.kind == "exact" || decision.kind == "similar" {
        if let Some(fp) = &fingerprint {
            writer.guard_hit(fp);
        }
    }

    if decision.remember && policy.enabled && !low_signal {
        if let Some(fp) = &fingerprint {
            let _ = writer
                .guard_remember(RememberInput {
                    fingerprint: fp.clone(),
                    model: Some(decision.model.clone().unwrap_or_default()),
                    request_id: request_id.filter(|r| !r.is_empty()).map(str::to_string),
                    error_message: decision.error_message.clone().filter(|m| !m.is_empty()),
                    preview: decision.preview.clone().filter(|p| !p.is_empty()),
                    expires_at: Some(iso_from_ms(
                        vm2_jscompat::time::now_millis() as i64 + REFUSAL_GUARD_TTL_MS,
                    )),
                    signature: decision.signature.clone().filter(|s| !s.is_empty()),
                    chunk_signatures: None,
                })
                .await;
        }
    }

    if let Some(skip) = decision.strike_skip.clone().filter(|s| !s.is_empty()) {
        return disp(DispositionInput {
            device_id,
            basis: (decision.kind == "jev").then(|| "jev".to_string()),
            strike_exempt: Some(skip),
            ..Default::default()
        });
    }

    if decision.local_cooldown
        && device_id.is_some()
        && policy.enabled
        && policy.device_block_enabled
    {
        if decision.kind == "jev"
            && (matches!(
                decision.raw_verdict_reason.as_deref(),
                Some("replay") | Some("unavailable")
            ) || decision.raw_verdict_unavailable
                || decision.reason.as_deref() == Some("unavailable"))
        {
            return reject(None);
        }
        let basis = jev_finding.then(|| decision.kind.clone());
        if decision.strike.as_ref().is_some_and(|s| s.session_title)
            && decision.strike_exempt.as_deref().is_none_or(str::is_empty)
        {
            decision.strike_exempt = Some("session_title".into());
        }
        if let Some(ex) = decision.strike_exempt.clone().filter(|s| !s.is_empty()) {
            return disp(DispositionInput {
                device_id,
                basis,
                strike_exempt: Some(ex),
                ..Default::default()
            });
        }
        let strike = decision.strike.clone().unwrap_or_default();
        let input = CooldownViolation {
            device_id: decision.device_id.clone(),
            fingerprint: strike
                .fingerprint
                .clone()
                .filter(|f| !f.is_empty())
                .or_else(|| fingerprint.clone()),
            signature: strike.signature.clone().filter(|s| !s.is_empty()),
            grams: strike.grams.clone().filter(|s| !s.is_empty()),
            ask: strike.ask.clone().filter(|s| !s.is_empty()),
            heads: strike.heads.clone(),
            category: decision.category.clone(),
            reason: decision.reason.clone(),
            ..Default::default()
        };
        let Ok(result) = writer.cooldown_record_violation(input).await else {
            return reject(None);
        };
        let strike_fp = result
            .fingerprint
            .clone()
            .flatten()
            .filter(|f| !f.is_empty());
        if result.in_cooldown {
            if let Some(rec) = &result.record {
                return disp(DispositionInput {
                    action: Some("cooldown".into()),
                    is_new: result.started == Some(true),
                    device_id,
                    expires_at: Some(rec.cooldown_expires_at.clone()),
                    strike_count: Some(rec.strike_count as f64),
                    fingerprint: strike_fp,
                    basis,
                    ..Default::default()
                });
            }
        }
        return disp(DispositionInput {
            device_id,
            strike_count: result.record.as_ref().map(|r| r.strike_count as f64),
            fingerprint: strike_fp,
            basis,
            ..Default::default()
        });
    }

    if !decision.ban_device
        || !policy.enabled
        || !policy.device_block_enabled
        || device_id.is_none()
    {
        return reject(None);
    }
    let reason = decision
        .reason
        .clone()
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| decision.kind.clone());
    let ban = writer
        .device_block(TimedBlockInput {
            device_id: decision.device_id.clone(),
            request_id: request_id.filter(|r| !r.is_empty()).map(str::to_string),
            fingerprint: fingerprint.clone(),
            reason: Some(reason),
            steps: policy.ban_steps(),
        })
        .await;
    match ban {
        Ok(Some(b)) => disp(DispositionInput {
            action: Some("cooldown".into()),
            is_new: b.created == Some(true),
            device_id,
            expires_at: Some(b.expires_at),
            ..Default::default()
        }),
        _ => reject(None),
    }
}

/// intercept-gate.mjs:417 `commitAndStamp(decision, ctx)`: commit, fill a missing device id with
/// the inbound one (report-only), stamp the error body and keep the disposition on the decision.
pub async fn commit_and_stamp(
    writer: &(impl RiskWrites + ?Sized),
    decision: &mut GateBlock,
    policy: &RefusalPolicy,
    request_id: Option<&str>,
    jev_penalty: bool,
    req: &RequestView<'_>,
) -> Disposition {
    let mut d = commit_protocol_block(
        writer,
        decision,
        policy,
        request_id,
        jev_penalty,
        is_low_signal_request(Some(req.inbound), req.body),
    )
    .await;
    if d.device_id.is_none() {
        d.device_id = opt(&req.device_id());
    }
    if let Some(err) = decision.error.as_mut() {
        with_policy_disposition(err, &d);
    }
    decision.disposition = Some(d.clone());
    d
}

/// Inputs of handle-protocol.mjs:1284 `rememberRefusal`.
pub struct RememberRefusal<'a> {
    pub req: RequestView<'a>,
    /// The hop result (`status`, `body`, `stopReason`, `finalState`, `policy.rememberRefusal`,
    /// `policy.refusalTtlMs`, …).
    pub result: &'a Value,
    /// `logBag` (`refusal_fingerprint`, `error_message`, `stop_reason`, `error_code`, …).
    pub log_bag: Option<&'a Value>,
    pub request_id: Option<&'a str>,
    /// `isRefusalGuardEnabled(settings)`.
    pub refusal_enabled: bool,
    /// `refusalPolicy().device_block_enabled`.
    pub device_block_enabled: bool,
}

/// What `rememberRefusal` did.
#[derive(Clone, Debug, PartialEq)]
pub struct RememberRefusalOutcome {
    /// `logBag.upstream_refusal = true` (a content refusal, independent of the settings).
    pub upstream_refusal: bool,
    /// The device cooldown this refusal started (`null` otherwise).
    pub disposition: Option<Disposition>,
    /// The `refusal_guards` key this call wrote, so a later false-positive verdict removes the
    /// same row (`None` when nothing was written).
    pub guard_fingerprint: Option<String>,
    /// The cooldown marker this call wrote, so the same verdict can take it back.
    pub cooldown: Option<UpstreamMarkerReceipt>,
}

/// Default provisional TTL (2h) for heuristic upstream `stop_reason="refusal"` hits so a single
/// transient false positive does not permanently lock a prompt globally.
pub const PROVISIONAL_REFUSAL_TTL_MS: i64 = 2 * 60 * 60 * 1000;

/// handle-protocol.mjs:1284 `rememberRefusal(...)`.
pub async fn remember_refusal(
    writer: &RiskWriter,
    input: &RememberRefusal<'_>,
) -> RememberRefusalOutcome {
    let content_refusal = is_upstream_refusal(input.result, input.log_bag);
    let none = RememberRefusalOutcome {
        upstream_refusal: content_refusal,
        disposition: None,
        guard_fingerprint: None,
        cooldown: None,
    };
    if !input.refusal_enabled {
        return none;
    }
    let timed = js::is_true(js::path(Some(input.result), &["policy", "rememberRefusal"]));
    if !content_refusal && !timed {
        return none;
    }
    let req = input.req;
    if is_low_signal_request(Some(req.inbound), req.body) {
        return none;
    }
    let fingerprint = js::as_str(get(input.log_bag, "refusal_fingerprint"))
        .filter(|s| !s.is_empty())
        .map(rs)
        .unwrap_or_else(|| refusal_fingerprint(req.body(), Some(req.inbound)));
    let ttl = {
        let n = js::number(js::path(Some(input.result), &["policy", "refusalTtlMs"]));
        if n.is_nan() { 0.0 } else { n }
    };
    let is_stop_reason_refusal = js::as_str(get(Some(input.result), "stopReason"))
        .or_else(|| js::as_str(get(input.log_bag, "stop_reason")))
        .is_some_and(|sr| {
            let s = rs(sr);
            s.to_ascii_lowercase().starts_with("refusal")
        });
    let now = writer.store().now_ms();
    let model = js::or(
        get(Some(req.body()), "model"),
        get(Some(req.inbound), "model"),
    );
    let error_message = js::or(
        get(input.log_bag, "error_message"),
        js::path(Some(input.result), &["body", "error", "message"]),
    );
    let expires_at = Some(iso_from_ms(
        now + if ttl > 0.0 {
            ttl as i64
        } else if content_refusal && is_stop_reason_refusal {
            PROVISIONAL_REFUSAL_TTL_MS
        } else {
            REFUSAL_GUARD_TTL_MS
        },
    ));
    let remembered = writer
        .guard_remember(RememberInput {
            fingerprint: fingerprint.clone(),
            model: Some(rs(&js::string_or_empty(model))),
            request_id: input
                .request_id
                .filter(|r| !r.is_empty())
                .map(str::to_string),
            error_message: js::truthy(error_message).then(|| rs(&js::string(error_message))),
            preview: Some(refusal_preview(req.body(), Some(req.inbound))).filter(|p| !p.is_empty()),
            expires_at,
            signature: compute_refusal_prompt_signature(
                req.inbound,
                req.body,
                refusal_minhash_strict_enabled(None),
            ),
            chunk_signatures: None,
        })
        .await;
    if remembered.is_err() {
        return none;
    }
    let cooled = if content_refusal && input.device_block_enabled {
        cool_upstream_refusal_device(writer, &req.device_id(), Some(fingerprint.clone())).await
    } else {
        None
    };
    let (disposition, cooldown) = cooled.map_or((None, None), |(d, receipt)| (Some(d), receipt));
    RememberRefusalOutcome {
        upstream_refusal: content_refusal,
        disposition,
        guard_fingerprint: Some(fingerprint),
        cooldown,
    }
}

/// handle-protocol.mjs:1238 `coolUpstreamRefusalDevice(deviceId, { fingerprint })`.
pub async fn cool_upstream_refusal_device(
    writer: &RiskWriter,
    device_id: &str,
    fingerprint: Option<String>,
) -> Option<(Disposition, Option<UpstreamMarkerReceipt>)> {
    if device_id.is_empty() {
        return None;
    }
    let cooled = writer
        .cooldown_start_upstream(device_id, fingerprint)
        .await
        .ok()??;
    let record = cooled.record?;
    let disposition = disp(DispositionInput {
        action: Some("cooldown".into()),
        is_new: cooled.started,
        device_id: Some(device_id.to_string()),
        expires_at: Some(record.cooldown_expires_at),
        basis: Some("upstream".into()),
        ..Default::default()
    });
    Some((disposition, cooled.receipt))
}

/// `{ kind, deviceId, fingerprint?, score?, row }` as the Node match object (tests / logs).
pub fn match_value(m: &RefusalMatch) -> Value {
    let mut o = Obj::new()
        .str("kind", &m.kind)
        .str("deviceId", &m.device_id);
    if m.kind != "device" {
        o = o.set("fingerprint", vs_opt(m.fingerprint.as_deref()));
    }
    if let Some(s) = m.score {
        o = o.num("score", s);
    }
    o.set("row", m.row.clone().unwrap_or(Value::Null)).done()
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;
