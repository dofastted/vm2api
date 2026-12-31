use compact_str::CompactString;
use gateway_ir::FlatStopReason;
use gateway_store::ApiKeyAuthRecord;
use http::HeaderMap;
use serde_json::Value;

pub const SESSION_ID_MAX: usize = 200;

const ERROR_TOKEN_MAX: usize = 128;

/// Longer IDs must come first for prefix matching.
const ANTHROPIC_CATALOG_EFFORT: &[(&str, &str)] = &[
    ("haiku-5", "medium"),
    ("sonnet-5-6", "medium"),
    ("sonnet-5.6", "medium"),
    ("sonnet-5-5", "medium"),
    ("sonnet-5", "high"),
    ("sonnet-4-6", "high"),
    ("opus-5-5", "medium"),
    ("opus-5-6", "medium"),
    ("opus-5.6", "medium"),
    ("opus-5", "high"),
    ("opus-4-8", "high"),
    ("opus-4-7", "xhigh"),
    ("opus-4-6", "xhigh"),
    ("fable-5-2", "medium"),
    ("fable-5-1", "high"),
    ("fable-5", "high"),
    ("mythos-5-2", "medium"),
    ("mythos-5-1", "high"),
];

pub fn session_id_for_log(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(SESSION_ID_MAX).collect())
}

pub fn api_key_kind_for_log(api_key: &ApiKeyAuthRecord) -> &'static str {
    if api_key.id.as_str() == "__master__" || api_key.role.eq_ignore_ascii_case("master") {
        "master"
    } else if api_key.id.starts_with("__panel:") {
        "panel"
    } else {
        "managed"
    }
}

pub fn group_id_for_log(api_key: &ApiKeyAuthRecord) -> Option<i64> {
    let parsed = api_key
        .tier_policy
        .as_ref()
        .and_then(|tp| tp.get("group_id"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .filter(|&g| g > 0)
        .unwrap_or(1);
    Some(parsed)
}

pub fn parse_anthropic_metadata_user_id(raw: &str) -> (Option<String>, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            let sid = map
                .get("session_id")
                .and_then(Value::as_str)
                .and_then(|s| session_id_for_log(Some(s)));
            let did = map
                .get("device_id")
                .and_then(Value::as_str)
                .and_then(|s| session_id_for_log(Some(s)));
            return (sid, did);
        }
    }
    let sid = trimmed
        .rsplit_once("_session_")
        .map(|(_, tail)| tail)
        .and_then(|s| session_id_for_log(Some(s)));
    let did = trimmed.strip_prefix("user_").and_then(|rest| {
        let head = rest.split("_account_").next().unwrap_or("");
        let head = head.split("_session_").next().unwrap_or("");
        session_id_for_log(Some(head))
    });
    (sid, did)
}

pub fn extract_session_id_from_metadata(metadata: Option<&Value>) -> Option<String> {
    let obj = metadata?.as_object()?;
    if let Some(uid) = obj.get("user_id").and_then(Value::as_str) {
        let (sid, _) = parse_anthropic_metadata_user_id(uid);
        if sid.is_some() {
            return sid;
        }
    }
    obj.get("session_id")
        .and_then(Value::as_str)
        .and_then(|s| session_id_for_log(Some(s)))
}

pub fn extract_device_id_from_body(body: Option<&Value>) -> Option<String> {
    let meta = body?.get("metadata")?.as_object()?;
    if let Some(uid) = meta.get("user_id").and_then(Value::as_str) {
        let (_, did) = parse_anthropic_metadata_user_id(uid);
        if did.is_some() {
            return did;
        }
    }
    meta.get("device_id")
        .and_then(Value::as_str)
        .and_then(|s| session_id_for_log(Some(s)))
}

/// Scheduling/audit only; Codex egress uses the selected slot's installation.
pub struct CodexInboundIdentity {
    pub machine_id: Option<CompactString>,
    pub device_id: Option<CompactString>,
}

