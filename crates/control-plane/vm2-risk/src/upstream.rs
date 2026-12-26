//! What counts as an upstream refusal, and how a real upstream HTTP 400 is classified.
//!
//! Ports (src/lib/core/refusal-guard.mjs unless noted):
//! - `isUpstreamRefusal` :389, `classifyUpstreamRefusalSubtype` :430, `upstreamRiskReason` :458,
//!   `classifyUpstream400` :616, `classifyUpstreamError` :731, the category table
//!   `UPSTREAM_400_CATEGORIES` :47 and its reason helpers :94-116.
//! - core/errors.mjs: `isUsagePolicyErrorMessage` :271, `isContentPolicyErrorCode` :295,
//!   `isThirdPartyClientMessage` :304, `isUpstreamAuthenticationError` :649.
//!
//! The `result` argument is the Node hop result as a JSON value (`status`, `body`, `finalState`,
//! `stopReason`, `upstreamError`, `providerResult.http_status`, `upstreamStatus`, `ok`,
//! `upstreamExecutions`, `transportError`, `via`, `credential_ensure_failed`, `code`, `error_code`).
//! Every regex runs on the JS (UTF-16) text with V8 semantics.

use crate::js::{
    self, Obj, coalesce, get, is_str, is_true, join_truthy, number, path, string_or_empty, truthy,
};
use std::borrow::Cow;
use vm2_jscompat::json::Value;
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{JsString, eq_str, to_lower, trim, w};

// ------------------------------------------------------------------------------ errors.mjs

static USAGE_POLICY_MESSAGE: Re = Re::new(
    r"usage policy|legal\/aup|unable to respond to this request|violate our usage|content_filter_refusal",
    "i",
);
static THIRD_PARTY_CLIENT_MESSAGE: Re = Re::new(
    r"third[-\s]?party apps now draw from|no third[-\s]?party apps(?:\s+are)?\s+allowed",
    "i",
);

const CONTENT_POLICY_ERROR_CODES: &[&str] = &[
    "content_policy",
    "content_filter",
    "content_filter_refusal",
    "cyber_policy",
    "moderation_blocked",
    "safety_violation",
    "usage_policy",
];

/// `ErrorCode.UPSTREAM_AUTH`.
const UPSTREAM_AUTH_CODE: &str = "upstream_auth_error";

/// errors.mjs:271 `isUsagePolicyErrorMessage(message)` on `String(message || '')`.
pub fn is_usage_policy_error_message(text: &[u16]) -> bool {
    USAGE_POLICY_MESSAGE.test(text)
}

/// errors.mjs:304 `isThirdPartyClientMessage`.
pub fn is_third_party_client_message(text: &[u16]) -> bool {
    THIRD_PARTY_CLIENT_MESSAGE.test(text) && !USAGE_POLICY_MESSAGE.test(text)
}

/// errors.mjs:295 `isContentPolicyErrorCode(code)`: `String(code || '').trim().toLowerCase()`.
pub fn is_content_policy_error_code(code: Option<&Value>) -> bool {
    let s = to_lower(trim(&string_or_empty(code)));
    CONTENT_POLICY_ERROR_CODES.iter().any(|c| eq_str(&s, c))
}

/// errors.mjs:649 `isUpstreamAuthenticationError(status, body)`.
pub fn is_upstream_authentication_error(status: Option<&Value>, body: Option<&Value>) -> bool {
    if number(status) == 401.0 {
        return true;
    }
    // upstreamErrorType(body): body.error.type when truthy, 'error' for `{type:'error'}`, else null.
    let err_type = path(body, &["error", "type"]);
    let upstream_type_is_auth = if truthy(err_type) {
        is_str(err_type, "authentication_error")
    } else {
        false
    };
    upstream_type_is_auth
        || is_str(get(body, "type"), "authentication_error")
        || [
            path(body, &["error", "code"]),
            path(body, &["error", "upstream_code"]),
            get(body, "upstream_code"),
        ]
        .iter()
        .any(|v| is_str(*v, UPSTREAM_AUTH_CODE))
}

// ------------------------------------------------------------------------------ refusals

fn is_reasoning_extraction_category(val: Option<&Value>) -> bool {
    let s = to_lower(trim(&string_or_empty(val)));
    eq_str(&s, "reasoning_extraction")
}

fn has_reasoning_extraction_stop_details(
    r: Option<&Value>,
    body: Option<&Value>,
    extra: Option<&Value>,
) -> bool {
    [
        path(body, &["stop_details", "category"]),
        path(r, &["stop_details", "category"]),
        path(extra, &["stop_details", "category"]),
    ]
    .into_iter()
    .any(is_reasoning_extraction_category)
}

fn is_reasoning_extraction_text(lower_text: &[u16]) -> bool {
    vm2_jscompat::string::contains(lower_text, &w("reasoning_extraction"))
        || vm2_jscompat::string::contains(
            lower_text,
            &w("reverse engineering or duplicating model outputs"),
        )
}

