//! Stage order is load-bearing: S0 population -> S1 capture -> S2 trusted pool -> S3 scope ->
//! S4 classifier -> S5 distill -> S6 cooldown -> S7 hard regex -> S8 stored refusal -> S9 JEV -> S10 pass.

use vm2_jscompat::json::{Object, Value};
use vm2_jscompat::string::{JsString, collapse_space, eq_str, slice_head, trim, w};
use vm2_review::distill::{DistillCtx, DistillVerdict, detect_distill, is_openai_platform_model};
use vm2_review::document::{
    jev_document, jev_model_document, jev_model_document_with_tools, read_policy_document,
};
use vm2_review::hard::match_compiled;
use vm2_review::jev::errors::{GateError, policy_block_error, review_incomplete_error};
use vm2_review::jev::scope::jev_account_in_scope;
use vm2_review::jev::strike::{StrikeIdentity, request_strike_identity};
use vm2_review::jev::verdict::Verdict;
use vm2_review::prepare::{
    PrepareOptions, PreparedText, prepare_intercept_text, prepare_policy_document,
};
use vm2_review::refusal::{
    refusal_fingerprint, refusal_preview, refusal_prompt_signature, refusal_prompt_signature_strict,
};
use vm2_review::sensitive::capture::scan_capture_request;
use vm2_review::sensitive::population::{
    PopulationScan, ScanSource, population_block_message, population_egress_scan,
};
use vm2_risk::copy::{Disposition, ErrorResult, make_error, with_policy_disposition};
use vm2_risk::gate::{BlockShape, GateBlock, StrikeIdentity as RiskStrike};
use vm2_risk::store::RiskReads;

use crate::config::GateConfig;
use crate::decision::{Action, Decision, gate_verdict, sha256_js};
use crate::request::{ClassifierPurpose, GateRequest};

pub fn error_result(e: &GateError) -> ErrorResult {
    ErrorResult {
        status: e.status,
        body: e.body.clone(),
        error_details: None,
    }
}

fn units(s: &str) -> JsString {
    w(s)
}

fn lossy(s: &[u16]) -> String {
    vm2_jscompat::string::lossy(s)
}

#[derive(Clone)]
pub struct EvalCtx {
    pub enforce_mode: bool,
    pub document_override: Option<JsString>,
    pub document_object: Option<Object>,
    pub shadow_inputs: Option<(Option<Value>, Option<Value>)>,
    pub jev_cfg: Value,
}

pub enum Prepared {
    Done(Box<Decision>),
    Judge(Box<JudgeStep>),
}

pub struct JudgeStep {
    pub model_doc: JsString,
    pub cfg: Value,
    pub deferred_tool_review: bool,
    pub scanned: bool,
    pub device_id: String,
    pub fingerprint: String,
    pub signature: Option<String>,
    pub model: Value,
    pub preview: JsString,
    pub strike: Option<StrikeIdentity>,
    pub prepared: Option<PreparedText>,
}

fn block_base(kind: &str, via: &str, final_state: &str) -> Decision {
    Decision {
        action: Action::Block,
        kind: Some(kind.into()),
        via: Some(via.into()),
        final_state: Some(final_state.into()),
        ..Decision::default()
    }
}

fn population_block(scan: &PopulationScan, request_id: &str) -> Decision {
    let mut details = Object::new();
    details.set("reason", Value::str("sensitive_population"));
    details.set(
        "patterns",
        Value::Array(scan.reasons.iter().map(|r| Value::str(r)).collect()),
    );
    details.set("retryable", Value::Bool(false));
    let message = population_block_message(scan);
    let mut error = make_error(
        "permission_error",
        "sensitive_population_blocked",
        Some(message),
        None,
        Some(details),
        403,
        Some(request_id),
    );
    with_policy_disposition(&mut error, &Disposition::reject());
    let msg = units(message);
    let mut d = block_base(
        "sensitive_population",
        "sensitive-population",
        "policy_blocked",
    );
    d.error = Some(error);
    d.error_message = Some(msg);
    d.intercept = Some(gate_verdict(
        false,
        "population",
        &w("population_data"),
        &[],
    ));
    d.ban_device = Some(false);
    d.local_cooldown = Some(false);
    d.remember = Some(false);
    d.reason = Some(w("sensitive_population"));
    d.category = Some("sensitive_population".into());
    d
}

fn distill_evidence_message(message: &[u16], evidence: &[u16]) -> JsString {
    let text = trim(message);
    let why = trim(evidence);
    if !text.is_empty() && !why.is_empty() {
        let mut out = text.to_vec();
        out.extend(w(": "));
        out.extend_from_slice(why);
        out
    } else if !text.is_empty() {
        text.to_vec()
    } else {
        why.to_vec()
    }
}

