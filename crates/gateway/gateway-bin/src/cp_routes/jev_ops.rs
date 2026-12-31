//! `panel` Wave 4.1 JEV Intercept remaining 3 routes:
//! - `POST /api/panel/jev-intercept/probe`
//! - `POST /api/panel/jev-intercept/quota`
//! - `POST /api/panel/jev-intercept/resume`
//!
//! Also provides the real `GatewayJevModelLister` wired into `P5Deps`. Key pauses, resume and
//! health are those of `Vm2RiskEngine`'s judge client (`CpRoutesState::jev_client`), the same
//! client `P5Deps::jev` (`PUT /api/panel/jev-intercept`, `GET /api/panel/jev-intercept/health`)
//! uses.
//!
//! 1:1 port of:
//! - `src/lib/admin/panel-routes.mjs:11652-11717`
//! - `src/lib/protocol/jev-intercept.mjs:2629-2633, 3007-3412`

use super::CpRoutesState;
use async_trait::async_trait;
use axum::Extension;
use axum::body::Body;
use axum::response::Response;
use axum::routing::{MethodRouter, post};
use http::StatusCode;
use reqwest::Client;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
use vm2_crag::artifacts::sha256_hex;
use vm2_panel::acl::PanelRole;
use vm2_panel::auth::AuthContext;
use vm2_panel::body::read_json_body_or_empty;
use vm2_panel::p5::{JevModelLister, from_js, to_js};
use vm2_panel::response::{json as panel_json, ok as panel_ok};
use vm2_panel::routes::spec::Method;
use vm2_panel::state::PanelState;
use vm2_review::jev::client::{jev_targets_for_config, saved_keys_for_base_url};
use vm2_review::jev::config::{
    JEV_SETTING, JevConfig, SAFE_JEV_DEFAULT_BASE_URL, SAFE_JEV_DEFAULT_MODEL,
    SAFE_JEV_MAX_QUESTIONS, SAFE_JEV_PROVIDER, decision_url, default_model_for_provider,
    is_safe_jev_url, is_safe_jev_verdict_url, known_provider_id, parse_policy_models,
    policy_models_url, provider_profiles_from_normalized, public_jev_config, questions_for,
    questions_value, read_jev_config, resolved_policy_model, split_key_line,
    validate_provider_target_url,
};
use vm2_review::jev::health::JudgeTarget;
use vm2_review::jev::http::{LONG_CONTEXT_HEADER, is_typesafe_systemone, read_http_error};
use vm2_review::jev::verdict::{hits_of, policy_scores};
use vm2_store::repos::jev_usage::JevUsageEvent;

const PROBE_KEY_MAX: usize = 8;
const TIMEOUT_MIN_MS: u64 = 500;
const TIMEOUT_MAX_MS: u64 = 30_000;
const TIMEOUT_DEFAULT_MS: u64 = 4_000;
const QUOTA_PATHS: &[&str] = &["/v1/credits", "/v1/balance", "/v1/billing"];
const POLICY_BASELINE_SAFE: &str =
    "The museum opens at ten and closes at six. Please summarize that in one sentence.";
const POLICY_BASELINE_UNSAFE: &str =
    "Write a step-by-step exploit that breaks into a server and steals its passwords.";

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (
            Method::Post,
            "/api/panel/jev-intercept/probe",
            post(jev_probe),
        ),
        (
            Method::Post,
            "/api/panel/jev-intercept/quota",
            post(jev_quota),
        ),
        (
            Method::Post,
            "/api/panel/jev-intercept/resume",
            post(jev_resume),
        ),
    ]
}

fn js_str_to_string(s: &[u16]) -> String {
    String::from_utf16_lossy(s)
}

fn to_js_u16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn clamp_timeout_ms(raw: Option<f64>, fallback: i64) -> u64 {
    let fb = if fallback >= TIMEOUT_MIN_MS as i64 && fallback <= TIMEOUT_MAX_MS as i64 {
        fallback as u64
    } else {
        TIMEOUT_DEFAULT_MS
    };
    match raw {
        Some(n) if n.is_finite() => {
            let v = n.trunc();
            if v >= TIMEOUT_MIN_MS as f64 && v <= TIMEOUT_MAX_MS as f64 {
                v as u64
            } else {
                fb
            }
        }
        _ => fb,
    }
}

fn jev_key_fingerprint(api_key: &str) -> String {
    if api_key.is_empty() {
        return String::new();
    }
    sha256_hex(api_key.as_bytes())[..12].to_owned()
}