/// refusal-guard.mjs:389 `isUpstreamRefusal(result, extra = {})`.
/// Only genuine upstream HTTP 400 responses may be classified as upstream refusals;
/// HTTP 200 `stop_reason == "refusal"`, 403, and 422 never poison refusal guards or bans.
pub fn is_upstream_refusal(result: &Value, extra: Option<&Value>) -> bool {
    let r = Some(result);
    if http_status(result) != 400.0 {
        return false;
    }
    let body = get(r, "body");
    if is_upstream_authentication_error(get(r, "status"), body) {
        return false;
    }
    if is_str(get(r, "finalState"), "content_filter") {
        return true;
    }
    let stop = js::string_or_empty(js::or(
        js::or(get(r, "stopReason"), get(body, "stop_reason")),
        get(extra, "stop_reason"),
    ));
    let stop_lower = to_lower(trim(&stop));
    if eq_str(&stop_lower, "refusal")
        || eq_str(&stop_lower, "refusal:reasoning_extraction")
        || has_reasoning_extraction_stop_details(r, body, extra)
    {
        return true;
    }
    if has_refusal_block(body) {
        return true;
    }
    let error = get(body, "error");
    let status = number(get(r, "status"));
    let success = (200.0..300.0).contains(&status) && !truthy(error);
    let message = join_truthy(
        &[
            get(error, "message"),
            if success { None } else { get(body, "message") },
            get(extra, "error_message"),
            get(extra, "message"),
        ],
        "\n",
    );
    if is_usage_policy_error_message(&message) || is_reasoning_extraction_text(&to_lower(&message))
    {
        return true;
    }
    let codes = [
        path(body, &["error", "code"]),
        path(body, &["error", "upstream_code"]),
        get(body, "upstream_code"),
        get(error, "type"),
        path(r, &["upstreamError", "code"]),
        path(r, &["upstreamError", "type"]),
        get(body, "code"),
        get(r, "code"),
        get(r, "error_code"),
        get(extra, "error_code"),
        get(extra, "code"),
        get(extra, "upstream_code"),
    ];
    codes.iter().any(|c| is_content_policy_error_code(*c))
}

/// `blocks.some(b => b?.type === 'refusal' && String(b.refusal || b.text || '').trim())`.
fn has_refusal_block(body: Option<&Value>) -> bool {
    get(body, "content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks.iter().any(|b| {
                let b = Some(b);
                is_str(get(b, "type"), "refusal")
                    && !trim(&string_or_empty(js::or(get(b, "refusal"), get(b, "text")))).is_empty()
            })
        })
}

static API_ERROR_REFUSAL_RE: Re = Re::new(
    r"(?:^|\n)\s*(?:api[ _-]*error\s*:\s*)?(?:refusal|content_filter_refusal)\s*[.!]?\s*(?=$|\n)",
    "i",
);
static UNABLE_TO_RESPOND_RE: Re = Re::new(
    r"\bunable\s+to\s+respond(?:\s+to\s+this\s+request)?\b|\bunable\s+to\s+responses?\b",
    "i",
);
const API_REFUSAL_ERROR_CODES: &[&str] = &["content_filter_refusal", "content_filter", "refusal"];

/// `[…].filter(v => typeof v === 'string' && v.trim()).map(v => v.trim().toLowerCase())`.
fn string_codes(values: &[Option<&Value>]) -> Vec<JsString> {
    values
        .iter()
        .filter_map(|v| js::as_str(*v))
        .filter(|s| !trim(s).is_empty())
        .map(|s| to_lower(trim(s)))
        .collect()
}

/// refusal-guard.mjs:430 `classifyUpstreamRefusalSubtype(result, lowerText)`.
fn classify_upstream_refusal_subtype(result: &Value, lower_text: &[u16]) -> &'static str {
    let r = Some(result);
    let body = get(r, "body");
    let stop = to_lower(trim(&string_or_empty(js::or(
        get(r, "stopReason"),
        get(body, "stop_reason"),
    ))));
    if eq_str(&stop, "refusal:reasoning_extraction")
        || has_reasoning_extraction_stop_details(r, body, None)
        || is_reasoning_extraction_text(lower_text)
    {
        return "upstream:reasoning_extraction";
    }
    if is_str(get(r, "finalState"), "content_filter") {
        return "upstream:api_error_refusal";
    }
    if eq_str(&stop, "refusal") || has_refusal_block(body) {
        return "upstream:api_error_refusal";
    }
    let error = get(body, "error");
    let codes = string_codes(&[
        get(error, "code"),
        get(error, "upstream_code"),
        get(error, "type"),
        path(r, &["upstreamError", "code"]),
        path(r, &["upstreamError", "type"]),
        get(body, "code"),
        get(r, "code"),
        get(r, "error_code"),
    ]);
    if codes
        .iter()
        .any(|c| API_REFUSAL_ERROR_CODES.iter().any(|k| eq_str(c, k)))
        || API_ERROR_REFUSAL_RE.test(lower_text)
    {
        return "upstream:api_error_refusal";
    }
    if UNABLE_TO_RESPOND_RE.test(lower_text) {
        return "upstream:unable_to_respond";
    }
    "upstream:usage_policy"
}

/// The error text the classifiers read (type, codes, upstream error, messages, string body).
fn error_text(result: &Value) -> JsString {
    let r = Some(result);
    let body = get(r, "body");
    let error = get(body, "error");
    let ue = get(r, "upstreamError");
    let string_body = body.filter(|b| matches!(b, Value::String(_)));
    join_truthy(
        &[
            get(error, "type"),
            get(error, "code"),
            get(error, "upstream_code"),
            get(ue, "type"),
            get(ue, "code"),
            get(ue, "message"),
            get(error, "message"),
            get(body, "message"),
            string_body,
        ],
        "\n",
    )
}

/// `Number(result?.providerResult?.http_status ?? result?.upstreamStatus ?? result?.status)`.
fn http_status(result: &Value) -> f64 {
    let r = Some(result);
    number(coalesce(
        coalesce(
            path(r, &["providerResult", "http_status"]),
            get(r, "upstreamStatus"),
        ),
        get(r, "status"),
    ))
}

static FLAGGED_SESSION_RE: Re = Re::new(
    r"\b(?:flag(?:ged)?[\s_-]+(?:this\s+|the\s+)?session|session[\s_-]+(?:was\s+|has\s+been\s+)?flagged)\b",
    "",
);