impl CodexInboundIdentity {
    pub fn resolve(headers: &HeaderMap, body: &Value, device: Option<&str>) -> Self {
        fn id(raw: &str) -> Option<CompactString> {
            let value = raw.trim();
            (!value.is_empty()
                && value.len() <= SESSION_ID_MAX
                && !value.contains(char::is_control))
            .then(|| CompactString::from(value))
        }
        fn field(obj: &Value, keys: &[&str]) -> Option<CompactString> {
            keys.iter().find_map(|key| id(obj.get(*key)?.as_str()?))
        }
        fn turn_installation(raw: &[u8]) -> Option<CompactString> {
            field(&serde_json::from_slice(raw).ok()?, &["installation_id"])
        }
        let header = |name: &str| id(headers.get(name)?.to_str().ok()?);
        let meta = &body["metadata"];
        let client = &body["client_metadata"];
        let user = &meta["user_id"];
        let parsed_user = user
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let sources = [parsed_user.as_ref().unwrap_or(user), meta, body, client];
        let machine = header("x-machine-id")
            .or_else(|| header("x-kin-machine-id"))
            .or_else(|| {
                sources.iter().find_map(|v| {
                    field(v, &["machine_id", "machineId", "meachine_id", "meachineId"])
                })
            });
        let device = device
            .and_then(id)
            .or_else(|| header("x-device-id"))
            .or_else(|| header("x-kin-device-id"))
            .or_else(|| {
                sources
                    .iter()
                    .find_map(|v| field(v, &["device_id", "deviceId"]))
            })
            .or_else(|| header("x-codex-installation-id"))
            .or_else(|| {
                field(
                    client,
                    &[
                        "x-codex-installation-id",
                        "installation_id",
                        "installationId",
                        "ws_request_header_x_codex_installation_id",
                    ],
                )
            })
            .or_else(|| {
                ["x-codex-turn-metadata", "turn_metadata", "turnMetadata"]
                    .iter()
                    .find_map(|key| {
                        let turn = client.get(*key)?;
                        field(turn, &["installation_id"])
                            .or_else(|| turn_installation(turn.as_str()?.as_bytes()))
                    })
            })
            .or_else(|| turn_installation(headers.get("x-codex-turn-metadata")?.as_bytes()));
        Self {
            machine_id: machine.clone().or_else(|| device.clone()),
            device_id: device.or(machine),
        }
    }
}

pub fn extract_session_id_from_anthropic_body(body: Option<&Value>) -> Option<String> {
    extract_session_id_from_metadata(body?.get("metadata"))
}