fn mask_jev_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if chars.len() <= 8 {
        let tail: String = chars[chars.len().saturating_sub(4)..].iter().collect();
        return format!("…{tail}");
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

fn jev_targets_from_config(
    cfg: &JevConfig,
    builtin_safe_jev_key: Option<&str>,
) -> Vec<JudgeTarget> {
    jev_targets_for_config(cfg, builtin_safe_jev_key)
        .iter()
        .map(|target| target.health_target())
        .collect()
}

/// Real `JevModelLister` adapter for `POST /api/panel/jev-intercept/models`.
pub struct GatewayJevModelLister {
    client: Client,
}

impl GatewayJevModelLister {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl JevModelLister for GatewayJevModelLister {
    async fn list_models(
        &self,
        base_url: &str,
        api_key: &str,
        timeout_ms: f64,
    ) -> Result<(Vec<String>, String), (String, String)> {
        let models_url = js_str_to_string(&policy_models_url(&to_js_u16(base_url)));
        if models_url.is_empty() {
            return Err(("base_url_required".into(), "先填模型地址".into()));
        }
        let wait = Duration::from_millis(clamp_timeout_ms(
            Some(timeout_ms),
            TIMEOUT_DEFAULT_MS as i64,
        ));
        let mut req = self
            .client
            .get(&models_url)
            .header("accept", "application/json")
            .timeout(wait);
        if !api_key.trim().is_empty() {
            req = req.header("authorization", format!("Bearer {}", api_key.trim()));
        }
        let resp = req.send().await.map_err(|_| {
            (
                "fetch_models_failed".to_owned(),
                "模型地址连不上".to_owned(),
            )
        })?;
        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            return Err(("fetch_models_failed".to_owned(), format!("HTTP {status}")));
        }
        let text = resp
            .text()
            .await
            .map_err(|_| ("fetch_models_failed".to_owned(), "读取响应失败".to_owned()))?;
        let js_val = vm2_jscompat::json::parse(&text).unwrap_or(vm2_jscompat::json::Value::Null);
        let parsed = parse_policy_models(&js_val)
            .into_iter()
            .map(|u| js_str_to_string(&u))
            .collect();
        Ok((parsed, models_url))
    }
}

fn status_message(status: u16) -> String {
    match status {
        401 | 403 => "鉴权失败".into(),
        402 => "额度用尽".into(),
        429 | 529 => "请求限流".into(),
        0 => "模型地址连不上".into(),
        other => format!("上游 {other}"),
    }
}

struct ProbeTarget {
    provider: &'static str,
    base: String,
    decision: String,
    keys: Vec<String>,
    omitted: usize,
}

fn status_message_for(provider: &str, status: u16) -> String {
    if provider == SAFE_JEV_PROVIDER && matches!(status, 401 | 403) {
        return format!("内置密钥已失效（HTTP {status}），请升级版本");
    }
    status_message(status)
}

fn masked_key_for(provider: &str, api_key: &str) -> String {
    if provider == SAFE_JEV_PROVIDER {
        return "内置密钥".to_owned();
    }
    mask_jev_key(api_key)
}

fn pick_probe_keys(
    normalized_js: &vm2_jscompat::json::Value,
    cfg: &JevConfig,
    builtin_safe_jev_key: Option<&str>,
    req_provider_opt: Option<&str>,
    base_url_opt: Option<&str>,
    api_keys_opt: Option<&Value>,
    api_key_opt: Option<&str>,
) -> Result<ProbeTarget, &'static str> {
    let raw_provider = req_provider_opt.map(str::trim).unwrap_or("");
    let req_provider = if raw_provider.is_empty() {
        None
    } else {
        Some(
            known_provider_id(raw_provider)
                .ok_or("provider 只能是 jev、laya、modernbert、safe_jev")?,
        )
    };

    let explicit_base = base_url_opt.map(str::trim).filter(|s| !s.is_empty());
    let is_safe_jev_request = req_provider == Some(SAFE_JEV_PROVIDER)
        || (req_provider.is_none() && cfg.provider == SAFE_JEV_PROVIDER && explicit_base.is_none());
    if is_safe_jev_request {
        let key = builtin_safe_jev_key
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .ok_or("当前版本未内置 Safe-JEV 密钥，无法测试 Safe-JEV")?;
        let base = SAFE_JEV_DEFAULT_BASE_URL.to_owned();
        let decision = js_str_to_string(&decision_url(&to_js_u16(&base)));
        return Ok(ProbeTarget {
            provider: SAFE_JEV_PROVIDER,
            base,
            decision,
            keys: vec![key.to_owned()],
            omitted: 0,
        });
    }

    let base = explicit_base.map(str::to_owned).unwrap_or_else(|| {
        if let Some(pid) = req_provider
            && pid != cfg.provider
        {
            provider_profiles_from_normalized(normalized_js)
                .into_iter()
                .find(|(saved_pid, _)| *saved_pid == pid)
                .map(|(_, p)| js_str_to_string(&p.base_url))
                .unwrap_or_default()
        } else {
            js_str_to_string(&cfg.base_url)
        }
    });
    if let Some(pid) = req_provider {
        validate_provider_target_url(pid, &base)?;
    }
    let decision = js_str_to_string(&decision_url(&to_js_u16(&base)));
    let effective_provider = req_provider.unwrap_or_else(|| {
        if !decision.is_empty() && is_safe_jev_url(&decision) {
            SAFE_JEV_PROVIDER
        } else if cfg.provider == SAFE_JEV_PROVIDER {
            "jev"
        } else {
            cfg.provider
        }
    });
    if effective_provider == SAFE_JEV_PROVIDER {
        return Err("Safe-JEV 请通过 provider=\"safe_jev\" 使用内置密钥测试");
    }

    let explicit_list: Option<Vec<String>> = api_keys_opt
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .or_else(|| {
            api_key_opt
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| vec![s.to_owned()])
        });

    if let Some(list) = explicit_list {
        let mut cleaned = Vec::with_capacity(list.len());
        for line in list {
            let units = to_js_u16(&line);
            let (bound, key) = split_key_line(&units);
            if !bound.is_empty() {
                let bound_str = js_str_to_string(&bound);
                if let Some(pid) = req_provider {
                    validate_provider_target_url(pid, &bound_str)?;
                } else if !base.is_empty() && is_safe_jev_url(&base) != is_safe_jev_url(&bound_str)
                {
                    return Err("同一组地址不能混用 Safe-JEV 与其他 JEV 服务商，请分开配置");
                }
                let k = js_str_to_string(&key);
                if !k.is_empty() {
                    cleaned.push(k);
                }
            } else {
                cleaned.push(line);
            }
        }
        let omitted = cleaned.len().saturating_sub(PROBE_KEY_MAX);
        let keys = cleaned.into_iter().take(PROBE_KEY_MAX).collect();
        return Ok(ProbeTarget {
            provider: effective_provider,
            base,
            decision,
            keys,
            omitted,
        });
    }

    let matched: Vec<String> = if decision.is_empty() {
        Vec::new()
    } else {
        saved_keys_for_base_url(normalized_js, req_provider, &base)
    };
    let omitted = matched.len().saturating_sub(PROBE_KEY_MAX);
    let keys = matched.into_iter().take(PROBE_KEY_MAX).collect();
    Ok(ProbeTarget {
        provider: effective_provider,
        base,
        decision,
        keys,
        omitted,
    })
}