/// refusal-guard.mjs:458 `upstreamRiskReason(result, phrases)`; `""` when not a refusal.
pub fn upstream_risk_reason(result: &Value, phrases: &[JsString]) -> &'static str {
    let r = Some(result);
    let status = number(get(r, "status"));
    let http = http_status(result);
    if status == 401.0
        || status == 429.0
        || http == 401.0
        || http == 429.0
        || is_str(path(r, &["body", "error", "type"]), "authentication_error")
        || is_str(path(r, &["upstreamError", "type"]), "authentication_error")
    {
        return "";
    }
    let error = path(r, &["body", "error"]);
    let text = to_lower(&error_text(result));
    if is_third_party_client_message(&text) {
        return "";
    }
    let is_rejection = status == 400.0 || http == 400.0;
    if !is_rejection {
        return "";
    }
    let failed = is_rejection || js::is_false(get(r, "ok")) || truthy(error);
    if is_rejection && FLAGGED_SESSION_RE.test(&text) {
        return "upstream:flagged_session";
    }
    if is_upstream_refusal(result, None)
        || (failed && (is_usage_policy_error_message(&text) || is_reasoning_extraction_text(&text)))
    {
        return classify_upstream_refusal_subtype(result, &text);
    }
    if !is_rejection {
        return "";
    }
    if phrases
        .iter()
        .any(|p| vm2_jscompat::string::contains(&text, &to_lower(trim(p))))
    {
        "upstream:configured_policy"
    } else {
        ""
    }
}

// ------------------------------------------------------------------------------ HTTP 400

/// `UPSTREAM_400_SESSION_REASON`.
pub const UPSTREAM_400_SESSION_REASON: &str = "upstream_400";
/// `UPSTREAM_400_SESSION_BLOCK_MS` (upstream's session ban; the fork uses it as the replay TTL).
pub const UPSTREAM_400_SESSION_BLOCK_MS: i64 = 10 * 60_000;

/// One row of `UPSTREAM_400_CATEGORIES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Upstream400Category {
    pub key: &'static str,
    pub label: &'static str,
    pub block_session: bool,
    pub group: &'static str,
}

const fn cat(key: &'static str, label: &'static str, block_session: bool) -> Upstream400Category {
    Upstream400Category {
        key,
        label,
        block_session,
        group: if block_session {
            "session_block"
        } else {
            "skip"
        },
    }
}

/// refusal-guard.mjs:47 `UPSTREAM_400_CATEGORIES`, in declaration order.
pub const UPSTREAM_400_CATEGORIES: &[Upstream400Category] = &[
    cat("auto_mode_classifier", "自动模式分类器侧请求", false),
    cat("gateway_local", "网关/内核本地前置拒绝", false),
    cat("account_disabled", "上游账号/组织被禁用或受限", false),
    cat("auth_credential", "上游凭据或鉴权失效", false),
    cat("upstream_overloaded", "上游过载或瞬时容量抖动", false),
    cat("billing_credit", "上游账号余额或额度不足", false),
    cat("model_unavailable", "上游模型不可用或无权限", false),
    cat("policy_refusal", "上游内容/使用政策拒答", true),
    cat("third_party_client", "第三方客户端计费拒绝", true),
    cat("context_too_long", "上下文或 Token 超限", false),
    cat("tool_pair_broken", "工具调用历史配对损坏", true),
    cat(
        "thinking_history_broken",
        "Thinking/推理签名或配置损坏",
        true,
    ),
    cat("search_or_cache_invalid", "搜索加密块或缓存标记非法", true),
    cat("media_invalid", "图片/文档附件超限或损坏", true),
    cat(
        "message_structure_invalid",
        "消息角色或空内容结构损坏",
        true,
    ),
    cat("tool_schema_invalid", "工具 Schema 或参数校验失败", true),
    cat("state_reference_invalid", "会话/响应引用 ID 已失效", false),
    cat("encrypted_content_invalid", "加密推理内容校验失败", false),
    cat("advisor_result_invalid", "Advisor 工具结果不可回放", false),
    cat("required_beta_missing", "缺少必需的 Beta 请求头", false),
    cat("beta_or_header_invalid", "Beta 请求头或采样参数非法", true),
    cat("capability_unsupported", "模型能力或参数不支持", false),
    cat("unknown", "其他上游 400 请求错误", false),
];

/// `Object.hasOwn(UPSTREAM_400_CATEGORIES, key)`.
pub fn upstream_400_category(key: &str) -> Option<&'static Upstream400Category> {
    UPSTREAM_400_CATEGORIES.iter().find(|c| c.key == key)
}

fn category_or_unknown(key: &str) -> &'static Upstream400Category {
    upstream_400_category(key)
        .unwrap_or(&UPSTREAM_400_CATEGORIES[UPSTREAM_400_CATEGORIES.len() - 1])
}

/// :94 `isUpstream400Reason(reason)`.
pub fn is_upstream_400_reason(reason: &str) -> bool {
    reason == UPSTREAM_400_SESSION_REASON || reason.starts_with("upstream_400:")
}

/// :101 `upstream400ReasonFor(category)`.
pub fn upstream_400_reason_for(category: &str) -> String {
    format!(
        "{UPSTREAM_400_SESSION_REASON}:{}",
        category_or_unknown(category).key
    )
}

/// :106 `upstream400CategoryFromReason(reason)`.
pub fn upstream_400_category_from_reason(reason: &str) -> &'static str {
    if !is_upstream_400_reason(reason) {
        return "";
    }
    if reason == UPSTREAM_400_SESSION_REASON {
        return "unknown";
    }
    let suffix = crate::js::rs(trim(&w(&reason[UPSTREAM_400_SESSION_REASON.len() + 1..])));
    category_or_unknown(&suffix).key
}

/// :113 `upstream400CategoryLabel(category)`.
pub fn upstream_400_category_label(category: &str) -> &'static str {
    upstream_400_category(category).map_or("", |c| c.label)
}

/// `makeUpstream400Verdict(category, status)` result.
#[derive(Clone, Debug, PartialEq)]
pub struct Upstream400Verdict {
    pub status: f64,
    pub category: &'static str,
    pub group: &'static str,
    pub block_session: bool,
    pub skip_reason: &'static str,
    pub reason: String,
    pub label: &'static str,
}