pub fn sanitize_error_token(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.len() > ERROR_TOKEN_MAX {
        return None;
    }
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Genuine upstream JSON error type only; never fall back to route/via names.
pub fn extract_upstream_error_type(body_text: &str) -> Option<String> {
    let val: Value = serde_json::from_str(body_text).ok()?;
    let err_obj = val.get("error").and_then(Value::as_object);
    let candidate = err_obj
        .and_then(|e| {
            e.get("type")
                .or_else(|| e.get("status"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            val.get("type")
                .and_then(Value::as_str)
                .filter(|t| !t.eq_ignore_ascii_case("error"))
        });
    sanitize_error_token(candidate)
}

pub fn normalize_reasoning_effort(raw: Option<&str>) -> Option<&'static str> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let norm = lower.strip_prefix("thinking_level_").unwrap_or(&lower);
    match norm {
        "none" => Some("none"),
        "minimal" => Some("minimal"),
        "auto" => Some("auto"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        "ultra" => Some("ultra"),
        _ => None,
    }
}

pub fn effort_from_thinking_budget(budget: i64) -> &'static str {
    if budget == 0 {
        "none"
    } else if budget < 0 {
        "auto"
    } else if budget <= 4096 {
        "low"
    } else if budget <= 12288 {
        "medium"
    } else {
        "high"
    }
}

fn strip_1m_suffix(s: &str) -> &str {
    let trimmed = s.trim();
    if trimmed.len() >= 4 && trimmed.as_bytes()[trimmed.len() - 4..].eq_ignore_ascii_case(b"[1m]") {
        trimmed[..trimmed.len() - 4].trim()
    } else {
        trimmed
    }
}

pub fn effort_from_model_name(model: &str) -> Option<&'static str> {
    let mut text = strip_1m_suffix(model);
    if text.is_empty() {
        return None;
    }
    if let Some(open) = text.rfind('(') {
        if text.ends_with(')') && open + 1 < text.len() - 1 {
            let inside = &text[open + 1..text.len() - 1];
            if let Some(eff) = normalize_reasoning_effort(Some(inside)) {
                return Some(eff);
            }
        }
    }
    let lower = text.to_ascii_lowercase();
    text = lower.as_str();
    if let Some(stripped) = text.strip_suffix("-latest") {
        text = stripped;
    }
    if let Some(stripped) = text.strip_suffix("-thinking") {
        text = stripped;
    }
    for (suffix, effort) in [
        ("minimal", "minimal"),
        ("medium", "medium"),
        ("xhigh", "xhigh"),
        ("ultra", "ultra"),
        ("high", "high"),
        ("low", "low"),
        ("max", "max"),
    ] {
        if let Some(prefix) = text.strip_suffix(suffix) {
            if prefix.is_empty() || prefix.ends_with('-') || prefix.ends_with('_') {
                return Some(effort);
            }
        }
    }
    None
}

fn gemini_thinking_config_of(body: &Value) -> Option<&serde_json::Map<String, Value>> {
    let gc = body
        .get("generationConfig")
        .or_else(|| body.get("generation_config"))?
        .as_object()?;
    gc.get("thinkingConfig")
        .or_else(|| gc.get("thinking_config"))?
        .as_object()
}

fn last_message_output_config_effort(messages: &[Value]) -> Option<&'static str> {
    for msg in messages.iter().rev() {
        if let Some(raw) = msg
            .get("output_config")
            .and_then(|oc| oc.get("effort"))
            .and_then(Value::as_str)
        {
            if let Some(eff) = normalize_reasoning_effort(Some(raw)) {
                return Some(eff);
            }
        }
    }
    None
}

pub fn reasoning_effort_of_inbound(inbound: &Value) -> Option<&'static str> {
    let obj = inbound.as_object()?;
    if let Some(msgs) = obj.get("messages").and_then(Value::as_array) {
        if let Some(msg_effort) = last_message_output_config_effort(msgs) {
            return Some(msg_effort);
        }
    }
    let tc = gemini_thinking_config_of(inbound);
    let candidates = [
        obj.get("output_config")
            .and_then(|v| v.get("effort"))
            .and_then(Value::as_str),
        obj.get("effort").and_then(Value::as_str),
        obj.get("reasoning_effort").and_then(Value::as_str),
        obj.get("reasoning")
            .and_then(|v| v.get("effort"))
            .and_then(Value::as_str),
        tc.and_then(|t| t.get("thinkingLevel").and_then(Value::as_str)),
        tc.and_then(|t| t.get("thinking_level").and_then(Value::as_str)),
    ];
    for c in candidates {
        if let Some(eff) = normalize_reasoning_effort(c) {
            return Some(eff);
        }
    }
    None
}

pub fn anthropic_model_supports_effort(model: &str) -> bool {
    let m = strip_1m_suffix(model).to_ascii_lowercase();
    if m.is_empty() {
        return false;
    }
    if m.contains("haiku-5") {
        return true;
    }
    if m.contains("haiku") || m.contains("claude-3-") || m.contains("claude-3.") {
        return false;
    }
    if m.contains("sonnet-4-5")
        || m.contains("opus-4-5")
        || m.contains("sonnet-4-202")
        || m.contains("opus-4-202")
        || m.ends_with("sonnet-4")
        || m.ends_with("opus-4")
    {
        return false;
    }
    m.contains("sonnet-4-6")
        || m.contains("sonnet-4.6")
        || m.contains("opus-4-6")
        || m.contains("opus-4.6")
        || m.contains("opus-4-7")
        || m.contains("opus-4.7")
        || m.contains("opus-4-8")
        || m.contains("opus-4.8")
        || m.contains("opus-5")
        || m.contains("sonnet-5")
        || m.contains("fable")
        || m.contains("mythos")
}