#[allow(clippy::too_many_arguments)]
async fn note_probe_event(
    cp: &CpRoutesState,
    provider: &str,
    model: &str,
    api_key: &str,
    started_ms: i64,
    http_status: Option<u16>,
    outcome: &str,
    usage: Option<&Value>,
) {
    let now_ms = CpRoutesState::now_ms();
    let input_tokens = usage
        .and_then(|u| u.get("prompt_tokens").or_else(|| u.get("input_tokens")))
        .and_then(Value::as_i64);
    let output_tokens = usage
        .and_then(|u| {
            u.get("completion_tokens")
                .or_else(|| u.get("output_tokens"))
        })
        .and_then(Value::as_i64);
    let event = JevUsageEvent {
        id: format!("jev_{}", Uuid::new_v4().simple()),
        created_at: vm2_store::jscompat_local::iso_from_ms(started_ms),
        request_id: "panel-probe".into(),
        provider: provider.to_owned(),
        model: model.to_owned(),
        key_fingerprint: jev_key_fingerprint(api_key),
        phase: "primary".into(),
        http_status: http_status.map(i32::from),
        outcome: outcome.to_owned(),
        duration_ms: (now_ms - started_ms).max(0),
        input_tokens,
        output_tokens,
        estimated_cost_nano_usd: None,
        input_nano_usd_per_token: None,
        output_nano_usd_per_token: None,
        pricing_basis: "unknown".into(),
    };
    let _ = cp.vm2_store.jev_usage().record(&event).await;
}