impl Upstream400Verdict {
    fn of(category: &str, status: f64) -> Self {
        let meta = category_or_unknown(category);
        Upstream400Verdict {
            status,
            category: meta.key,
            group: meta.group,
            block_session: meta.block_session,
            skip_reason: if meta.block_session { "" } else { meta.key },
            reason: if meta.block_session {
                upstream_400_reason_for(meta.key)
            } else {
                String::new()
            },
            label: meta.label,
        }
    }

    /// The Node object (`{status, category, group, blockSession, skipReason, reason, label}`).
    pub fn to_value(&self) -> Value {
        Obj::new()
            .num("status", self.status)
            .str("category", self.category)
            .str("group", self.group)
            .bool("blockSession", self.block_session)
            .str("skipReason", self.skip_reason)
            .str("reason", &self.reason)
            .str("label", self.label)
            .done()
    }
}

const GATEWAY_LOCAL_CODES: &[&str] = &[
    "invalid_kernel_request",
    "invalid_envelope",
    "classifier_model_incompatible",
    "classifier_runtime_unsupported",
    "classifier_invalid_cache",
    "invalid_request_context",
    "slot_oauth_unavailable",
    "native_handoff_conflict",
];
static LICENSE_CODE_RE: Re = Re::new(
    r"^license_(?:required|expired|not_yet_valid|invalid|binding_mismatch|unconfigured|crag_host_over_quota|crag_host_usage_unverified)$",
    "i",
);
static AUTH_ACCOUNT_BAN_RE: Re = Re::new(
    r"\b(?:organization_disabled|account_disabled|account_suspended|account_on_hold|account\s+(?:is\s+|has\s+been\s+)?on\s+hold|account\s+has\s+been\s+(?:disabled|suspended|banned|terminated|placed\s+on\s+hold)|this\s+organization\s+has\s+been\s+disabled)\b",
    "i",
);
static ACCOUNT_DISABLED_RE: Re = Re::new(
    r"organization has been disabled|oauth authentication is currently not allowed|organization[^.\n]{0,60}(?:blocked|banned|disabled)|account[_\s-]?(?:disabled|suspended|banned|ineligible|on[_\s-]?hold)|account\s+(?:is\s+|has\s+been\s+)?(?:disabled|suspended|banned|terminated|on\s+hold|placed\s+on\s+hold)|deactivated_workspace|tos_violation|verification_required|location_unsupported|unsupported_region|country,\s*region,\s*or\s*territory\s*not\s*supported",
    "i",
);
const AUTH_CREDENTIAL_CODES: &[&str] = &[
    "authentication_error",
    "oauth_revoked",
    "token_revoked",
    "invalid_grant",
    "invalid_api_key",
    "gemini_oauth_required",
];
static AUTH_CREDENTIAL_RE: Re = Re::new(
    r"\b(?:token has been revoked|token_revoked|invalidated oauth token|oauth_revoked|invalid_grant|api[_\s-]?key[_\s-]+(?:not[_\s-]+valid|invalid|expired)|invalid[_\s-]+x-api-key|credential[_\s-]+(?:needs refresh|refresh failed|required)|slot has no credential)\b",
    "i",
);
const UPSTREAM_OVERLOADED_CODES: &[&str] = &[
    "overloaded_error",
    "provider_overloaded",
    "pool_overloaded",
    "server_is_overloaded",
    "slow_down",
];
static UPSTREAM_OVERLOADED_RE: Re = Re::new(r"overloaded|selected model is at capacity", "i");
const BILLING_CREDIT_CODES: &[&str] = &[
    "billing_error",
    "insufficient_quota",
    "usage_limit_reached",
    "billing_hard_limit_reached",
    "upstream:billing_refusal",
];
static BILLING_CREDIT_RE: Re = Re::new(
    "credit balance is too low|extra usage required|usage credits? (?:are )?required|out of extra usage|you['\u{2019}]?ve hit your limit|insufficient[_\\s-]?(?:quota|credits?|balance|funds)|billing[_\\s-]?(?:hard[_\\s-]?limit|not[_\\s-]?active|error)|exceeded your current quota|plan does not include",
    "i",
);
const MODEL_UNAVAILABLE_CODES: &[&str] = &[
    "model_not_found",
    "model_not_supported",
    "model_not_allowed",
    "unsupported_model",
    "gemini_model_unavailable",
];
static MODEL_UNAVAILABLE_RE: Re = Re::new(
    r"\bthe model\b[^.\n]{0,80}\b(?:does not exist|not found|is not supported|not supported|not available|has been (?:deprecated|decommissioned|retired)|access)\b|\b(?:unknown|invalid|unsupported)\s+model(?:\s+(?:id|name))?\b|\bmodel\b[^.\n]{0,60}\b(?:not found|does not exist|is not supported|has been deprecated|has been retired|decommissioned)\b",
    "i",
);
const CONTEXT_TOO_LONG_CODES: &[&str] = &[
    "context_length_exceeded",
    "prompt_too_long",
    "prompt_part_too_long",
    "request_too_large",
    "max_tokens_exceeded",
];
static CONTEXT_TOO_LONG_RE: Re = Re::new(
    r"prompt is too long|input is too long|context[_\s-]?length[_\s-]?exceeded|prompt_part_too_long|maximum context length|exceeds? (?:the )?(?:maximum|max) (?:number of )?(?:tokens|context|input|length)|too many (?:input )?tokens|input token count|token count exceeds|request (?:payload )?size exceeds|input exceeds the context window|max_?message_?tokens must be positive|acp systemprompt\.append length|compiled acp prompt length|exceeds acp (?:oom safety|single-part) limit|reduce the size of the prompt or conversation history",
    "i",
);
static ENCRYPTED_CONTENT_INVALID_RE: Re = Re::new(
    r"invalid_encrypted_content|encrypted[^.\n]{0,120}could not be verified",
    "i",
);
static ADVISOR_RESULT_INVALID_RE: Re = Re::new(
    r"advisor tool result content could not be processed|advisor_tool_result[^.\n]{0,120}could not be processed",
    "i",
);
static TOOL_PAIR_RE: Re = Re::new(
    r"tool_use_id|tool_use[^.\n]{0,120}tool_result|tool_result[^.\n]{0,120}(?:required|missing|expected|without)|no tool (?:output|call) found for function call|function[_\s-]?(?:call|response) turn (?:must come|comes) immediately|number of function response parts|tool_call_id",
    "i",
);
const THINKING_CODES: &[&str] = &["thinking_incompatible"];
static THINKING_RE: Re = Re::new(
    r#"invalid signature in thinking|thinking(?: or redacted_thinking)? blocks?[^.\n]{0,120}cannot be modified|expected [`'"]?thinking|must contain thinking|each thinking block|thinking\.budget_tokens|adaptive thinking|does not support adaptive|between_tools|reasoning[^.\n]{0,80}encrypted_content|encrypted_content[^.\n]{0,80}reasoning"#,
    "i",
);
static SEARCH_OR_CACHE_RE: Re = Re::new(
    r#"cache_control|maximum of \d+ blocks with [`'"]?cache_control|`?search_result`?\s+block|web_search_result|encrypted_content"#,
    "i",
);
const MEDIA_CODES: &[&str] = &[
    "image_too_large",
    "invalid_image",
    "invalid_image_format",
    "invalid_image_url",
];
static MEDIA_RE: Re = Re::new(
    r"image dimensions? exceed max allowed size|could not process (?:image|pdf|document|audio|video)|image exceeds \d+\s*mb|invalid (?:image|media_type|mime_type|base64)|unsupported (?:image|media|mime|file) (?:type|format)|unable to (?:download|decode|parse) (?:image|media|document)|base64[^.\n]{0,60}(?:invalid|decode|corrupt)|inline_data[^.\n]{0,60}(?:invalid|mime)",
    "i",
);
const MESSAGE_STRUCTURE_CODES: &[&str] = &["invalid_messages", "invalid_content"];
static MESSAGE_STRUCTURE_RE: Re = Re::new(
    r"roles must alternate|conversation must (?:end|start)|final (?:assistant )?message|messages?:[^.\n]{0,80}(?:end|start)[^.\n]{0,80}(?:user|assistant)|must (?:end|start) with a user|must have non-empty content|content blocks? must be non-empty|empty (?:text|content|message|messages)|alternate between user and model|contents[^.\n]{0,60}must not be empty|at least one message|messages[^.\n]{0,40}cannot be empty",
    "i",
);
const TOOL_SCHEMA_CODES: &[&str] = &[
    "invalid_json_schema",
    "invalid_request_schema",
    "invalid_function_parameters",
    "unknown_parameter",
    "missing_required_parameter",
];
static TOOL_SCHEMA_RE: Re = Re::new(
    r#"invalid_json_schema|invalid schema for [`'"]?tools|unsatisfiable schema|additionalProperties|output_config|tool_choice|input_schema|extra inputs are not permitted|input tag\b.+\bdoes not match|field required|input should be|invalid json payload received|unknown name [`'"]|invalid_type|missing required parameter|unknown parameter|\btools\.\d+"#,
    "i",
);
const STATE_REF_CODES: &[&str] = &[
    "previous_response_not_found",
    "state_reference_invalid",
    "item_not_found",
    "conversation_not_found",
    "thread_not_found",
];
static STATE_REF_RE: Re = Re::new(
    r#"previous_response_id[^.\n]{0,60}(?:not found|invalid|expired)|invalid [`'"]?previous_response_id\b|previous response with id [`'"]?[^\s`'"]+[`'"]? not found|item with id [^\s]+ not found|response [`'"]?resp_[^`'"]+['"`]? not found|conversation (?:id )?[^.\n]{0,60}not found|thread (?:id )?[^.\n]{0,60}not found"#,
    "i",
);
static BETA_EXTRA_INPUT_RE: Re = Re::new(
    r#"(?:^|[\s"'`:,{(])(?:body\.)?(?:safeguards|speed|thread(?:_id)?|diagnostics|fallbacks|fallback_credit_token|context_management|mcp_servers)(?:\.\d+)?[`'"]?\s*:\s*extra inputs are not permitted\b"#,
    "i",
);
static BETA_OR_HEADER_RE: Re = Re::new(
    r"anthropic-beta|unexpected value\(s\)[^.\n]{0,80}beta|invalid beta|beta header|(?:does not support|unsupported)[^.\n]{0,60}\b(?:temperature|top_p|top_k)\b|`?(?:temperature|top_p|top_k)`?\s+(?:is|are|may only be)\s+(?:deprecated|not supported|set to)",
    "i",
);