pub fn anthropic_model_default_effort(
    model: &str,
    routing_raw: Option<&Value>,
) -> Option<&'static str> {
    if !anthropic_model_supports_effort(model) {
        return None;
    }
    let clean_model = strip_1m_suffix(model);
    if let Some(configured) = routing_raw
        .and_then(|r| r.get("model_params"))
        .and_then(Value::as_object)
        .and_then(|mp| {
            mp.get(model)
                .or_else(|| mp.get(clean_model))
                .and_then(|entry| entry.get("default_effort"))
                .and_then(Value::as_str)
        })
    {
        let trimmed = configured.trim();
        if trimmed.eq_ignore_ascii_case("off") {
            return None;
        }
        if let Some(eff) = normalize_reasoning_effort(Some(trimmed)) {
            return Some(eff);
        }
    }
    let lower = clean_model.to_ascii_lowercase();
    for &(needle, effort) in ANTHROPIC_CATALOG_EFFORT {
        if lower.contains(needle) {
            return Some(effort);
        }
    }
    Some("high")
}

fn effort_from_anthropic_thinking_value(thinking: &Value) -> Option<&'static str> {
    let obj = thinking.as_object()?;
    let ty = obj
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ty == "disabled" {
        return Some("none");
    }
    if let Some(budget) = obj.get("budget_tokens").and_then(Value::as_i64) {
        return Some(effort_from_thinking_budget(budget));
    }
    None
}

pub fn resolve_anthropic_logged_reasoning_effort(
    outbound_output_config: Option<&Value>,
    outbound_messages: Option<&[Value]>,
    outbound_thinking: Option<&Value>,
    inbound: Option<&Value>,
    model: &str,
    routing_raw: Option<&Value>,
) -> Option<String> {
    if let Some(msgs) = outbound_messages {
        if let Some(eff) = last_message_output_config_effort(msgs) {
            return Some(eff.to_owned());
        }
    }
    if let Some(raw) = outbound_output_config
        .and_then(|oc| oc.get("effort"))
        .and_then(Value::as_str)
    {
        if let Some(eff) = normalize_reasoning_effort(Some(raw)) {
            return Some(eff.to_owned());
        }
    }
    if let Some(inb) = inbound {
        if let Some(eff) = reasoning_effort_of_inbound(inb) {
            return Some(eff.to_owned());
        }
    }
    if let Some(t) = outbound_thinking.and_then(effort_from_anthropic_thinking_value) {
        return Some(t.to_owned());
    }
    if let Some(t) = inbound
        .and_then(|b| b.get("thinking"))
        .and_then(effort_from_anthropic_thinking_value)
    {
        return Some(t.to_owned());
    }
    let is_adaptive = outbound_thinking
        .or_else(|| inbound.and_then(|b| b.get("thinking")))
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|ty| ty.eq_ignore_ascii_case("adaptive"));
    if let Some(default_eff) = anthropic_model_default_effort(model, routing_raw) {
        return Some(default_eff.to_owned());
    }
    if is_adaptive {
        return Some("auto".to_owned());
    }
    None
}

pub fn resolve_codex_logged_reasoning_effort(
    outbound_reasoning: Option<&Value>,
    inbound: Option<&Value>,
) -> Option<String> {
    if let Some(raw) = outbound_reasoning
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
    {
        if let Some(eff) = normalize_reasoning_effort(Some(raw)) {
            return Some(eff.to_owned());
        }
    }
    if let Some(inb) = inbound {
        if let Some(eff) = reasoning_effort_of_inbound(inb) {
            return Some(eff.to_owned());
        }
    }
    None
}