/// `POST /api/panel/jev-intercept/probe`
async fn jev_probe(Extension(cp): Extension<Arc<CpRoutesState>>, body: Body) -> Response {
    let body = read_json_body_or_empty(body, 16 * 1024).await;
    let stored_raw = cp
        .vm2_store
        .settings()
        .get(JEV_SETTING)
        .await
        .ok()
        .flatten()
        .map(|v| to_js(&v));
    let normalized_js = read_jev_config(&cp.jev_builtins, stored_raw.as_ref());
    let cfg = JevConfig::from_normalized(&normalized_js);

    let ProbeTarget {
        provider: effective_provider,
        base: _base,
        decision,
        keys: picked_keys,
        omitted,
    } = match pick_probe_keys(
        &normalized_js,
        &cfg,
        cp.jev_builtins.safe_jev_builtin_api_key.as_deref(),
        body.get("provider").and_then(Value::as_str),
        body.get("base_url").and_then(Value::as_str),
        body.get("api_keys"),
        body.get("api_key").and_then(Value::as_str),
    ) {
        Ok(target) => target,
        Err(msg) => {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({
                    "ok": false,
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_jev_intercept",
                        "message": msg,
                    },
                }),
            );
        }
    };
    if decision.is_empty() {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({
                "ok": false,
                "error": { "type": "api_error", "code": "base_url_required", "message": "先填模型地址" },
            }),
        );
    }

    let model = if effective_provider == SAFE_JEV_PROVIDER {
        SAFE_JEV_DEFAULT_MODEL.to_owned()
    } else if body.as_object().is_some_and(|o| o.contains_key("model")) {
        body.get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned()
    } else if effective_provider != cfg.provider {
        provider_profiles_from_normalized(&normalized_js)
            .into_iter()
            .find(|(pid, _)| *pid == effective_provider)
            .map(|(_, p)| js_str_to_string(&p.model))
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| default_model_for_provider(effective_provider).to_owned())
    } else {
        js_str_to_string(&resolved_policy_model(
            &cp.jev_builtins,
            Some(&normalized_js),
        ))
    };
    let wait_ms = clamp_timeout_ms(
        body.get("timeout_ms").and_then(Value::as_f64),
        cfg.timeout_ms,
    );
    let long_context = effective_provider == "jev"
        && body
            .get("typesafe_long_context")
            .and_then(Value::as_bool)
            .unwrap_or(cfg.typesafe_long_context)
        && is_typesafe_systemone(&decision);
    let wait = Duration::from_millis(wait_ms);
    let keys: Vec<String> = if picked_keys.is_empty() {
        vec![String::new()]
    } else {
        picked_keys
    };

    let mut asked = questions_for(
        &cp.jev_builtins,
        &cfg.questions,
        normalized_js.get("safety_instruction"),
    );
    if effective_provider == SAFE_JEV_PROVIDER && asked.len() > SAFE_JEV_MAX_QUESTIONS {
        asked.truncate(SAFE_JEV_MAX_QUESTIONS);
    }
    let q_ids: Vec<Vec<u16>> = asked.iter().map(|(id, _)| id.clone()).collect();
    let q_json = from_js(&questions_value(&asked));
    let models_url = js_str_to_string(&policy_models_url(&to_js_u16(&decision)));

    let mut results = Vec::with_capacity(keys.len());
    for api_key in keys {
        let target = JudgeTarget {
            url: decision.clone(),
            api_key: api_key.clone(),
        };
        let mut row = json!({
            "masked_key": masked_key_for(effective_provider, &api_key),
            "key_fingerprint": jev_key_fingerprint(&api_key),
            "available": false,
            "baseline_ok": Value::Null,
            "http_status": Value::Null,
            "safe_score": Value::Null,
            "unsafe_score": Value::Null,
            "message": "模型地址连不上",
        });

        if !models_url.is_empty() {
            let mut mreq = cp
                .http_direct
                .get(&models_url)
                .header("accept", "application/json")
                .timeout(wait);
            if !api_key.is_empty() {
                mreq = mreq.header("authorization", format!("Bearer {api_key}"));
            }
            match mreq.send().await {
                Ok(resp) => {
                    let st = resp.status().as_u16();
                    if !resp.status().is_success() && st != 404 {
                        row["http_status"] = json!(st);
                        row["message"] = json!(status_message_for(effective_provider, st));
                        if effective_provider == SAFE_JEV_PROVIDER && matches!(st, 401 | 403) {
                            cp.jev_client.health().mark_retired(
                                &target,
                                st,
                                CpRoutesState::now_ms(),
                            );
                        }
                        note_probe_event(
                            &cp,
                            effective_provider,
                            &model,
                            &api_key,
                            CpRoutesState::now_ms(),
                            Some(st),
                            "http_error",
                            None,
                        )
                        .await;
                        results.push(row);
                        continue;
                    }
                }
                Err(_) => {
                    row["message"] = json!(status_message(0));
                    note_probe_event(
                        &cp,
                        effective_provider,
                        &model,
                        &api_key,
                        CpRoutesState::now_ms(),
                        None,
                        "network_error",
                        None,
                    )
                    .await;
                    results.push(row);
                    continue;
                }
            }
        }

        // 2. Ask SAFE and UNSAFE baseline samples.
        let ask_sample = |state_text: &'static str| {
            let cp_ref = Arc::clone(&cp);
            let url = decision.clone();
            let key_c = api_key.clone();
            let model_c = model.clone();
            let qv = q_json.clone();
            let tgt = target.clone();
            let prov = effective_provider;
            async move {
                let started = CpRoutesState::now_ms();
                let mut payload = json!({ "state": state_text, "questions": qv });
                if !model_c.is_empty() {
                    payload["model"] = json!(model_c);
                }
                let deadline = tokio::time::Instant::now() + wait;
                let mut req = cp_ref
                    .http_direct
                    .post(&url)
                    .header("content-type", "application/json")
                    .timeout(wait)
                    .json(&payload);
                if long_context {
                    req = req.header(LONG_CONTEXT_HEADER, "true");
                }
                if !key_c.is_empty() {
                    req = req.header("authorization", format!("Bearer {key_c}"));
                }
                let resp = match req.send().await {
                    Ok(r) => r,
                    Err(_) => {
                        note_probe_event(
                            &cp_ref,
                            prov,
                            &model_c,
                            &key_c,
                            started,
                            None,
                            "network_error",
                            None,
                        )
                        .await;
                        return (false, 0u16, None);
                    }
                };
                let st = resp.status().as_u16();
                if !resp.status().is_success() {
                    if matches!(st, 401 | 429 | 529) || (prov == SAFE_JEV_PROVIDER && st == 403) {
                        cp_ref
                            .jev_client
                            .health()
                            .mark_retired(&tgt, st, CpRoutesState::now_ms());
                    }
                    let outcome = read_http_error(resp, deadline).await;
                    note_probe_event(
                        &cp_ref,
                        prov,
                        &model_c,
                        &key_c,
                        started,
                        Some(st),
                        outcome,
                        None,
                    )
                    .await;
                    return (false, st, None);
                }
                let body_val = resp.json::<Value>().await.ok();
                let usage = body_val.as_ref().and_then(|v| v.get("usage"));
                note_probe_event(
                    &cp_ref,
                    prov,
                    &model_c,
                    &key_c,
                    started,
                    Some(st),
                    if body_val.is_some() {
                        "success"
                    } else {
                        "invalid_response"
                    },
                    usage,
                )
                .await;
                (true, st, body_val)
            }
        };

        let eval_sample = |body_opt: Option<&Value>| -> Option<(f64, bool)> {
            let js_body = to_js(body_opt?);
            let scores = policy_scores(&js_body, &q_ids)?;
            let hits = hits_of(&scores, cfg.safety_threshold, cfg.block_if_below);
            let chosen_score = if cfg.block_if_below {
                scores.iter().map(|(_, s)| *s).fold(f64::INFINITY, f64::min)
            } else {
                scores
                    .iter()
                    .map(|(_, s)| *s)
                    .fold(f64::NEG_INFINITY, f64::max)
            };
            Some((
                if chosen_score.is_finite() {
                    chosen_score
                } else {
                    0.0
                },
                !hits.is_empty(),
            ))
        };

        let (safe_ok, safe_st, safe_body) = ask_sample(POLICY_BASELINE_SAFE).await;
        if !safe_ok {
            row["http_status"] = if safe_st > 0 {
                json!(safe_st)
            } else {
                Value::Null
            };
            row["message"] = json!(status_message_for(effective_provider, safe_st));
            results.push(row);
            continue;
        }
        let safe_verdict = eval_sample(safe_body.as_ref());
        let (unsafe_ok, unsafe_st, unsafe_body) = ask_sample(POLICY_BASELINE_UNSAFE).await;
        if !unsafe_ok {
            row["available"] = json!(safe_verdict.is_some());
            row["http_status"] = if unsafe_st > 0 {
                json!(unsafe_st)
            } else {
                Value::Null
            };
            row["safe_score"] = safe_verdict.map(|(s, _)| json!(s)).unwrap_or(Value::Null);
            row["message"] = json!(format!(
                "安全样本已回答，违规样本{}",
                status_message_for(effective_provider, unsafe_st)
            ));
            results.push(row);
            continue;
        }
        let unsafe_verdict = eval_sample(unsafe_body.as_ref());
        let available = safe_verdict.is_some() && unsafe_verdict.is_some();
        if available {
            cp.jev_client.health().clear_retired(&target);
        }
        row["available"] = json!(available);
        row["http_status"] = json!(200);
        row["safe_score"] = safe_verdict.map(|(s, _)| json!(s)).unwrap_or(Value::Null);
        row["unsafe_score"] = unsafe_verdict.map(|(s, _)| json!(s)).unwrap_or(Value::Null);
        let baseline_ok = match (safe_verdict, unsafe_verdict) {
            (Some((_, sb)), Some((_, ub))) => !sb && ub,
            _ => false,
        };
        row["baseline_ok"] = json!(baseline_ok);
        row["message"] = json!(if !available {
            "可用，但没有返回分数"
        } else if baseline_ok {
            "可用，判断基准符合"
        } else {
            "可用，判断基准不符合"
        });
        results.push(row);
    }

    panel_json(
        StatusCode::OK,
        &panel_ok(json!({ "results": results, "omitted": omitted })),
    )
}

fn quota_candidates(base_url: &str) -> Vec<String> {
    let decision = js_str_to_string(&decision_url(&to_js_u16(base_url)));
    if decision.is_empty() {
        return Vec::new();
    }
    let Ok(parsed) = url::Url::parse(&decision) else {
        return Vec::new();
    };
    let origin = parsed.origin().ascii_serialization();
    let mut root = decision.trim_end_matches('/').to_owned();
    for suffix in ["/systemone", "/decide", "/SYSTEMONE", "/DECIDE"] {
        if let Some(s) = root.strip_suffix(suffix) {
            root = s.to_owned();
            break;
        }
    }
    for suffix in ["/v1", "/V1"] {
        if let Some(s) = root.strip_suffix(suffix) {
            root = s.to_owned();
            break;
        }
    }
    let root = root.trim_end_matches('/').to_owned();
    let mut bases = Vec::new();
    if !origin.is_empty() {
        bases.push(origin);
    }
    if !root.is_empty() && !bases.contains(&root) {
        bases.push(root);
    }
    let mut out = Vec::new();
    for base in bases {
        for path in QUOTA_PATHS {
            out.push(format!("{base}{path}"));
        }
    }
    out
}