// Both raw JSON error bodies and decoded messages reach the classifiers. Match only the
// header and its token list, so a neighbouring rejection survives in the same message.
static BETA_SEPARATORS_RE: Re = Re::new(r#"\\[nrt]|\\?["'`]"#, "g");
static BETA_CLAUSE_RE: Re = Re::new(
    concat!(
        r"(\b(?:requires?|missing(?:\s+required)?)\s+(?:(?:an|the)\s+)?)?",
        r"\banthropic-beta\b(?!-)(?:\s+header)?",
        r"(?:(?:\s*[:=])?\s*[a-z0-9][a-z0-9_-]*-\d{4}-?\d{2}-?\d{2}\b",
        r"(?:\s*(?:,|and|or)\s*[a-z0-9][a-z0-9_-]*-\d{4}-?\d{2}-?\d{2}\b",
        r"(?!\s+(?:(?:is|are)\s+)?(?:invalid|unsupported|unknown|unexpected|not\s+(?:supported|allowed))\b))*)?",
        r"(\s+is\s+required\b)?",
    ),
    "gi",
);

static BETA_REJECTION_RE: Re = Re::new(
    r"\banthropic-beta\b|\b(?:unexpected|invalid|unsupported|unknown)\s+beta\b|\bbeta\s+(?:is\s+)?(?:invalid|unsupported|unknown)\b",
    "i",
);

/// `None` means the only beta error is a missing declaration. Mixed errors retain the
/// rejected tokens for same-account recovery, without teaching the cache required tokens.
pub fn beta_rejection_text(message: &str) -> Option<Cow<'_, str>> {
    if !message.to_ascii_lowercase().contains("anthropic-beta") {
        return Some(Cow::Borrowed(message));
    }
    let text = BETA_SEPARATORS_RE.replace(&w(message), &w(" "));
    let mut removed = false;
    let remaining = BETA_CLAUSE_RE.replace_with(&text, |m| {
        if m.group(1).is_none() && m.group(2).is_none() {
            return m.text(&text).to_vec();
        }
        removed = true;
        w(" ")
    });
    if !removed {
        return Some(Cow::Borrowed(message));
    }
    BETA_REJECTION_RE
        .test(&remaining)
        .then(|| Cow::Owned(vm2_jscompat::string::lossy(&remaining)))
}