pub fn resolve_gemini_logged_reasoning_effort(
    outbound_gen_cfg: Option<&Value>,
    inbound: Option<&Value>,
    req_model: &str,
    up_model: &str,
    default_effort: Option<&str>,
) -> Option<String> {
    if let Some(inb) = inbound {
        if let Some(eff) = reasoning_effort_of_inbound(inb) {
            return Some(eff.to_owned());
        }
        if let Some(tc) = gemini_thinking_config_of(inb) {
            if let Some(budget) = tc
                .get("thinkingBudget")
                .or_else(|| tc.get("thinking_budget"))
                .and_then(Value::as_i64)
            {
                return Some(effort_from_thinking_budget(budget).to_owned());
            }
        }
    }
    if let Some(out_tc) = outbound_gen_cfg
        .and_then(Value::as_object)
        .and_then(|gc| {
            gc.get("thinkingConfig")
                .or_else(|| gc.get("thinking_config"))
        })
        .and_then(Value::as_object)
    {
        if let Some(level) = out_tc
            .get("thinkingLevel")
            .or_else(|| out_tc.get("thinking_level"))
            .and_then(Value::as_str)
        {
            if let Some(eff) = normalize_reasoning_effort(Some(level)) {
                return Some(eff.to_owned());
            }
        }
        if let Some(budget) = out_tc
            .get("thinkingBudget")
            .or_else(|| out_tc.get("thinking_budget"))
            .and_then(Value::as_i64)
        {
            return Some(effort_from_thinking_budget(budget).to_owned());
        }
    }
    if let Some(from_model) =
        effort_from_model_name(req_model).or_else(|| effort_from_model_name(up_model))
    {
        return Some(from_model.to_owned());
    }
    if let Some(def) = default_effort {
        let trimmed = def.trim();
        if !trimmed.eq_ignore_ascii_case("off") {
            if let Some(eff) = normalize_reasoning_effort(Some(trimmed)) {
                return Some(eff.to_owned());
            }
        }
    }
    None
}

fn normalize_gemini_tier_token(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    let s = lower.strip_prefix("thinking_level_").unwrap_or(&lower);
    match s {
        "" => None,
        "none" | "off" | "disabled" | "0" => Some("none"),
        "minimal" | "min" => Some("minimal"),
        "low" => Some("low"),
        "medium" | "med" | "auto" | "adaptive" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => Some("xhigh"),
        other => {
            if other.bytes().all(|b| b.is_ascii_digit()) {
                let n: u64 = other.parse().ok()?;
                Some(if n == 0 {
                    "none"
                } else if n <= 1024 {
                    "minimal"
                } else if n <= 4096 {
                    "low"
                } else if n <= 12288 {
                    "medium"
                } else if n <= 24576 {
                    "high"
                } else {
                    "xhigh"
                })
            } else {
                None
            }
        }
    }
}

fn parse_gemini_model_for_audit(raw: &str) -> Option<(String, Option<&'static str>)> {
    let last = raw.trim().split('/').rfind(|s| !s.is_empty())?;
    let mut work = strip_1m_suffix(last).to_ascii_lowercase();
    if !work.starts_with("gemini-") {
        return None;
    }
    let mut effort: Option<&'static str> = None;
    if let Some(open) = work.rfind('(') {
        if work.ends_with(')') && open > 0 && open + 1 < work.len() - 1 {
            let inside = &work[open + 1..work.len() - 1];
            if let Some(parsed) = normalize_gemini_tier_token(inside) {
                effort = Some(parsed);
                work.truncate(open);
            }
        }
    }
    if let Some(stripped) = work.strip_suffix("-thinking") {
        work = stripped.to_owned();
    }
    for suffix in [
        "-extra-high",
        "-minimal",
        "-medium",
        "-xhigh",
        "-ultra",
        "-high",
        "-low",
        "-max",
    ] {
        if let Some(stripped) = work.strip_suffix(suffix) {
            if !stripped.is_empty() {
                if effort.is_none() {
                    effort = normalize_gemini_tier_token(suffix.trim_start_matches('-'));
                }
                work = stripped.to_owned();
                break;
            }
        }
    }
    if let Some(stripped) = work.strip_suffix("-thinking") {
        work = stripped.to_owned();
    }
    if work == "gemini-4-helium" {
        work = "gemini-helium".to_owned();
    }
    Some((work, effort))
}