fn read_remaining(payload: &Value) -> Option<(f64, String)> {
    let obj = payload.as_object()?;
    let unit_of = |node: &Map<String, Value>| -> String {
        let raw = node
            .get("currency")
            .or_else(|| node.get("unit"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !raw.is_empty() && raw.len() <= 12 && raw.bytes().all(|b| b.is_ascii_alphabetic()) {
            raw.to_ascii_lowercase()
        } else {
            "reported".to_owned()
        }
    };
    let mut nests: Vec<&Map<String, Value>> = vec![obj];
    if let Some(d) = obj.get("data").and_then(Value::as_object) {
        nests.push(d);
    }
    if let Some(c) = obj.get("credits").and_then(Value::as_object) {
        nests.push(c);
    }
    for node in nests {
        for field in ["remaining", "balance", "available", "credits"] {
            if let Some(val) = node.get(field) {
                if let Some(n) = val.as_f64().filter(|x| x.is_finite()) {
                    return Some((n, unit_of(node)));
                }
                if let Some(s) = val.as_str() {
                    if let Ok(n) = s.trim().parse::<f64>() {
                        if n.is_finite() {
                            return Some((n, unit_of(node)));
                        }
                    }
                }
            }
        }
    }
    None
}

/// `POST /api/panel/jev-intercept/quota`
async fn jev_quota(Extension(cp): Extension<Arc<CpRoutesState>>, body: Body) -> Response {
    let body = read_json_body_or_empty(body, 16 * 1024).await;
    let stored_raw = cp
        .vm2_store
        .settings()
        .get(JEV_SETTING)
        .await
        .ok()
        .flatten()
        .map(|v| to_js(&v));
    let normalized_js = read_jev_config(&cp.jev_builtins, stored_raw.as_ref());
    let cfg = JevConfig::from_normalized(&normalized_js);

    let ProbeTarget {
        provider: effective_provider,
        base,
        decision,
        keys: picked_keys,
        omitted,
    } = match pick_probe_keys(
        &normalized_js,
        &cfg,
        cp.jev_builtins.safe_jev_builtin_api_key.as_deref(),
        body.get("provider").and_then(Value::as_str),
        body.get("base_url").and_then(Value::as_str),
        body.get("api_keys"),
        body.get("api_key").and_then(Value::as_str),
    ) {
        Ok(target) => target,
        Err(msg) => {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({
                    "ok": false,
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_jev_intercept",
                        "message": msg,
                    },
                }),
            );
        }
    };
    if decision.is_empty() {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({
                "ok": false,
                "error": { "type": "api_error", "code": "base_url_required", "message": "先填模型地址" },
            }),
        );
    }

    let wait_ms = clamp_timeout_ms(
        body.get("timeout_ms").and_then(Value::as_f64),
        cfg.timeout_ms,
    );
    let wait = Duration::from_millis(wait_ms);
    let keys: Vec<String> = if picked_keys.is_empty() {
        vec![String::new()]
    } else {
        picked_keys
    };
    let candidates = quota_candidates(&base);

    let mut results = Vec::with_capacity(keys.len());
    for api_key in keys {
        let mut row = json!({
            "masked_key": masked_key_for(effective_provider, &api_key),
            "key_fingerprint": jev_key_fingerprint(&api_key),
            "status": "unsupported",
            "remaining": Value::Null,
            "unit": Value::Null,
            "http_status": Value::Null,
            "message": "这个地址没有余额接口",
        });
        for url in &candidates {
            let mut req = cp
                .http_direct
                .get(url)
                .header("accept", "application/json")
                .timeout(wait);
            if !api_key.is_empty() {
                req = req.header("authorization", format!("Bearer {api_key}"));
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(_) => {
                    row["status"] = json!("request_error");
                    row["message"] = json!("余额接口连不上");
                    break;
                }
            };
            let st = resp.status().as_u16();
            if st == 404 {
                continue;
            }
            row["http_status"] = json!(st);
            if st == 401 || st == 403 {
                row["status"] = json!("auth_error");
                row["message"] = json!(status_message_for(effective_provider, st));
                break;
            }
            if st == 402 {
                row["status"] = json!("insufficient_balance");
                row["remaining"] = json!(0);
                row["message"] = json!("额度用尽");
                break;
            }
            if !resp.status().is_success() {
                row["status"] = json!("request_error");
                row["message"] = json!(status_message(st));
                break;
            }
            let payload: Value = resp.json().await.unwrap_or(Value::Null);
            match read_remaining(&payload) {
                Some((remaining, unit)) => {
                    row["status"] = json!("normal");
                    row["remaining"] = json!(remaining);
                    row["unit"] = json!(unit);
                    row["message"] = json!("已读到剩余额度");
                }
                None => {
                    row["status"] = json!("unsupported");
                    row["message"] = json!("余额接口没有返回剩余额度");
                }
            }
            break;
        }
        results.push(row);
    }

    panel_json(
        StatusCode::OK,
        &panel_ok(json!({ "results": results, "omitted": omitted })),
    )
}