/// The model or account lacks a feature the request asks for, or Gemini wants a `thought_signature`
/// the client did not replay. Neither is abuse, so the caller only needs the upstream's own answer.
static CAPABILITY_RE: Re = Re::new(
    r"fast mode is not enabled|domains are not accessible|unsupported inline media mime type|audio input is not supported|tool batch requires (?:exactly )?one result|thought[_\s-]?signature",
    "i",
);

/// Whether an upstream 400 only reports an unsupported capability or parameter.
pub fn is_capability_400(message: &str) -> bool {
    CAPABILITY_RE.test(&w(message))
}

fn any_code(codes: &[JsString], set: &[&str]) -> bool {
    codes.iter().any(|c| set.iter().any(|s| eq_str(c, s)))
}

/// refusal-guard.mjs:616 `classifyUpstream400(result, { phrases, classifier })`: `None` when
/// `result` is not a real upstream HTTP 400.
pub fn classify_upstream_400(
    result: &Value,
    phrases: &[JsString],
    classifier: Option<&Value>,
) -> Option<Upstream400Verdict> {
    let r = Some(result);
    if !result.truthy()
        || is_true(get(r, "ok"))
        || matches!(get(r, "upstreamExecutions"), Some(Value::Number(n)) if *n == 0.0)
        || is_true(get(r, "transportError"))
        || is_str(get(r, "via"), "kernel-preflight")
    {
        return None;
    }
    let status = {
        let n = http_status(result);
        if n.is_nan() { 0.0 } else { n }
    };
    if status != 400.0 {
        return None;
    }
    let verdict = |c: &str| Some(Upstream400Verdict::of(c, status));
    if is_str(get(classifier, "purpose"), "auto_mode_classifier") {
        return verdict("auto_mode_classifier");
    }
    if is_true(get(r, "credential_ensure_failed")) {
        return verdict("auth_credential");
    }
    let error = path(r, &["body", "error"]);
    let codes = string_codes(&[
        get(error, "code"),
        get(error, "upstream_code"),
        get(error, "type"),
        path(r, &["upstreamError", "code"]),
        path(r, &["upstreamError", "type"]),
        get(r, "code"),
        get(r, "error_code"),
    ]);
    let text = error_text(result);

    if codes
        .iter()
        .any(|c| GATEWAY_LOCAL_CODES.iter().any(|g| eq_str(c, g)) || LICENSE_CODE_RE.test(c))
    {
        return verdict("gateway_local");
    }
    if AUTH_ACCOUNT_BAN_RE.test(&text) || ACCOUNT_DISABLED_RE.test(&text) {
        return verdict("account_disabled");
    }
    if any_code(&codes, AUTH_CREDENTIAL_CODES) || AUTH_CREDENTIAL_RE.test(&text) {
        return verdict("auth_credential");
    }
    if any_code(&codes, UPSTREAM_OVERLOADED_CODES) || UPSTREAM_OVERLOADED_RE.test(&text) {
        return verdict("upstream_overloaded");
    }
    if is_third_party_client_message(&text) {
        return verdict("third_party_client");
    }
    if any_code(&codes, BILLING_CREDIT_CODES) || BILLING_CREDIT_RE.test(&text) {
        return verdict("billing_credit");
    }
    if any_code(&codes, MODEL_UNAVAILABLE_CODES) || MODEL_UNAVAILABLE_RE.test(&text) {
        return verdict("model_unavailable");
    }
    if !upstream_risk_reason(result, phrases).is_empty() {
        return verdict("policy_refusal");
    }
    if any_code(&codes, STATE_REF_CODES) || STATE_REF_RE.test(&text) {
        return verdict("state_reference_invalid");
    }
    if ENCRYPTED_CONTENT_INVALID_RE.test(&text) {
        return verdict("encrypted_content_invalid");
    }
    if ADVISOR_RESULT_INVALID_RE.test(&text) {
        return verdict("advisor_result_invalid");
    }
    if any_code(&codes, CONTEXT_TOO_LONG_CODES) || CONTEXT_TOO_LONG_RE.test(&text) {
        return verdict("context_too_long");
    }
    if CAPABILITY_RE.test(&text) {
        return verdict("capability_unsupported");
    }
    if beta_rejection_text(&vm2_jscompat::string::lossy(&text)).is_none() {
        return verdict("required_beta_missing");
    }
    if TOOL_PAIR_RE.test(&text) {
        return verdict("tool_pair_broken");
    }
    if any_code(&codes, THINKING_CODES) || THINKING_RE.test(&text) {
        return verdict("thinking_history_broken");
    }
    if SEARCH_OR_CACHE_RE.test(&text) {
        return verdict("search_or_cache_invalid");
    }
    if any_code(&codes, MEDIA_CODES) || MEDIA_RE.test(&text) {
        return verdict("media_invalid");
    }
    if any_code(&codes, MESSAGE_STRUCTURE_CODES) || MESSAGE_STRUCTURE_RE.test(&text) {
        return verdict("message_structure_invalid");
    }
    if BETA_EXTRA_INPUT_RE.test(&text) {
        return verdict("beta_or_header_invalid");
    }
    if any_code(&codes, TOOL_SCHEMA_CODES) || TOOL_SCHEMA_RE.test(&text) {
        return verdict("tool_schema_invalid");
    }
    if BETA_OR_HEADER_RE.test(&text) {
        return verdict("beta_or_header_invalid");
    }
    verdict("unknown")
}