fn distill_block_error(cfg: &GateConfig, request_id: &str) -> ErrorResult {
    let e = &cfg.distill.error;
    let message = lossy(&e.message);
    make_error(
        &lossy(&e.r#type),
        &lossy(&e.code),
        Some(&message),
        None,
        None,
        e.status as u16,
        Some(request_id),
    )
}

fn risk_strike(s: &StrikeIdentity) -> RiskStrike {
    crate::glue::risk_strike(s)
}

pub fn decision_from_block(b: GateBlock) -> Decision {
    Decision {
        action: Action::Block,
        kind: Some(b.kind.clone()),
        via: Some(b.via.clone()),
        final_state: Some(b.final_state.clone()),
        error_message: b.error_message.as_deref().map(units),
        error: b.error.clone(),
        intercept: Some(units(&b.intercept)),
        device_id: Some(b.device_id.clone()),
        cooldown: b.cooldown.clone(),
        source_request_id: (b.shape == BlockShape::Stored).then(|| b.source_request_id.clone()),
        expires_at: (b.shape == BlockShape::Stored).then(|| b.expires_at.clone()),
        fingerprint: b.fingerprint.clone(),
        ban_device: Some(b.ban_device),
        remember: Some(b.remember),
        reason: b.reason.as_deref().map(units),
        document_hash: b.document_hash.clone(),
        shape: b.shape,
        ..Decision::default()
    }
}

pub fn gate_block_of(d: &Decision) -> GateBlock {
    let raw = d.raw_verdict.as_ref();
    GateBlock {
        shape: d.shape,
        kind: d.kind.clone().unwrap_or_default(),
        via: d.via.clone().unwrap_or_default(),
        final_state: d.final_state.clone().unwrap_or_default(),
        error: d.error.clone(),
        error_message: d.error_message.as_deref().map(lossy),
        intercept: d.intercept.as_deref().map(lossy).unwrap_or_default(),
        device_id: d.device_id.clone().unwrap_or_default(),
        cooldown: d.cooldown.clone(),
        source_request_id: d.source_request_id.clone().flatten(),
        expires_at: d.expires_at.clone().flatten(),
        fingerprint: d.fingerprint.clone(),
        ban_device: d.ban_device.unwrap_or(false),
        local_cooldown: d.local_cooldown.unwrap_or(false),
        remember: d.remember.unwrap_or(false),
        reason: d.reason.as_deref().map(lossy),
        category: d.category.clone(),
        model: d
            .model
            .as_ref()
            .map(|m| lossy(&vm2_jscompat::json::to_js_string(m))),
        preview: d.preview.as_deref().map(lossy),
        signature: d.signature.clone().flatten(),
        strike: d.strike.clone().flatten().map(|s| risk_strike(&s)),
        strike_skip: d.strike_skip.clone(),
        strike_exempt: d.strike_exempt.clone(),
        raw_verdict_reason: raw.and_then(|v| v.reason().map(lossy)),
        raw_verdict_unavailable: raw.is_some_and(Verdict::audit_unavailable),
        document_hash: d.document_hash.clone(),
        disposition: d.disposition.clone(),
    }
}

pub fn unavailable_primary(request_id: &str) -> Decision {
    let error = error_result(&policy_block_error(Some(&w(request_id))));
    let mut d = block_base("jev", "jev", "policy_blocked");
    d.error_message = Some(units(&error.message()));
    d.error = Some(error);
    d.category = Some("unavailable".into());
    d.reason = Some(w("unavailable"));
    d.intercept = Some(gate_verdict(false, "jev", &w("unavailable"), &[]));
    d.ban_device = Some(false);
    d.local_cooldown = Some(false);
    d.remember = Some(false);
    d
}

fn detect(
    cfg: &GateConfig,
    inbound: Option<&Value>,
    body: Option<&Value>,
    official: bool,
    zero_inject: bool,
) -> DistillVerdict {
    detect_distill(
        DistillCtx {
            inbound,
            body,
            official,
            zero_inject,
        },
        &cfg.distill,
        cfg.a.distill_scan(),
    )
}

fn envelope(model: Option<&Value>, text: JsString) -> Value {
    let mut msg = Object::new();
    msg.set("role", Value::str("user"));
    msg.set("content", Value::String(text));
    let mut o = Object::new();
    if let Some(m) = model {
        o.set("model", m.clone());
    }
    o.set("messages", Value::Array(vec![Value::Object(msg)]));
    Value::Object(o)
}

fn model_nullish(req: &GateRequest) -> Option<Value> {
    let b = req.body().get("model").filter(|v| !v.is_nullish());
    let i = req.inbound.get("model").filter(|v| !v.is_nullish());
    b.or(i).cloned()
}

fn model_or_empty(req: &GateRequest) -> Value {
    let b = req.body().get("model").filter(|v| v.truthy());
    let i = req.inbound.get("model").filter(|v| v.truthy());
    b.or(i).cloned().unwrap_or_else(|| Value::str(""))
}

pub fn prepare(
    cfg: &GateConfig,
    risk: &dyn RiskReads,
    req: &GateRequest,
    ectx: &EvalCtx,
    now_ms: i64,
) -> Prepared {
    let request_id = req.request_id.as_str();
    let inbound = Some(&req.inbound);
    let body = Some(req.body());
    if req.guards.population {
        let override_v = ectx.document_override.clone().map(Value::String);
        let pb = req.policy_body.as_ref();
        let list = vec![pb, override_v.as_ref()];
        let sources = [
            Some(ScanSource::One(&req.inbound)),
            Some(ScanSource::One(req.body())),
            Some(ScanSource::List(list)),
        ];
        // Reuse `ScanSource::One` when body == inbound so pointer-identity dedup skips the second walk.
        if let Some(scan) = population_egress_scan(req.guards.population, &sources) {
            return Prepared::Done(Box::new(population_block(&scan, request_id)));
        }
    }
    let capture = scan_capture_request(
        req.guards.capture,
        &[
            Some(&req.inbound),
            Some(req.body()),
            req.policy_body.as_ref(),
        ],
    );
    if capture.hit {
        use vm2_review::node_consts::sensitive_capture::{
            SENSITIVE_CAPTURE_BLOCK_MESSAGE, SENSITIVE_CAPTURE_TRUNCATED_MESSAGE,
        };
        let truncated = capture.reasons.iter().any(|r| eq_str(r, "scan_truncated"));
        let message = if truncated {
            SENSITIVE_CAPTURE_TRUNCATED_MESSAGE
        } else {
            SENSITIVE_CAPTURE_BLOCK_MESSAGE
        };
        let mut details = Object::new();
        details.set("reason", Value::str("sensitive_capture"));
        details.set(
            "patterns",
            Value::Array(capture.reasons.iter().cloned().map(Value::String).collect()),
        );
        let error = make_error(
            "invalid_request_error",
            "sensitive_capture_blocked",
            Some(message),
            None,
            Some(details),
            400,
            Some(request_id),
        );
        let mut d = block_base("sensitive_capture", "sensitive-capture", "policy_blocked");
        d.error = Some(error);
        d.error_message = Some(units(message));
        d.intercept = Some(gate_verdict(
            false,
            "sensitive",
            &w("third_party_capture"),
            &[],
        ));
        d.ban_device = Some(false);
        d.local_cooldown = Some(false);
        d.remember = Some(false);
        d.reason = Some(w("sensitive_capture"));
        d.category = Some("sensitive_capture".into());
        return Prepared::Done(Box::new(d));
    }
    if req.trusted_pool {
        return Prepared::Done(Box::new(Decision::pass("trusted_pool", &[])));
    }
    // S3 account scope: only the selected account decides, never the model name.
    if !jev_account_in_scope(Some(&cfg.jev), req.account.as_ref()) {
        return Prepared::Done(Box::new(Decision::pass("scope", &[])));
    }
    let view = req.view();
    // Memoize `refusalFingerprint` once per evaluation; S8 still prefers caller's `refusal_fp` when set.
    let fp_cell = std::cell::OnceCell::new();
    let fingerprint = || -> String {
        fp_cell
            .get_or_init(|| refusal_fingerprint(body, inbound))
            .clone()
    };
    if req.classifier == ClassifierPurpose::AutoModeClassifier {
        if let Some(held) = vm2_risk::gate::classifier_hold(
            risk,
            &view,
            ectx.enforce_mode,
            &cfg.policy,
            Some(request_id),
            now_ms,
        ) {
            return Prepared::Done(Box::new(decision_from_block(held)));
        }
        return Prepared::Done(Box::new(Decision::pass("classifier", &[])));
    }
    // Exempt verified official helper side queries after S4; active cooldown/device bans still hold.
    if cfg.a.helper_exempt
        && req.official
        && crate::a_jev_helper::is_claude_code_helper_side_query(req.body())
    {
        if let Some(held) = vm2_risk::gate::classifier_hold(
            risk,
            &view,
            ectx.enforce_mode,
            &cfg.policy,
            Some(request_id),
            now_ms,
        ) {
            return Prepared::Done(Box::new(decision_from_block(held)));
        }
        return Prepared::Done(Box::new(Decision::pass("helper", &[])));
    }
    let official = req.official;
    let zero = req.zero_inject;
    let distill = match &ectx.shadow_inputs {
        Some((si, sb)) => detect(cfg, si.as_ref(), sb.as_ref(), official, zero),
        None => detect(cfg, inbound, body, official, zero),
    };
    if distill.block {
        let evidence: Vec<JsString> = distill
            .hits
            .iter()
            .map(|h| {
                if h.evidence.is_empty() {
                    w(h.rule)
                } else {
                    h.evidence.clone()
                }
            })
            .filter(|e| !e.is_empty())
            .collect();
        let evidence = vm2_jscompat::string::join(&evidence, &w(";"));
        let err_msg = distill
            .error
            .as_ref()
            .map(|e| e.message.clone())
            .unwrap_or_default();
        let mut d = block_base("distill", "distill-detect", "distill_blocked");
        d.error = Some(distill_block_error(cfg, request_id));
        d.error_message = Some(distill_evidence_message(&err_msg, &evidence));
        d.intercept = Some(gate_verdict(
            false,
            "distill",
            slice_head(&evidence, 40),
            &[],
        ));
        d.device_id = Some(view.device_id());
        d.fingerprint = Some(fingerprint());
        d.ban_device = Some(true);
        d.remember = Some(false);
        d.reason = Some(w("distill"));
        return Prepared::Done(Box::new(d));
    }
    // Raw tool-only distill hits defer to mandatory source-aware JEV review.
    let tool_evidence: Vec<JsString> = match (&ectx.document_object, &ectx.document_override) {
        (Some(obj), _) => tool_evidence_of(obj.get("tool_evidence")),
        (None, Some(doc)) => match vm2_jscompat::json::parse_units(doc) {
            Ok(v) => tool_evidence_of(v.get("tool_evidence")),
            Err(_) => Vec::new(),
        },
        (None, None) => Vec::new(),
    };
    let model_n = model_nullish(req);
    let deferred_tool_review = ectx.shadow_inputs.is_some() && {
        let request_hit = detect(cfg, inbound, body, official, zero).block;
        request_hit || {
            !tool_evidence.is_empty() && {
                let env = envelope(
                    model_n.as_ref(),
                    vm2_jscompat::string::join(&tool_evidence, &w("\n")),
                );
                detect(cfg, Some(&env), Some(&env), official, zero).block
            }
        }
    };
    let device_id = view.device_id();
    if let Some(cooling) = vm2_risk::gate::active_cooldown_block(
        risk,
        ectx.enforce_mode,
        &device_id,
        &cfg.policy,
        Some(request_id),
        now_ms,
    ) {
        return Prepared::Done(Box::new(decision_from_block(cooling)));
    }
    let policy_source = req.policy_source();
    let raw_document = match &ectx.document_override {
        Some(doc) => doc.clone(),
        None => jev_document(Some(policy_source), body),
    };
    let prep = PrepareOptions {
        strip_reminders: cfg.jev.strip_reminders,
        expand_base64: cfg.jev.expand_base64,
    };
    let from_object = matches!(
        (&ectx.document_object, &ectx.document_override),
        (Some(_), Some(_))
    );
    let document = match (&ectx.document_object, &ectx.document_override) {
        (Some(obj), Some(_)) => prepare_policy_document(obj, prep),
        _ => prepare_intercept_text(&raw_document, prep),
    };
    let openai = is_openai_platform_model(inbound, body);
    let (rules, scanned) = if openai {
        (&cfg.hard.without_distill, cfg.hard.scanned_without)
    } else {
        (&cfg.hard.with_distill, cfg.hard.scanned_with)
    };
    let strike_source = req.strike_source();
    if scanned {
        if let Some(hard) = match_compiled(&document, rules) {
            if eq_str(&hard.category, "distill") {
                let keyword = if hard.keyword.is_empty() {
                    hard.category.clone()
                } else {
                    hard.keyword.clone()
                };
                let error = distill_block_error(cfg, request_id);
                let mut d = block_base("distill", "distill-detect", "distill_blocked");
                d.error_message =
                    Some(distill_evidence_message(&units(&error.message()), &keyword));
                d.error = Some(error);
                d.intercept = Some(gate_verdict(
                    false,
                    "distill",
                    slice_head(&keyword, 40),
                    &[],
                ));
                d.device_id = Some(device_id);
                d.fingerprint = Some(fingerprint());
                d.ban_device = Some(true);
                d.remember = Some(false);
                d.reason = Some(w("distill"));
                d.document_hash = Some(sha256_js(&raw_document));
                return Prepared::Done(Box::new(d));
            }
            let error = error_result(&policy_block_error(Some(&w(request_id))));
            let label = if !hard.keyword.is_empty() && hard.keyword != hard.category {
                let mut l = hard.category.clone();
                l.extend(w(": "));
                l.extend_from_slice(&hard.keyword);
                l
            } else {
                hard.category.clone()
            };
            let mut msg = units(&error.message());
            msg.extend(w(": "));
            msg.extend_from_slice(&label);
            let keyword = if hard.keyword.is_empty() {
                &hard.category
            } else {
                &hard.keyword
            };
            let mut reason = w("hard_regex:");
            reason.extend_from_slice(&hard.category);
            let mut d = block_base("hard_regex", "hard-regex", "policy_blocked");
            d.error = Some(error);
            d.error_message = Some(msg);
            d.intercept = Some(gate_verdict(false, "hard-regex", keyword, &hard.evidence));
            d.category = Some(lossy(&hard.category));
            d.device_id = Some(device_id);
            d.fingerprint = Some(fingerprint());
            let strict_minhash = vm2_risk::gate::refusal_minhash_strict_enabled(Some(&cfg.policy));
            d.signature = Some(if strict_minhash {
                refusal_prompt_signature_strict(inbound, body)
            } else {
                refusal_prompt_signature(inbound, body)
            });
            d.model = Some(model_or_empty(req));
            d.preview = Some(refusal_preview(body, inbound));
            d.ban_device = Some(!ectx.enforce_mode);
            d.local_cooldown = Some(ectx.enforce_mode);
            d.strike = Some(request_strike_identity(&raw_document, strike_source));
            d.remember = Some(false);
            d.reason = Some(reason);
            d.document_hash = Some(sha256_js(&raw_document));
            return Prepared::Done(Box::new(d));
        }
    }
    // S8 stored refusal / device ban (own JEV/regex block memories ignored).
    if cfg.policy.enabled && req.repo_present {
        let known = req
            .refusal_fp
            .clone()
            .filter(|f| !f.is_empty())
            .or_else(|| Some(fingerprint()));
        if let Some(b) = vm2_risk::gate::stored_refusal_stage(
            risk,
            &view,
            &cfg.policy,
            known,
            Some(request_id),
            || lossy(&raw_document),
            now_ms,
        ) {
            let mut d = decision_from_block(b);
            d.document_hash = Some(sha256_js(&raw_document));
            return Prepared::Done(Box::new(d));
        }
    }
    if deferred_tool_review && !cfg.jev.enabled {
        return Prepared::Done(Box::new(unavailable_primary(request_id)));
    }
    if !cfg.jev.enabled {
        let mut d = Decision::pass(if scanned { "regex" } else { "unchecked" }, &[]);
        d.document_hash = Some(sha256_js(&raw_document));
        return Prepared::Done(Box::new(d));
    }
    // Deferred distill evidence still requires a mandatory source-aware check.
    if req.jev_only_exempt && !deferred_tool_review {
        return Prepared::Done(Box::new(Decision::jev_only_exemption()));
    }
    let model_doc = match &ectx.document_override {
        Some(doc) => doc.clone(),
        None if cfg.jev.typesafe_long_context => {
            jev_model_document_with_tools(Some(policy_source), body)
        }
        None => jev_model_document(Some(policy_source), body),
    };
    let windowed = ectx
        .jev_cfg
        .get_str("policy_review_scope")
        .is_some_and(|s| eq_str(s, "bounded_context") || eq_str(s, "configured_window"));
    let required: Vec<usize> = if deferred_tool_review && windowed {
        tool_evidence
            .iter()
            .enumerate()
            .filter(|(_, text)| {
                let env = envelope(model_n.as_ref(), (*text).clone());
                detect(cfg, Some(&env), Some(&env), official, zero).block
            })
            .map(|(i, _)| i)
            .collect()
    } else {
        Vec::new()
    };
    let evidence_indices: Vec<usize> = if deferred_tool_review && required.is_empty() {
        (0..tool_evidence.len()).collect()
    } else {
        required
    };
    let mut call = match &ectx.jev_cfg {
        Value::Object(o) => o.clone(),
        _ => Object::new(),
    };
    call.set("policy_request_id", Value::str(request_id));
    if deferred_tool_review {
        call.set("policy_require_tool_evidence", Value::Bool(true));
        call.set(
            "policy_required_tool_indices",
            Value::Array(
                evidence_indices
                    .iter()
                    .map(|i| Value::Number(*i as f64))
                    .collect(),
            ),
        );
        call.set("fail_open", Value::Bool(false));
        if windowed {
            call.set("policy_review_scope", Value::str("bounded_context"));
        }
    }
    let prepared = from_object.then_some(PreparedText {
        opts: prep,
        text: document,
    });
    Prepared::Judge(Box::new(JudgeStep {
        prepared,
        strike: request_strike_identity(&model_doc, strike_source),
        model_doc,
        cfg: Value::Object(call),
        deferred_tool_review,
        scanned,
        device_id,
        fingerprint: fingerprint(),
        signature: if vm2_risk::gate::refusal_minhash_strict_enabled(Some(&cfg.policy)) {
            refusal_prompt_signature_strict(inbound, body)
        } else {
            refusal_prompt_signature(inbound, body)
        },
        model: model_or_empty(req),
        preview: refusal_preview(body, inbound),
    }))
}

fn tool_evidence_of(v: Option<&Value>) -> Vec<JsString> {
    match v {
        Some(Value::Array(a)) => a.iter().map(vm2_jscompat::json::to_js_string).collect(),
        _ => Vec::new(),
    }
}

pub fn should_escalate_jev_ban(verdict: &Verdict, block_if_below: bool) -> bool {
    if !verdict.is_block() || verdict.reason().is_some_and(|r| eq_str(r, "unavailable")) {
        return false;
    }
    if !block_if_below {
        return true;
    }
    let categories: Vec<JsString> = match verdict.fields.get("categories") {
        Some(Value::Array(a)) if !a.is_empty() => {
            a.iter().map(vm2_jscompat::json::to_js_string).collect()
        }
        _ => verdict
            .fields
            .get("category")
            .filter(|c| c.truthy())
            .map(|c| vec![vm2_jscompat::json::to_js_string(c)])
            .unwrap_or_default(),
    };
    if categories.iter().any(|c| eq_str(c, "nsfw")) || categories.len() >= 2 {
        return true;
    }
    match lowest_hit_score(verdict) {
        None => true,
        Some(score) => score < JEV_BAN_CONFIDENCE_FLOOR,
    }
}

pub const JEV_BAN_CONFIDENCE_FLOOR: f64 = 0.25;

fn lowest_hit_score(verdict: &Verdict) -> Option<f64> {
    let in_range = |n: f64| n.is_finite() && (0.0..=1.0).contains(&n);
    if let Some(Value::Array(hits)) = verdict.fields.get("hits") {
        let scores: Vec<f64> = hits
            .iter()
            .filter_map(|h| h.get("score"))
            .map(vm2_jscompat::json::to_number)
            .filter(|n| in_range(*n))
            .collect();
        if !scores.is_empty() {
            return scores.into_iter().reduce(f64::min);
        }
    }
    let raw = verdict
        .fields
        .get("score")
        .map_or(f64::NAN, vm2_jscompat::json::to_number);
    in_range(raw).then_some(raw)
}

fn effective_threshold(cfg: &GateConfig, step: &JudgeStep) -> f64 {
    if let Some(Value::Number(n)) = step.cfg.get("safety_threshold") {
        if n.is_finite() && (0.0..=1.0).contains(n) {
            return *n;
        }
    }
    cfg.jev.policy_line()
}

fn effective_block_if_below(cfg: &GateConfig, step: &JudgeStep) -> bool {
    match step.cfg.get("block_if_below") {
        Some(Value::Bool(b)) => *b,
        _ => cfg.jev.block_if_below,
    }
}

pub fn compute_jev_margin(verdict: &Verdict, threshold: f64, block_if_below: bool) -> Option<f64> {
    let in_range = |n: f64| n.is_finite() && (0.0..=1.0).contains(&n);
    let mut scores: Vec<f64> = verdict
        .scores
        .iter()
        .map(|(_, s)| *s)
        .filter(|s| in_range(*s))
        .collect();
    if scores.is_empty() {
        if let Some(Value::Array(hits)) = verdict.fields.get("hits") {
            scores.extend(
                hits.iter()
                    .filter_map(|h| h.get("score"))
                    .map(vm2_jscompat::json::to_number)
                    .filter(|n| in_range(*n)),
            );
        }
    }
    if scores.is_empty() {
        if let Some(raw) = verdict.fields.get("score") {
            let n = vm2_jscompat::json::to_number(raw);
            if in_range(n) {
                scores.push(n);
            }
        }
    }
    if scores.is_empty() {
        return None;
    }
    let margin = if block_if_below {
        let min_score = scores.into_iter().reduce(f64::min)?;
        min_score - threshold
    } else {
        let max_score = scores.into_iter().reduce(f64::max)?;
        threshold - max_score
    };
    margin.is_finite().then_some(margin)
}

pub const PREFIX_CLIPPED: &str = "prefix_clipped";
pub const PREFIX_UNVERIFIED: &str = "prefix_unverified";

pub fn after_judge(
    cfg: &GateConfig,
    req: &GateRequest,
    ectx: &EvalCtx,
    step: &JudgeStep,
    verdict: Verdict,
) -> Decision {
    let request_id = req.request_id.as_str();
    let rid = w(request_id);
    if let Some(scan) = verdict.population.as_ref() {
        return population_block(scan, request_id);
    }
    let doc_hash = sha256_js(&step.model_doc);
    let reason_is = |r: &str| verdict.reason().is_some_and(|x| eq_str(x, r));
    if reason_is("review_incomplete") {
        let e = review_incomplete_error(Some(&rid), step.deferred_tool_review);
        let keyword = if step.deferred_tool_review {
            "tool_evidence_incomplete"
        } else {
            "context_incomplete"
        };
        let mut d = block_base("jev", "jev", "policy_review_incomplete");
        d.error_message = Some(e.error_message.clone());
        d.error = Some(error_result(&e));
        d.intercept = Some(gate_verdict(false, "jev", &w(keyword), &[]));
        d.category = Some("review_incomplete".into());
        d.reason = Some(w("review_incomplete"));
        d.ban_device = Some(false);
        d.local_cooldown = Some(false);
        d.remember = Some(false);
        d.raw_verdict = Some(verdict);
        d.document_hash = Some(doc_hash);
        return d;
    }
    if eq_str(verdict.action(), "skipped") {
        return Decision {
            action: Action::Skipped,
            reason: verdict.reason().map(<[u16]>::to_vec),
            raw_verdict: Some(verdict),
            document_hash: Some(doc_hash),
            ..Decision::default()
        };
    }
    if step.deferred_tool_review
        && verdict.is_pass()
        && (!(reason_is("safe") || reason_is("replay")) || verdict.audit_unavailable())
    {
        return unavailable_primary(request_id);
    }
    let jev_margin = compute_jev_margin(
        &verdict,
        effective_threshold(cfg, step),
        effective_block_if_below(cfg, step),
    );
    if cfg.a.distill_official
        && req.official
        && verdict.is_block()
        && !(reason_is("unavailable") || verdict.audit_unavailable())
        && crate::a_jev_helper::distill_only_finding(&verdict.fields)
    {
        // Omit strike identity so distill-exempt passes are not cached in `passedAsks`.
        let mut d = Decision::pass("jev", &w("distill_official"));
        d.document_hash = Some(doc_hash);
        d.jev_margin = jev_margin;
        d.raw_verdict = Some(verdict);
        return d;
    }
    if verdict.is_block() {
        let mut error = error_result(&policy_block_error(Some(&rid)));
        let unavailable = reason_is("unavailable") || verdict.audit_unavailable();
        let detail = vm2_review::jev::errors::clean_detail(verdict.fields.get("detail"));
        if unavailable {
            let e = vm2_review::jev::errors::unavailable_block_error(
                Some(&rid),
                verdict.fields.get("detail"),
            );
            error = error_result(&e);
        }
        let category: JsString = match verdict.fields.get("category") {
            Some(c) if c.truthy() => vm2_jscompat::json::to_js_string(c),
            _ => w("safety"),
        };
        let borderline = !unavailable && !should_escalate_jev_ban(&verdict, cfg.jev.block_if_below);
        let base_msg = units(&error.message());
        let error_message = if unavailable {
            base_msg.clone()
        } else {
            let mut m = base_msg.clone();
            m.extend(w(": "));
            m.extend_from_slice(&category);
            if borderline {
                m.extend(w("（单次拦截，未达处罚置信线，不计违规）"));
            }
            m
        };
        let keyword = if unavailable {
            if vm2_jscompat::string::index_of(&detail, &w("工具证据"), 0).is_some() {
                w("tool_evidence_incomplete")
            } else {
                w("unavailable")
            }
        } else {
            category.clone()
        };
        let from_fallback = reason_is("fallback")
            || reason_is("fallback_replay")
            || matches!(verdict.fields.get("fallback"), Some(Value::Bool(true)));
        let block_by = if from_fallback { "jev_fallback" } else { "jev" };
        let mut d = block_base("jev", block_by, "policy_blocked");
        d.error = Some(error);
        d.error_message = Some(error_message);
        d.intercept = Some(gate_verdict(false, block_by, &keyword, &[]));
        d.category = Some(if unavailable {
            "unavailable".into()
        } else {
            lossy(&category)
        });
        d.device_id = Some(step.device_id.clone());
        d.fingerprint = Some(step.fingerprint.clone());
        d.signature = Some(step.signature.clone());
        d.model = Some(step.model.clone());
        d.preview = Some(step.preview.clone());
        d.ban_device = Some(!ectx.enforce_mode && !unavailable && !borderline);
        d.local_cooldown = Some(ectx.enforce_mode && !unavailable && !borderline);
        if borderline {
            d.strike_skip = Some("borderline_score".into());
            let mut det = Object::new();
            det.set("ban_skipped", Value::str("borderline_score"));
            d.error_details = Some(Value::Object(det));
        }
        d.strike = Some(step.strike.clone());
        d.remember = Some(false);
        d.reason = Some(if unavailable {
            w(if ectx.enforce_mode {
                "unavailable"
            } else {
                "jev:unavailable"
            })
        } else {
            let mut r = w("jev:");
            r.extend_from_slice(&category);
            r
        });
        d.raw_verdict = Some(verdict);
        d.document_hash = Some(doc_hash);
        if !unavailable {
            d.jev_margin = jev_margin;
        }
        return d;
    }
    let by = if reason_is("fallback_safe")
        || reason_is("fallback_replay")
        || (reason_is("replay")
            && matches!(verdict.fields.get("fallback"), Some(Value::Bool(true))))
    {
        "jev_fallback"
    } else if reason_is("safe") || reason_is("replay") {
        "jev"
    } else if reason_is("user_empty") {
        "user-empty"
    } else if reason_is("skip") {
        if step.scanned { "regex" } else { "unchecked" }
    } else {
        "fail-open"
    };
    let keyword: JsString = if reason_is("unavailable") {
        match verdict.fields.get("detail") {
            Some(v) if v.truthy() => vm2_jscompat::json::to_js_string(v),
            _ => Vec::new(),
        }
    } else if let Some(r) = [PREFIX_CLIPPED, PREFIX_UNVERIFIED]
        .into_iter()
        .find(|r| reason_is(r))
    {
        w(r)
    } else {
        Vec::new()
    };
    let mut d = Decision::pass(by, &keyword);
    d.document_hash = Some(doc_hash);
    if by == "jev" || by == "jev_fallback" {
        d.strike = Some(step.strike.clone());
        d.jev_margin = jev_margin;
    }
    if by == "jev" && verdict.judge_provider == Some(vm2_review::jev::config::SAFE_JEV_PROVIDER) {
        d.safe_jev_pass = Some(crate::decision::SafeJevPassContext {
            judge_request_id: verdict.judge_request_id.clone(),
        });
    }
    d.raw_verdict = Some(verdict);
    d
}

pub fn clean(text: &[u16]) -> JsString {
    trim(&collapse_space(text)).to_vec()
}

pub fn is_policy_document(text: &[u16]) -> bool {
    read_policy_document(text).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm2_review::distill::DistillRules;
    use vm2_review::jev::builtins::JevBuiltins;
    use vm2_review::jev::verdict::Hit;
    use vm2_risk::policy::refusal_guard_policy;

    fn test_step(
        threshold: f64,
        block_if_below: bool,
    ) -> (std::sync::Arc<GateConfig>, GateRequest, EvalCtx, JudgeStep) {
        let builtins = JevBuiltins::fallback_graceful();
        let jev_val = vm2_jscompat::json::parse(&format!(
            r#"{{"enabled":true,"safety_threshold":{threshold},"block_if_below":{block_if_below}}}"#
        ))
        .unwrap();
        let distill = DistillRules::factory(&Value::Null);
        let policy = refusal_guard_policy(None, &|_| None);
        let cfg = GateConfig::new(&builtins, Some(&jev_val), None, &distill, policy, None);
        let inbound = vm2_jscompat::json::parse(
            r#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hello"}]}"#,
        )
        .unwrap();
        let req = GateRequest::new(inbound, "req-margin-1");
        let ectx = EvalCtx {
            enforce_mode: false,
            document_override: None,
            document_object: None,
            shadow_inputs: None,
            jev_cfg: jev_val.clone(),
        };
        let step = JudgeStep {
            model_doc: w("hello"),
            cfg: jev_val,
            deferred_tool_review: false,
            scanned: true,
            device_id: String::new(),
            fingerprint: String::new(),
            signature: None,
            model: Value::str("claude-sonnet-4-6"),
            preview: Vec::new(),
            strike: None,
            prepared: None,
        };
        (cfg, req, ectx, step)
    }

    #[test]
    fn after_judge_exposes_jev_margin_for_forward_and_reverse_scoring() {
        let (cfg, req, ectx, step) = test_step(0.5, true);
        let pass_verdict = Verdict::decided(&[], vec![(w("nsfw"), 0.92), (w("abuse"), 0.58)]);
        let pass_dec = after_judge(&cfg, &req, &ectx, &step, pass_verdict);
        assert!(pass_dec.is_pass());
        let margin = pass_dec.jev_margin.expect("margin present on pass");
        assert!((margin - 0.08).abs() < 1e-9, "got {margin}");

        let hit = Hit {
            category: w("abuse"),
            score: 0.2,
        };
        let block_verdict = Verdict::decided(&[hit], vec![(w("nsfw"), 0.95), (w("abuse"), 0.2)]);
        let block_dec = after_judge(&cfg, &req, &ectx, &step, block_verdict);
        assert!(block_dec.is_block());
        let b_margin = block_dec.jev_margin.expect("margin present on block");
        assert!((b_margin - (-0.3)).abs() < 1e-9, "got {b_margin}");

        let unavail_dec = after_judge(&cfg, &req, &ectx, &step, Verdict::unavailable(true, &[]));
        assert_eq!(unavail_dec.jev_margin, None);

        let (rev_cfg, rev_req, rev_ectx, rev_step) = test_step(0.5, false);
        let rev_pass = Verdict::decided(&[], vec![(w("nsfw"), 0.10), (w("abuse"), 0.42)]);
        let rev_dec = after_judge(&rev_cfg, &rev_req, &rev_ectx, &rev_step, rev_pass);
        assert!(rev_dec.is_pass());
        let r_margin = rev_dec.jev_margin.expect("margin present on reverse pass");
        assert!((r_margin - 0.08).abs() < 1e-9, "got {r_margin}");
    }

    #[test]
    fn after_judge_maps_user_empty_without_fail_open_mislabeling() {
        let (cfg, req, ectx, step) = test_step(0.5, true);

        let empty_dec = after_judge(&cfg, &req, &ectx, &step, Verdict::pass("user_empty"));
        assert!(empty_dec.is_pass());
        let empty_json = vm2_jscompat::string::lossy(empty_dec.intercept.as_deref().unwrap());
        assert_eq!(
            empty_json,
            r#"{"kind":"pass","by":"user-empty","keyword":"","rule":""}"#
        );

        let unavail_dec = after_judge(&cfg, &req, &ectx, &step, Verdict::unavailable(true, &[]));
        assert!(unavail_dec.is_pass());
        let unavail_json = vm2_jscompat::string::lossy(unavail_dec.intercept.as_deref().unwrap());
        assert_eq!(
            unavail_json,
            r#"{"kind":"pass","by":"fail-open","keyword":"","rule":""}"#
        );
    }
}