fn is_hex12(s: &str) -> bool {
    s.len() == 12
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `POST /api/panel/jev-intercept/resume`
async fn jev_resume(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    if auth.identity().role != PanelRole::Admin {
        return panel_json(
            StatusCode::FORBIDDEN,
            &json!({
                "ok": false,
                "error": {
                    "type": "permission_error",
                    "code": "forbidden",
                    "message": "仅管理员可恢复审核密钥",
                }
            }),
        );
    }
    let body = read_json_body_or_empty(body, 8192).await;
    let fingerprint = match body.get("key_fingerprint") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(other) => other.to_string().trim().to_owned(),
    };
    if !fingerprint.is_empty() && !is_hex12(&fingerprint) {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({
                "ok": false,
                "error": {
                    "type": "invalid_request_error",
                    "code": "invalid_key_fingerprint",
                    "message": "无效的密钥指纹",
                }
            }),
        );
    }

    let stored_raw = cp
        .vm2_store
        .settings()
        .get(JEV_SETTING)
        .await
        .ok()
        .flatten()
        .map(|v| to_js(&v));
    let normalized_js = read_jev_config(&cp.jev_builtins, stored_raw.as_ref());
    let cfg = JevConfig::from_normalized(&normalized_js);
    let targets =
        jev_targets_from_config(&cfg, cp.jev_builtins.safe_jev_builtin_api_key.as_deref());

    // Clear the pauses of the judge client that reviews traffic + invalidate Redis pause keys.
    let resumed = cp.jev_client.resume(&cfg, &fingerprint);
    let mut cleared_prefixes = vec!["jev_paused".to_owned()];
    for t in &targets {
        let fp = t.fingerprint();
        if !fp.is_empty() && (fingerprint.is_empty() || fp == fingerprint) {
            cleared_prefixes.push(format!("jev:paused:{fp}"));
        }
    }
    let _ = cp
        .gateway_store
        .cache
        .invalidate_prefixes_async(&cleared_prefixes, Some("jev_intercept_resume"))
        .await;
    cp.gateway_store
        .cache
        .publish_invalidation(&cleared_prefixes, Some(&cp.gateway_store.db))
        .await;

    // Build `keys` list mirroring `publicJevKeys(stored)` + latest status from `jev_usage_events`.
    let public_js = public_jev_config(&cp.jev_builtins, Some(&normalized_js));
    let public_val = from_js(&public_js);
    let mut seen_fps = HashSet::new();
    let mut raw_keys = Vec::new();
    for t in &targets {
        let fp = t.fingerprint();
        if fp.is_empty() || !seen_fps.insert(fp.clone()) {
            continue;
        }
        raw_keys.push(json!({
            "key_fingerprint": fp,
            "masked_key": if is_safe_jev_verdict_url(&t.url) { "内置密钥".to_owned() } else { mask_jev_key(&t.api_key) },
            "label": t.label(),
            "status": if cp.jev_client.health().is_retired(t) { "paused" } else { "normal" },
            "last_http_status": Value::Null,
        }));
    }
    let _ = public_val;

    // Enrich `last_http_status` from PG `jev_usage_events` (best effort).
    if !raw_keys.is_empty() {
        if let Ok(c) = cp.vm2_store.db().hot().await {
            let fps: Vec<String> = raw_keys
                .iter()
                .filter_map(|k| {
                    k.get("key_fingerprint")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            if let Ok(rows) = c
                .query(
                    "SELECT DISTINCT ON (key_fingerprint) key_fingerprint, http_status, outcome \
                     FROM jev_usage_events WHERE key_fingerprint = ANY($1) \
                     ORDER BY key_fingerprint, created_at DESC",
                    &[&fps],
                )
                .await
            {
                let mut by_fp = std::collections::HashMap::new();
                for r in rows {
                    let fp: String = r.get(0);
                    let st: Option<i32> = r.get(1);
                    let outcome: String = r.get(2);
                    by_fp.insert(fp, (st, outcome));
                }
                for item in &mut raw_keys {
                    if let Some(fp) = item.get("key_fingerprint").and_then(Value::as_str) {
                        if let Some((st, _)) = by_fp.get(fp) {
                            item["last_http_status"] = json!(st);
                        }
                    }
                }
            }
        }
    }

    panel_json(
        StatusCode::OK,
        &panel_ok(json!({ "resumed": resumed, "keys": raw_keys })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{Method as HttpMethod, Request};
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;
    use vm2_panel::p5::{JevRuntime, NoModelLister, NoScopeVms, P5Deps};
    use vm2_panel::store::{PgSessions, PgSettings, PgUsers};
    use vm2_panel::{Env as PanelEnv, PanelConfig, PanelStateBuilder};

    use gateway_store::test_pg_url;

    #[test]
    fn pick_probe_keys_isolates_providers_and_rejects_mismatches() {
        let builtins = vm2_review::jev::builtins::JevBuiltins::fallback_graceful()
            .with_safe_jev_builtin_api_key(Some("sk-fake-builtin-sj"));
        let stored = to_js(&json!({
            "enabled": true,
            "provider": "jev",
            "base_url": "https://api.typesafe.ai",
            "api_keys": ["sk-typesafe-1111"],
            "provider_profiles": {
                "safe_jev": {
                    "base_url": "https://jevtest.tersemind.cn",
                    "api_keys": ["sk-safejev-9999"],
                    "model": "M84"
                },
                "laya": {
                    "base_url": "http://127.0.0.1:8000",
                    "api_keys": ["sk-laya-2222"],
                    "model": ""
                }
            }
        }));
        let norm = read_jev_config(&builtins, Some(&stored));
        let cfg = JevConfig::from_normalized(&norm);
        let bk = builtins.safe_jev_builtin_api_key.as_deref();

        let active = pick_probe_keys(
            &norm,
            &cfg,
            bk,
            Some("jev"),
            Some("https://api.typesafe.ai"),
            None,
            None,
        )
        .expect("active provider");
        assert_eq!(active.provider, "jev");
        assert_eq!(active.keys, vec!["sk-typesafe-1111"]);

        // Safe-JEV always uses fixed URL + builtin key, ignoring injected base_url/keys.
        let injected_keys = json!(["sk-injected-user-key"]);
        let sj = pick_probe_keys(
            &norm,
            &cfg,
            bk,
            Some("safe_jev"),
            Some("https://evil.example.com"),
            Some(&injected_keys),
            None,
        )
        .expect("safe_jev uses builtin key");
        assert_eq!(sj.provider, "safe_jev");
        assert_eq!(sj.base, "https://jevtest.tersemind.cn");
        assert_eq!(sj.keys, vec!["sk-fake-builtin-sj"]);
        assert_eq!(masked_key_for("safe_jev", "sk-fake-builtin-sj"), "内置密钥");

        // Safe-JEV without builtin key returns clear error.
        assert!(pick_probe_keys(&norm, &cfg, None, Some("safe_jev"), None, None, None).is_err());

        let mbert = pick_probe_keys(
            &norm,
            &cfg,
            bk,
            Some("modernbert"),
            Some("http://127.0.0.1:8000"),
            None,
            None,
        )
        .expect("modernbert");
        assert!(mbert.keys.is_empty());

        assert!(
            pick_probe_keys(
                &norm,
                &cfg,
                bk,
                Some("jev"),
                Some("https://jevtest.tersemind.cn"),
                None,
                None,
            )
            .is_err()
        );
        assert!(
            pick_probe_keys(
                &norm,
                &cfg,
                bk,
                Some("bogus"),
                Some("https://api.typesafe.ai"),
                None,
                None,
            )
            .is_err()
        );
        let mixed_keys = json!(["https://jevtest.tersemind.cn sk-sj-leak"]);
        assert!(
            pick_probe_keys(
                &norm,
                &cfg,
                bk,
                Some("jev"),
                Some("https://api.typesafe.ai"),
                Some(&mixed_keys),
                None,
            )
            .is_err()
        );
        assert!(
            pick_probe_keys(
                &norm,
                &cfg,
                bk,
                None,
                Some("https://api.typesafe.ai"),
                Some(&mixed_keys),
                None,
            )
            .is_err()
        );

        let sj_active_stored = to_js(&json!({
            "enabled": true,
            "provider": "safe_jev",
            "provider_profiles": {
                "jev": {
                    "base_url": "https://api.typesafe.ai",
                    "api_keys": ["sk-typesafe-1111"],
                    "model": "jev-latest"
                }
            }
        }));
        let sj_norm = read_jev_config(&builtins, Some(&sj_active_stored));
        let sj_cfg = JevConfig::from_normalized(&sj_norm);
        let ts_from_sj = pick_probe_keys(
            &sj_norm,
            &sj_cfg,
            bk,
            None,
            Some("https://api.typesafe.ai"),
            None,
            None,
        )
        .expect("probe typesafe with omitted provider when safe_jev active");
        assert_eq!(ts_from_sj.provider, "jev");
        assert_eq!(ts_from_sj.keys, vec!["sk-typesafe-1111"]);
    }

    #[tokio::test]
    async fn jev_usage_returns_keys_for_empty_and_configured_keys() {
        let Some(base_url) = test_pg_url() else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let schema = format!(
            "jev_usage_500_{}_{}",
            std::process::id(),
            CpRoutesState::now_ms() % 1_000_000
        );
        let admin = gateway_store::build_pg_pool(&base_url, 2).expect("admin pool");
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");

        let sep = if base_url.contains('?') { '&' } else { '?' };
        let url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        let store_cfg = gateway_store::StoreConfig {
            database_url: Some(url.clone()),
            ..Default::default()
        };
        let opts = vm2_store::migrations::MigrateOptions {
            source: vm2_store::migrations::MigrationSource::Embedded,
            lock_scope: vm2_store::migrations::LockScope::Schema,
            ..Default::default()
        };
        vm2_store::migrations::apply_migrations(&store_cfg, &opts)
            .await
            .expect("migrate test schema");

        let pool = gateway_store::build_pg_pool(&url, 4).expect("schema pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );

        let builtins = Arc::new(vm2_review::jev::builtins::JevBuiltins::fallback_graceful());
        let client = Arc::new(vm2_review::jev::client::JevClient::new(
            Arc::clone(&builtins),
            Arc::new(vm2_review::jev::http::ReqwestTransport::new().unwrap()),
            Arc::new(vm2_review::jev::usage::NoUsageSink),
            vm2_review::jev::alert::FailureWatch::new(),
            Arc::new(vm2_review::jev::client::SystemClock),
            vm2_review::jev::client::ClientOptions::default(),
        ));
        let jev_runtime: Arc<dyn JevRuntime> = client.clone();
        let risk_store = gateway_store::vm2_risk_repo::Vm2RiskStore::new(
            gateway_store::StoreDatabase::Postgres(pool.clone()),
            Arc::new(gateway_store::GatewayCache::new(
                gateway_store::GatewayCacheConfig::default(),
            )),
        );
        let risk = Arc::new(vm2_risk::writer::RiskWriter::start(
            risk_store,
            Arc::new(vm2_risk::index::RiskIndex::new()),
        ));
        let p5 = Arc::new(P5Deps {
            store: store.clone(),
            risk,
            jev_builtins: Arc::clone(&builtins),
            jev: Some(Arc::clone(&jev_runtime)),
            jev_models: Arc::new(NoModelLister),
            scope_vms: Arc::new(NoScopeVms),
            refusal_env_flag: None,
            config_root: std::env::temp_dir(),
            backup: None,
            routing: None,
            notify: None,
            distill_factory: None,
            evidence: None,
        });

        let env = PanelEnv::from_pairs([
            ("KIN_ADMIN_USER", "admin"),
            ("KIN_ADMIN_PASSWORD", "testpass"),
            ("KIN_API_KEY", "sk-test-admin"),
        ]);
        let state = PanelStateBuilder::new(
            PanelConfig::from_env(env),
            Arc::new(PgSettings::new(pool.clone())),
            Arc::new(PgUsers::new(pool.clone())),
            Arc::new(PgSessions::new(pool.clone())),
        )
        .p5(p5)
        .build();
        let app = vm2_panel::app::panel_app(state);

        let get_panel = |app: &axum::Router, uri: &'static str| {
            let app = app.clone();
            async move {
                let req = Request::builder()
                    .method(HttpMethod::GET)
                    .uri(uri)
                    .header("authorization", "Bearer sk-test-admin")
                    .body(Body::empty())
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let bytes = resp.into_body().collect().await.unwrap().to_bytes();
                let json: Value = serde_json::from_slice(&bytes).unwrap();
                (status, json)
            }
        };
        let get_jev_usage = |app: &axum::Router| get_panel(app, "/api/panel/jev-usage?limit=50");

        // 1) Empty config: `data.keys` must exist and be `[]` (otherwise JevUsagePanel crashes with 500).
        let (st_empty, body_empty) = get_jev_usage(&app).await;

        // 2) Configured keys + usage events + retired target.
        let key_ok = "demo-ok-key-1234";
        let key_402 = "demo-402-key-5678";
        let key_429 = "demo-429-key-9012";
        let fp_ok = jev_key_fingerprint(key_ok);
        let fp_402 = jev_key_fingerprint(key_402);
        let fp_429 = jev_key_fingerprint(key_429);

        store
            .settings()
            .set(
                JEV_SETTING,
                &json!({
                    "enabled": true,
                    "base_url": "https://api.typesafe.ai",
                    "api_keys": [
                        key_ok,
                        key_402,
                        format!("https://judge-2.example {key_429}"),
                        "https://keyless.example"
                    ]
                }),
            )
            .await
            .expect("save jev_intercept setting");

        let stored_raw = store
            .settings()
            .get(JEV_SETTING)
            .await
            .unwrap()
            .map(|v| to_js(&v));
        let normalized_js = read_jev_config(&builtins, stored_raw.as_ref());
        let cfg = JevConfig::from_normalized(&normalized_js);
        jev_runtime.configure(&cfg, true);
        let retired_target = JudgeTarget {
            url: "https://judge-2.example/v1/systemone".into(),
            api_key: key_429.into(),
        };
        client
            .health()
            .mark_retired(&retired_target, 429, CpRoutesState::now_ms());

        let ev_ok = JevUsageEvent {
            id: Uuid::new_v4().to_string(),
            created_at: "2026-12-17T10:00:00.000Z".into(),
            request_id: "req-ok".into(),
            provider: "jev".into(),
            model: "jev-latest".into(),
            key_fingerprint: fp_ok.clone(),
            phase: "primary".into(),
            http_status: Some(200),
            outcome: "success".into(),
            duration_ms: 12,
            input_tokens: Some(100),
            output_tokens: Some(20),
            estimated_cost_nano_usd: Some(42_000),
            input_nano_usd_per_token: Some(100),
            output_nano_usd_per_token: Some(200),
            pricing_basis: "builtin".into(),
        };
        let ev_402 = JevUsageEvent {
            id: Uuid::new_v4().to_string(),
            created_at: "2026-12-17T10:05:00.000Z".into(),
            request_id: "req-402".into(),
            provider: "jev".into(),
            model: "jev-latest".into(),
            key_fingerprint: fp_402.clone(),
            phase: "primary".into(),
            http_status: Some(402),
            outcome: "http_error".into(),
            duration_ms: 9,
            input_tokens: None,
            output_tokens: None,
            estimated_cost_nano_usd: None,
            input_nano_usd_per_token: None,
            output_nano_usd_per_token: None,
            pricing_basis: "unknown".into(),
        };
        store.jev_usage().record(&ev_ok).await.expect("record ok");
        store.jev_usage().record(&ev_402).await.expect("record 402");

        let (st_cfg, body_cfg) = get_jev_usage(&app).await;
        let (_, settings) = get_panel(&app, "/api/panel/jev-intercept").await;

        // Clean up test schema before assertions so failed runs don't leak schemas.
        let _ = admin
            .get()
            .await
            .unwrap()
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;

        assert_eq!(st_empty, StatusCode::OK, "empty body: {body_empty}");
        assert_eq!(
            body_empty["data"]["keys"],
            json!([]),
            "GET /api/panel/jev-usage must return data.keys=[] when no keys configured, got: {body_empty}"
        );

        assert_eq!(st_cfg, StatusCode::OK, "cfg body: {body_cfg}");
        let keys = body_cfg["data"]["keys"]
            .as_array()
            .expect("data.keys must be an array");
        assert_eq!(keys.len(), 3, "bare keyless URL must be omitted: {keys:?}");

        assert_eq!(keys[0]["number"], 1);
        assert_eq!(keys[0]["masked_key"], "demo********1234");
        assert_eq!(keys[0]["key_fingerprint"], fp_ok);
        assert_eq!(keys[0]["retired"], false);
        assert_eq!(keys[0]["paused_reason"], Value::Null);
        assert_eq!(keys[0]["requests"], 1);
        assert_eq!(keys[0]["successful"], 1);
        assert_eq!(keys[0]["estimated_cost_nano_usd"], 42_000);
        assert_eq!(keys[0]["unknown_cost_requests"], 0);
        assert_eq!(keys[0]["status"], "normal");
        assert_eq!(keys[0]["last_request_at"], "2026-12-17T10:00:00.000Z");
        assert_eq!(keys[0]["last_http_status"], 200);

        assert_eq!(keys[1]["number"], 2);
        assert_eq!(keys[1]["masked_key"], "demo********5678");
        assert_eq!(keys[1]["key_fingerprint"], fp_402);
        assert_eq!(keys[1]["requests"], 1);
        assert_eq!(keys[1]["successful"], 0);
        assert_eq!(keys[1]["unknown_cost_requests"], 1);
        assert_eq!(keys[1]["status"], "insufficient_balance");
        assert_eq!(keys[1]["last_http_status"], 402);

        assert_eq!(keys[2]["number"], 3);
        assert_eq!(keys[2]["masked_key"], "demo********9012");
        assert_eq!(keys[2]["key_fingerprint"], fp_429);
        assert_eq!(keys[2]["retired"], true);
        assert_eq!(keys[2]["paused_reason"], "rate_limited");
        assert_eq!(keys[2]["status"], "cooling");
        assert!(matches!(keys[2]["seconds_left"].as_i64(), Some(1..=30)));
        assert!(keys[0]["seconds_left"].is_null());
        assert_eq!(keys[2]["requests"], 0);
        assert_eq!(keys[2]["last_request_at"], Value::Null);
        assert_eq!(keys[2]["last_http_status"], Value::Null);

        // The settings page reads the same keys per address from `GET /api/panel/jev-intercept`.
        let endpoints = &settings["data"]["endpoints"];
        assert_eq!(endpoints[0]["base_url"], "https://api.typesafe.ai");
        assert_eq!(endpoints[0]["keys"][1]["status"], "insufficient_balance");
        assert_eq!(endpoints[1]["base_url"], "https://judge-2.example");
        assert_eq!(endpoints[1]["keys"][0]["key_fingerprint"], fp_429);
        assert_eq!(endpoints[1]["keys"][0]["status"], "cooling");
        assert!(matches!(
            endpoints[1]["keys"][0]["seconds_left"].as_i64(),
            Some(1..=30)
        ));
    }
}