/// refusal-guard.mjs:731 `classifyUpstreamError(result, phrases)` → `{ bucket, reason, status }`.
pub fn classify_upstream_error(result: &Value, phrases: &[JsString]) -> Value {
    let status = {
        let n = http_status(result);
        if n.is_nan() { 0.0 } else { n }
    };
    let text = error_text(result);
    let out = |bucket: &str, reason: &str| {
        Obj::new()
            .str("bucket", bucket)
            .str("reason", reason)
            .num("status", status)
            .done()
    };
    if is_third_party_client_message(&text) {
        return out("third_party", "");
    }
    let reason = upstream_risk_reason(result, phrases);
    if !reason.is_empty() {
        return out("policy", reason);
    }
    if (status == 401.0 || status == 403.0) && AUTH_ACCOUNT_BAN_RE.test(&text) {
        return out("auth_suspect", "upstream:auth_ban_suspect");
    }
    if status == 400.0 || status == 409.0 || status == 410.0 {
        return out("protocol", "");
    }
    out("other", "")
}

/// handle-protocol.mjs:346 `isUpstreamSessionBlockReason` (refusal-guard.mjs:264).
pub fn is_upstream_session_block_reason(reason: &str) -> bool {
    matches!(
        reason,
        "upstream:usage_policy"
            | "upstream:flagged_session"
            | "upstream:api_error_refusal"
            | "upstream:reasoning_extraction"
            | "upstream:unable_to_respond"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_400(code: Option<&str>, message: &str) -> Value {
        let mut err = Obj::new().str("message", message);
        if let Some(c) = code {
            err = err.str("code", c);
        }
        Obj::new()
            .num("status", 400.0)
            .set("body", Obj::new().set("error", err.done()).done())
            .done()
    }

    #[test]
    fn non_poisoning_400_categories_never_block_session() {
        let cases = [
            (
                "context_too_long",
                mk_400(
                    Some("context_length_exceeded"),
                    "prompt is too long: 1215740 tokens > 1000000 maximum",
                ),
            ),
            (
                "context_too_long",
                mk_400(
                    Some("prompt_part_too_long"),
                    "ACP systemPrompt.append length exceeds limit",
                ),
            ),
            (
                "account_disabled",
                mk_400(
                    Some("invalid_request_error"),
                    "This organization has been disabled.",
                ),
            ),
            (
                "account_disabled",
                mk_400(
                    Some("account_on_hold"),
                    "Your account is on hold due to a billing or policy review.",
                ),
            ),
            (
                "account_disabled",
                mk_400(
                    Some("invalid_request_error"),
                    "Account is on hold; please contact support.",
                ),
            ),
            (
                "auth_credential",
                mk_400(Some("authentication_error"), "OAuth token has been revoked"),
            ),
            (
                "billing_credit",
                mk_400(Some("insufficient_quota"), "Your credit balance is too low"),
            ),
            (
                "model_unavailable",
                mk_400(Some("model_not_found"), "model not found"),
            ),
            (
                "upstream_overloaded",
                mk_400(Some("overloaded_error"), "Overloaded"),
            ),
            (
                "state_reference_invalid",
                mk_400(
                    Some("previous_response_not_found"),
                    "previous_response_id not found",
                ),
            ),
            (
                "gateway_local",
                mk_400(Some("invalid_kernel_request"), "bad envelope"),
            ),
            (
                "encrypted_content_invalid",
                mk_400(
                    Some("invalid_encrypted_content"),
                    "The encrypted content for item rs_00e9ebc5216b5f34016b2294c1e9d087 could not be verified. Reason: Encrypted content item_id did not match the target item id.",
                ),
            ),
            (
                "advisor_result_invalid",
                mk_400(
                    Some("invalid_request_error"),
                    "Advisor tool result content could not be processed.",
                ),
            ),
            (
                "state_reference_invalid",
                mk_400(
                    Some("state_reference_invalid"),
                    "tool result has no matching call in this conversation",
                ),
            ),
            (
                "state_reference_invalid",
                mk_400(
                    Some("state_reference_invalid"),
                    "a tool batch requires exactly one result for each tool_use id",
                ),
            ),
        ];
        for (expected_cat, payload) in cases {
            let v = classify_upstream_400(&payload, &[], None).expect("400 verdict");
            assert_eq!(v.category, expected_cat, "payload={payload:?}");
            assert!(
                !v.block_session,
                "{expected_cat} must have block_session=false"
            );
            assert_eq!(v.group, "skip");
        }

        let auto_mode = Obj::new().str("purpose", "auto_mode_classifier").done();
        let auto_v = classify_upstream_400(&mk_400(None, "anything"), &[], Some(&auto_mode))
            .expect("auto_mode verdict");
        assert_eq!(auto_v.category, "auto_mode_classifier");
        assert!(!auto_v.block_session);
    }

    #[test]
    fn real_policy_refusal_400_blocks_session() {
        let v = classify_upstream_400(
            &mk_400(
                Some("invalid_request_error"),
                "Output blocked by content filtering policy (Usage Policy)",
            ),
            &[],
            None,
        )
        .expect("refusal verdict");
        assert_eq!(v.category, "policy_refusal");
        assert!(v.block_session);
        assert_eq!(v.group, "session_block");
    }

    #[test]
    fn account_on_hold_403_classifies_as_auth_ban_suspect() {
        let payload = Obj::new()
            .num("status", 403.0)
            .set(
                "body",
                Obj::new()
                    .set(
                        "error",
                        Obj::new()
                            .str("code", "account_on_hold")
                            .str("message", "Your account is on hold.")
                            .done(),
                    )
                    .done(),
            )
            .done();
        let classified = classify_upstream_error(&payload, &[]);
        assert!(is_str(get(Some(&classified), "bucket"), "auth_suspect"));
        assert!(is_str(
            get(Some(&classified), "reason"),
            "upstream:auth_ban_suspect"
        ));

        let prose_only = Obj::new()
            .num("status", 403.0)
            .set(
                "body",
                Obj::new()
                    .set(
                        "error",
                        Obj::new()
                            .str("type", "permission_error")
                            .str("message", "This account is on hold")
                            .done(),
                    )
                    .done(),
            )
            .done();
        let classified2 = classify_upstream_error(&prose_only, &[]);
        assert!(is_str(get(Some(&classified2), "bucket"), "auth_suspect"));
    }

    #[test]
    fn craggemini_state_mismatch_skips_replay400_while_genuine_tool_pair_broken_blocks() {
        let replay = crate::replay400::Upstream400Replay::new(16);
        let state_mismatch_cases = [
            mk_400(
                Some("state_reference_invalid"),
                "tool result has no matching call in this conversation",
            ),
            mk_400(
                Some("state_reference_invalid"),
                "no matching pending tool for tool result",
            ),
            mk_400(
                Some("state_reference_invalid"),
                "a tool batch requires exactly one result for each tool_use id",
            ),
        ];
        for (i, payload) in state_mismatch_cases.iter().enumerate() {
            let key = format!("rk-state-{i}");
            let outcome = replay.remember(Some(&key), payload, None, &[], Some("req-1"), 1_000);
            assert_eq!(
                outcome,
                crate::replay400::RememberOutcome::Skipped("state_reference_invalid".to_string()),
                "state mismatch must skip Upstream400Replay: {payload:?}"
            );
            assert!(replay.find(Some(&key), 1_001).is_none());
        }

        let genuine_broken = mk_400(
            Some("invalid_request_error"),
            "tool_use ids were found without tool_result blocks immediately after",
        );
        let broken_verdict =
            classify_upstream_400(&genuine_broken, &[], None).expect("tool pair broken verdict");
        assert_eq!(broken_verdict.category, "tool_pair_broken");
        assert!(broken_verdict.block_session);
        assert!(matches!(
            replay.remember(
                Some("rk-broken"),
                &genuine_broken,
                None,
                &[],
                Some("req-2"),
                1_000,
            ),
            crate::replay400::RememberOutcome::Remembered(_)
        ));

        let unoverridden_batch = mk_400(
            Some("unmatched_tool_result"),
            "a tool batch requires exactly one result for each tool_use id",
        );
        let batch_verdict =
            classify_upstream_400(&unoverridden_batch, &[], None).expect("batch 400 verdict");
        assert_eq!(batch_verdict.category, "capability_unsupported");
        assert!(!batch_verdict.block_session);
        assert!(matches!(
            replay.remember(
                Some("rk-batch"),
                &unoverridden_batch,
                None,
                &[],
                Some("req-3"),
                1_000,
            ),
            crate::replay400::RememberOutcome::Skipped(_)
        ));

        let missing_signature = mk_400(
            Some("INVALID_ARGUMENT"),
            "Function call is missing a thought_signature in functionCall parts. This is required for tools to work correctly.",
        );
        let signature_verdict =
            classify_upstream_400(&missing_signature, &[], None).expect("signature 400 verdict");
        assert_eq!(signature_verdict.category, "capability_unsupported");
        assert!(!signature_verdict.block_session);

        let unoverridden_no_match = mk_400(
            Some("unmatched_tool_result"),
            "tool result has no matching call in this conversation",
        );
        let no_match_verdict = classify_upstream_400(&unoverridden_no_match, &[], None)
            .expect("unoverridden no-match 400 verdict");
        assert_eq!(no_match_verdict.category, "unknown");
        assert!(!no_match_verdict.block_session);
        assert!(matches!(
            replay.remember(
                Some("rk-nomatch"),
                &unoverridden_no_match,
                None,
                &[],
                Some("req-4"),
                1_000,
            ),
            crate::replay400::RememberOutcome::Skipped(_)
        ));
    }

    #[test]
    fn non_400_responses_never_classify_as_upstream_refusal_or_risk_reason() {
        use crate::index::from_json;
        let http_200_refusal = from_json(&serde_json::json!({
            "ok": true,
            "status": 200,
            "stopReason": "refusal",
            "body": {
                "stop_reason": "refusal",
                "content": []
            }
        }));
        assert!(!is_upstream_refusal(&http_200_refusal, None));
        assert_eq!(upstream_risk_reason(&http_200_refusal, &[]), "");

        let http_403_policy = from_json(&serde_json::json!({
            "ok": false,
            "status": 403,
            "body": {
                "error": {
                    "type": "permission_error",
                    "message": "Output blocked by content filtering policy"
                }
            }
        }));
        assert!(!is_upstream_refusal(&http_403_policy, None));
        assert_eq!(upstream_risk_reason(&http_403_policy, &[]), "");

        let http_422_policy = from_json(&serde_json::json!({
            "ok": false,
            "status": 422,
            "body": {
                "error": {
                    "type": "invalid_request_error",
                    "message": "Unable to respond due to usage policy"
                }
            }
        }));
        assert!(!is_upstream_refusal(&http_422_policy, None));
        assert_eq!(upstream_risk_reason(&http_422_policy, &[]), "");

        let genuine_400 = from_json(&serde_json::json!({
            "ok": false,
            "status": 400,
            "body": {
                "error": {
                    "type": "invalid_request_error",
                    "message": "Output blocked by content filtering policy (Usage Policy)"
                }
            }
        }));
        assert!(is_upstream_refusal(&genuine_400, None));
        assert_eq!(
            upstream_risk_reason(&genuine_400, &[]),
            "upstream:usage_policy"
        );
    }
}