pub fn compute_model_mismatch(requested: &str, upstream: &str) -> Option<i32> {
    let req_trim = requested.trim();
    let up_trim = upstream.trim();
    if req_trim.is_empty() || up_trim.is_empty() {
        return None;
    }
    let norm = |m: &str| {
        let last = m.split('/').rfind(|s| !s.is_empty()).unwrap_or(m);
        gateway_proto::normalize_claude_dotted_model_alias(strip_1m_suffix(last))
            .as_ref()
            .to_ascii_lowercase()
    };
    let norm_req = norm(req_trim);
    let norm_up = norm(up_trim);
    if norm_req == norm_up {
        return Some(0);
    }
    if let (Some((req_base, req_eff)), Some((up_base, up_eff))) = (
        parse_gemini_model_for_audit(&norm_req),
        parse_gemini_model_for_audit(&norm_up),
    ) {
        if req_base == up_base && (req_eff.is_none() || up_eff.is_none() || req_eff == up_eff) {
            return Some(0);
        }
    }
    Some(1)
}

pub fn flat_stop_reason_to_log(reason: &FlatStopReason) -> Option<String> {
    match reason {
        FlatStopReason::EndTurn => Some("end_turn".to_owned()),
        FlatStopReason::MaxTokens => Some("max_tokens".to_owned()),
        FlatStopReason::StopSequence => Some("stop_sequence".to_owned()),
        FlatStopReason::ToolUse => Some("tool_use".to_owned()),
        FlatStopReason::PauseTurn => Some("pause_turn".to_owned()),
        FlatStopReason::ContentFilter => Some("content_filter".to_owned()),
        FlatStopReason::Refusal => Some("refusal".to_owned()),
        FlatStopReason::Other(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn outbound_only_effort_does_not_invent_a_requested_or_model_default() {
        assert_eq!(resolve_codex_logged_reasoning_effort(None, None), None);
        assert_eq!(
            resolve_anthropic_logged_reasoning_effort(None, None, None, None, "", None),
            None
        );
        assert_eq!(
            resolve_gemini_logged_reasoning_effort(None, None, "", "", None),
            None
        );
        assert_eq!(
            reasoning_effort_of_inbound(&json!({"reasoning": {"effort": "ultra"}})),
            Some("ultra")
        );
        assert_eq!(
            resolve_codex_logged_reasoning_effort(Some(&json!({"effort": "xhigh"})), None)
                .as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            resolve_anthropic_logged_reasoning_effort(
                None,
                None,
                Some(&json!({"type": "disabled"})),
                None,
                "",
                None
            )
            .as_deref(),
            Some("none")
        );
        assert_eq!(
            resolve_gemini_logged_reasoning_effort(
                Some(&json!({"thinkingConfig": {"thinkingLevel": "high"}})),
                None,
                "",
                "",
                None
            )
            .as_deref(),
            Some("high")
        );
    }

    #[test]
    fn parse_anthropic_metadata_extracts_session_and_device_from_json_and_legacy() {
        let modern = json!({
            "user_id": r#"{"device_id":"8cd2bdff","account_uuid":"174d","session_id":"48818d6c-b5c3-4909-a163-8b38d358bc65"}"#
        });
        assert_eq!(
            extract_session_id_from_metadata(Some(&modern)).as_deref(),
            Some("48818d6c-b5c3-4909-a163-8b38d358bc65")
        );
        let body = json!({ "metadata": modern });
        assert_eq!(
            extract_device_id_from_body(Some(&body)).as_deref(),
            Some("8cd2bdff")
        );

        let legacy = json!({
            "user_id": "user_deadbeef_account_1234_session_5555-6666"
        });
        assert_eq!(
            extract_session_id_from_metadata(Some(&legacy)).as_deref(),
            Some("5555-6666")
        );
        let legacy_body = json!({ "metadata": legacy });
        assert_eq!(
            extract_device_id_from_body(Some(&legacy_body)).as_deref(),
            Some("deadbeef")
        );
    }

    #[test]
    fn upstream_error_type_only_extracts_real_error_types() {
        assert_eq!(
            extract_upstream_error_type(
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#
            )
            .as_deref(),
            Some("invalid_request_error")
        );
        assert_eq!(
            extract_upstream_error_type(
                r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"quota"}}"#
            )
            .as_deref(),
            Some("RESOURCE_EXHAUSTED")
        );
        assert_eq!(
            extract_upstream_error_type(r#"{"type":"error","message":"generic"}"#),
            None
        );
        assert_eq!(extract_upstream_error_type("plain text 502 error"), None);
    }

    #[test]
    fn anthropic_reasoning_effort_covers_explicit_budget_adaptive_and_catalog_defaults() {
        assert_eq!(
            resolve_anthropic_logged_reasoning_effort(
                Some(&json!({"effort": "xhigh"})),
                None,
                None,
                None,
                "claude-sonnet-5-5",
                None
            )
            .as_deref(),
            Some("xhigh")
        );

        let msgs = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "system", "content": [], "output_config": {"effort": "max"}}),
        ];
        assert_eq!(
            resolve_anthropic_logged_reasoning_effort(
                Some(&json!({"effort": "low"})),
                Some(&msgs),
                None,
                None,
                "claude-opus-5-5",
                None
            )
            .as_deref(),
            Some("max")
        );

        assert_eq!(
            resolve_anthropic_logged_reasoning_effort(
                None,
                None,
                Some(&json!({"type": "enabled", "budget_tokens": 16384})),
                None,
                "claude-haiku-4-5",
                None
            )
            .as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_anthropic_logged_reasoning_effort(
                None,
                None,
                Some(&json!({"type": "enabled", "budget_tokens": 4096})),
                None,
                "claude-haiku-4-5",
                None
            )
            .as_deref(),
            Some("low")
        );

        assert_eq!(
            resolve_anthropic_logged_reasoning_effort(
                None,
                None,
                Some(&json!({"type": "adaptive"})),
                None,
                "claude-opus-4-6",
                None
            )
            .as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            resolve_anthropic_logged_reasoning_effort(
                None,
                None,
                Some(&json!({"type": "adaptive"})),
                None,
                "claude-opus-4-8",
                None
            )
            .as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_anthropic_logged_reasoning_effort(
                None,
                None,
                Some(&json!({"type": "adaptive"})),
                None,
                "claude-sonnet-5-5",
                None
            )
            .as_deref(),
            Some("medium")
        );

        assert_eq!(
            resolve_anthropic_logged_reasoning_effort(
                None,
                None,
                None,
                None,
                "claude-haiku-4-5",
                None
            ),
            None
        );

        let routing_off = json!({
            "model_params": { "claude-sonnet-5-5": { "default_effort": "off" } }
        });
        assert_eq!(
            resolve_anthropic_logged_reasoning_effort(
                None,
                None,
                None,
                None,
                "claude-sonnet-5-5",
                Some(&routing_off)
            ),
            None
        );
    }

    #[test]
    fn codex_and_gemini_reasoning_effort_match_node_ssot() {
        assert_eq!(
            resolve_codex_logged_reasoning_effort(Some(&json!({"effort": "high"})), None)
                .as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_codex_logged_reasoning_effort(
                None,
                Some(&json!({"reasoning": {"effort": "none"}}))
            )
            .as_deref(),
            Some("none")
        );

        assert_eq!(
            resolve_gemini_logged_reasoning_effort(
                Some(&json!({"thinkingConfig": {"thinkingLevel": "THINKING_LEVEL_MEDIUM"}})),
                None,
                "gemini-4-neon",
                "gemini-4-neon",
                None
            )
            .as_deref(),
            Some("medium")
        );
        assert_eq!(
            resolve_gemini_logged_reasoning_effort(
                Some(&json!({"thinkingConfig": {"thinkingBudget": 16384}})),
                None,
                "gemini-2.5-pro",
                "gemini-2.5-pro",
                None
            )
            .as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_gemini_logged_reasoning_effort(
                None,
                None,
                "gemini-4-neon-high",
                "gemini-4-neon",
                None
            )
            .as_deref(),
            Some("high")
        );
    }

    #[test]
    fn model_mismatch_handles_exact_and_gemini_tier_equivalence() {
        assert_eq!(
            compute_model_mismatch("claude-opus-5-5", "claude-opus-5-5"),
            Some(0)
        );
        assert_eq!(
            compute_model_mismatch("claude-opus-5-5[1m]", "claude-opus-5-5"),
            Some(0)
        );
        assert_eq!(
            compute_model_mismatch("claude-opus-5.5", "claude-opus-5-5"),
            Some(0)
        );
        assert_eq!(
            compute_model_mismatch("claude-opus-5.5[1m]", "claude-opus-5-5"),
            Some(0)
        );
        assert_eq!(
            compute_model_mismatch("claude-sonnet-4.6", "claude-sonnet-4-6"),
            Some(0)
        );
        assert_eq!(
            compute_model_mismatch("claude-opus-5.5", "claude-sonnet-5-5"),
            Some(1)
        );
        assert_eq!(
            compute_model_mismatch("claude-opus-5-5", "claude-sonnet-5-5"),
            Some(1)
        );
        assert_eq!(
            compute_model_mismatch("gemini-4-neon", "gemini-4-neon-medium"),
            Some(0)
        );
        assert_eq!(
            compute_model_mismatch("gemini-4-neon-high", "gemini-4-neon"),
            Some(0)
        );
        assert_eq!(
            compute_model_mismatch("gemini-4-neon-high", "gemini-4-neon-low"),
            Some(1)
        );
        assert_eq!(
            compute_model_mismatch("gemini-4-helium", "gemini-helium"),
            Some(0)
        );
        assert_eq!(
            compute_model_mismatch("gemini-4-Helium-high", "gemini-helium"),
            Some(0)
        );
        assert_eq!(
            compute_model_mismatch("gemini-4-helium-high", "gemini-helium-low"),
            Some(1)
        );
        assert_eq!(compute_model_mismatch("", "claude-opus-5-5"), None);
    }

    #[test]
    fn group_id_for_log_reads_tier_policy_and_defaults_to_one() {
        let default_key = ApiKeyAuthRecord::default();
        assert_eq!(group_id_for_log(&default_key), Some(1));

        let group2_key = ApiKeyAuthRecord {
            tier_policy: Some(json!({ "group_id": 2 })),
            ..Default::default()
        };
        assert_eq!(group_id_for_log(&group2_key), Some(2));

        let str_group_key = ApiKeyAuthRecord {
            tier_policy: Some(json!({ "group_id": "7" })),
            ..Default::default()
        };
        assert_eq!(group_id_for_log(&str_group_key), Some(7));

        let invalid_group_key = ApiKeyAuthRecord {
            tier_policy: Some(json!({ "group_id": 0 })),
            ..Default::default()
        };
        assert_eq!(group_id_for_log(&invalid_group_key), Some(1));
    }
}
