use super::{CodexCredError, OpenAiJwtClaims, ParsedCodexTokens, clean_opt_str, codex_siwc};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;

pub(super) fn normalize_epoch_ms(v: Option<&Value>) -> Option<i64> {
    crate::codex_supervisor::normalize_credential_expires_at_ms(v).map(|ms| ms as i64)
}

fn first_string_or_epoch(values: &[Option<&Value>]) -> Option<String> {
    for value in values {
        let Some(v) = value else {
            continue;
        };
        match v {
            Value::Null => continue,
            Value::Number(n) => {
                if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                    let ms = if f < 1e12 {
                        (f * 1000.0) as i64
                    } else {
                        f as i64
                    };
                    return Some(vm2_store::jscompat_local::iso_from_ms(ms));
                }
            }
            Value::String(s) => {
                let text = s.trim();
                if text.is_empty() {
                    continue;
                }
                if text
                    .strip_prefix('-')
                    .unwrap_or(text)
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.')
                    && text.chars().any(|c| c.is_ascii_digit())
                {
                    if let Ok(f) = text.parse::<f64>() {
                        if f.is_finite() {
                            let ms = if f < 1e12 {
                                (f * 1000.0) as i64
                            } else {
                                f as i64
                            };
                            return Some(vm2_store::jscompat_local::iso_from_ms(ms));
                        }
                    }
                }
                return Some(text.to_owned());
            }
            _ => continue,
        }
    }
    None
}

fn decode_jwt_payload(token: &str) -> Option<Value> {
    let mut parts = token.trim().split('.');
    let _hdr = parts.next()?;
    let payload_b64 = parts.next()?;
    if payload_b64.is_empty() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    val.is_object().then_some(val)
}

pub(in crate::cp_routes) fn decode_openai_jwt_full(token: &str) -> OpenAiJwtClaims {
    let Some(payload) = decode_jwt_payload(token) else {
        return OpenAiJwtClaims::default();
    };
    let Some(payload_obj) = payload.as_object() else {
        return OpenAiJwtClaims::default();
    };
    let auth_obj = payload_obj
        .get("https://api.openai.com/auth")
        .and_then(Value::as_object);
    let profile_obj = payload_obj
        .get("https://api.openai.com/profile")
        .and_then(Value::as_object);

    let email = [
        payload_obj.get("email"),
        payload_obj.get("email_address"),
        payload_obj.get("preferred_username"),
        auth_obj.and_then(|a| a.get("email")),
        auth_obj.and_then(|a| a.get("user_email")),
        auth_obj.and_then(|a| a.get("account_email")),
        profile_obj.and_then(|p| p.get("email")),
    ]
    .into_iter()
    .find_map(clean_opt_str);

    let chatgpt_account_id = [
        auth_obj.and_then(|a| a.get("chatgpt_account_id")),
        auth_obj.and_then(|a| a.get("account_id")),
        auth_obj.and_then(|a| a.get("user_id")),
    ]
    .into_iter()
    .find_map(clean_opt_str);

    let has_plan_type = payload_obj.contains_key("chatgpt_plan_type")
        || auth_obj.is_some_and(|a| a.contains_key("chatgpt_plan_type"));
    let chatgpt_plan_type = if has_plan_type {
        [
            payload_obj.get("chatgpt_plan_type"),
            auth_obj.and_then(|a| a.get("chatgpt_plan_type")),
        ]
        .into_iter()
        .find_map(clean_opt_str)
    } else {
        None
    };

    let has_active_until = payload_obj.contains_key("chatgpt_subscription_active_until")
        || auth_obj.is_some_and(|a| a.contains_key("chatgpt_subscription_active_until"));
    let chatgpt_subscription_active_until = if has_active_until {
        first_string_or_epoch(&[
            payload_obj.get("chatgpt_subscription_active_until"),
            auth_obj.and_then(|a| a.get("chatgpt_subscription_active_until")),
        ])
    } else {
        None
    };

    let expires_at_ms = normalize_epoch_ms(payload_obj.get("exp"));

    OpenAiJwtClaims {
        email,
        chatgpt_account_id,
        has_plan_type,
        chatgpt_plan_type,
        has_active_until,
        chatgpt_subscription_active_until,
        expires_at_ms,
    }
}

fn looks_like_claude_secret(text: &str) -> bool {
    let t = text.trim();
    t.as_bytes()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"sk-ant-"))
}

fn looks_like_openai_api_key_line(text: &str) -> bool {
    let t = text.trim();
    if let Some((lhs, rhs)) = t.split_once('=') {
        let key = lhs.trim();
        return (key.eq_ignore_ascii_case("OPENAI_API_KEY") || key.eq_ignore_ascii_case("api_key"))
            && !rhs.trim().is_empty();
    }
    false
}

fn looks_like_email(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = t.split_once('@') else {
        return false;
    };
    !local.is_empty() && !domain.is_empty() && !domain.contains('@')
}

fn extract_oauth_tokens(value: &Value) -> (String, String, String) {
    let mut access = String::new();
    let mut refresh = String::new();
    let mut id_token = String::new();
    let mut stack: Vec<&Value> = vec![value];
    let mut steps = 0usize;
    while let Some(cur) = stack.pop() {
        steps += 1;
        if steps > 4096 {
            break;
        }
        match cur {
            Value::Array(arr) => {
                for item in arr.iter().rev() {
                    if item.is_object() || item.is_array() {
                        stack.push(item);
                    }
                }
            }
            Value::Object(map) => {
                for (k, v) in map {
                    match k.as_str() {
                        "access_token" | "accessToken" => {
                            if access.is_empty() {
                                if let Some(s) = clean_opt_str(Some(v)) {
                                    access = s;
                                }
                            }
                        }
                        "refresh_token" | "refreshToken" => {
                            if refresh.is_empty() {
                                if let Some(s) = clean_opt_str(Some(v)) {
                                    refresh = s;
                                }
                            }
                        }
                        "id_token" | "idToken" => {
                            if id_token.is_empty() {
                                if let Some(s) = clean_opt_str(Some(v)) {
                                    id_token = s;
                                }
                            }
                        }
                        _ => {
                            if v.is_object() || v.is_array() {
                                stack.push(v);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    (access, refresh, id_token)
}

fn is_openai_api_key_only(doc: &Value) -> bool {
    let Some(obj) = doc.as_object() else {
        return false;
    };
    let has_api_key = ["OPENAI_API_KEY", "openai_api_key", "api_key", "apiKey"]
        .iter()
        .any(|k| clean_opt_str(obj.get(*k)).is_some());
    if !has_api_key {
        return false;
    }
    let (access, refresh, _) = extract_oauth_tokens(doc);
    access.is_empty() && refresh.is_empty()
}

fn contains_claude_secret_field(doc: &Value) -> bool {
    let Some(obj) = doc.as_object() else {
        return false;
    };
    [
        "session_key",
        "sessionKey",
        "sid",
        "api_key",
        "apiKey",
        "OPENAI_API_KEY",
        "openai_api_key",
        "access_token",
        "accessToken",
        "refresh_token",
        "refreshToken",
        "token",
    ]
    .iter()
    .filter_map(|k| clean_opt_str(obj.get(*k)))
    .any(|s| looks_like_claude_secret(&s))
}

pub(in crate::cp_routes) fn collect_import_candidates<'a>(
    doc: &'a Value,
    at: &str,
    out: &mut Vec<(String, &'a Value)>,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    match doc {
        Value::Array(arr) => {
            for (i, item) in arr.iter().enumerate() {
                if item.is_object() {
                    out.push((format!("{at}/{i}"), item));
                }
            }
        }
        Value::Object(obj) => {
            if let Some(Value::Array(docs)) = obj.get("documents") {
                for (i, entry) in docs.iter().enumerate() {
                    let Some(eobj) = entry.as_object() else {
                        continue;
                    };
                    let provider = eobj
                        .get("provider")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .unwrap_or_default();
                    if !provider.is_empty()
                        && provider != "openai"
                        && provider != "codex"
                        && provider != "chatgpt"
                    {
                        continue;
                    }
                    if let Some(nested_doc) = eobj
                        .get("document")
                        .filter(|v| v.is_object() || v.is_array())
                    {
                        let at = format!("{at}/documents/{i}/document");
                        collect_import_candidates(nested_doc, &at, out, depth + 1);
                    }
                }
                return;
            }
            if let Some(Value::Array(accounts)) = obj.get("accounts") {
                for (i, item) in accounts.iter().enumerate() {
                    if item.is_object() {
                        out.push((format!("{at}/accounts/{i}"), item));
                    }
                }
                return;
            }
            out.push((at.to_owned(), doc));
        }
        _ => {}
    }
}

fn siwc_document_error() -> CodexCredError {
    CodexCredError::new(
        400,
        "siwc_document",
        "这是 SIWC 账号文件，不能作为 Codex 凭证导入，请改用 SIWC 上号。",
    )
}

fn account_from_tokens(
    source: &Value,
    access: String,
    refresh: String,
    id_token: String,
) -> ParsedCodexTokens {
    let nested = source
        .get("credentials")
        .filter(|v| v.is_object())
        .or_else(|| source.get("tokens").filter(|v| v.is_object()))
        .or_else(|| source.get("codex").filter(|v| v.is_object()))
        .unwrap_or(source);

    let pick = |keys: &[&str]| -> Option<String> {
        for src in [source, nested] {
            for k in keys {
                if let Some(s) = clean_opt_str(src.get(*k)) {
                    return Some(s);
                }
            }
        }
        None
    };

    let mut email = pick(&["email"]);
    if email.is_none() {
        if let Some(legacy_id) =
            clean_opt_str(nested.get("id")).or_else(|| clean_opt_str(source.get("id")))
        {
            if looks_like_email(&legacy_id) {
                email = Some(legacy_id);
            }
        }
    }
    let account_id = pick(&["chatgpt_account_id", "account_id", "accountId"]);
    let expires_at = normalize_epoch_ms(source.get("expires_at"))
        .or_else(|| normalize_epoch_ms(nested.get("expires_at")));
    let plan_type = pick(&["chatgpt_plan_type", "plan_type"]);
    let active_until = first_string_or_epoch(&[
        source.get("chatgpt_subscription_active_until"),
        nested.get("chatgpt_subscription_active_until"),
    ]);

    ParsedCodexTokens {
        access_token: access,
        refresh_token: refresh,
        id_token,
        expires_at,
        email,
        account_id,
        plan_type,
        active_until,
    }
}

fn parse_token_list(text: &str, mode: &str) -> Result<ParsedCodexTokens, CodexCredError> {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first.is_empty() {
        return Err(CodexCredError::new(400, "empty", "凭证不能为空"));
    }
    if looks_like_claude_secret(first) {
        return Err(CodexCredError::new(
            400,
            "credential_kind_mismatch",
            "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
        ));
    }
    if looks_like_openai_api_key_line(first) {
        return Err(CodexCredError::new(
            400,
            "not_oauth_account",
            "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
        ));
    }
    if first.starts_with('{') {
        if let Ok(parsed_json) = serde_json::from_str::<Value>(text.trim()) {
            if codex_siwc::is_siwc_document(&parsed_json) {
                return Err(siwc_document_error());
            }
            if is_openai_api_key_only(&parsed_json) {
                return Err(CodexCredError::new(
                    400,
                    "not_oauth_account",
                    "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
                ));
            }
            if contains_claude_secret_field(&parsed_json) {
                return Err(CodexCredError::new(
                    400,
                    "credential_kind_mismatch",
                    "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
                ));
            }
        }
    }
    let access = if mode == "refresh_token" {
        String::new()
    } else {
        first.to_owned()
    };
    let refresh = if mode == "refresh_token" {
        first.to_owned()
    } else {
        String::new()
    };
    Ok(ParsedCodexTokens {
        access_token: access,
        refresh_token: refresh,
        ..Default::default()
    })
}

pub(in crate::cp_routes) fn parse_codex_credential_input(
    input: &Value,
    mode: &str,
) -> Result<ParsedCodexTokens, CodexCredError> {
    if mode == "access_token" || mode == "refresh_token" {
        if let Some(s) = input.as_str() {
            return parse_token_list(s, mode);
        }
        if codex_siwc::is_siwc_document(input) {
            return Err(siwc_document_error());
        }
        if contains_claude_secret_field(input) {
            return Err(CodexCredError::new(
                400,
                "credential_kind_mismatch",
                "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
            ));
        }
        if is_openai_api_key_only(input) {
            return Err(CodexCredError::new(
                400,
                "not_oauth_account",
                "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
            ));
        }
        let (access, refresh, id_token) = extract_oauth_tokens(input);
        if looks_like_claude_secret(&access) || looks_like_claude_secret(&refresh) {
            return Err(CodexCredError::new(
                400,
                "credential_kind_mismatch",
                "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
            ));
        }
        if mode == "access_token" && access.is_empty() {
            return Err(CodexCredError::new(
                400,
                "missing_token",
                "请粘贴 Access Token",
            ));
        }
        if mode == "refresh_token" && refresh.is_empty() {
            return Err(CodexCredError::new(
                400,
                "missing_token",
                "请粘贴 Refresh Token",
            ));
        }
        return Ok(account_from_tokens(input, access, refresh, id_token));
    }

    let owned_doc: Option<Value> = if let Some(s) = input.as_str() {
        let text = s.trim();
        if text.is_empty() {
            return Err(CodexCredError::new(400, "empty", "凭证不能为空"));
        }
        if looks_like_claude_secret(text) {
            return Err(CodexCredError::new(
                400,
                "credential_kind_mismatch",
                "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
            ));
        }
        if looks_like_openai_api_key_line(text) {
            return Err(CodexCredError::new(
                400,
                "not_oauth_account",
                "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
            ));
        }
        let parsed = serde_json::from_str::<Value>(text).map_err(|_| {
            CodexCredError::new(
                400,
                "invalid_json",
                "不是合法 JSON。请上传 auth.json / 账号文件，或改用 AT/RT 粘贴。",
            )
        })?;
        Some(parsed)
    } else {
        None
    };

    let doc = owned_doc.as_ref().unwrap_or(input);
    if !doc.is_object() && !doc.is_array() {
        return Err(CodexCredError::new(
            400,
            "invalid_json",
            "需要 ChatGPT/Codex OAuth JSON",
        ));
    }
    if contains_claude_secret_field(doc) {
        return Err(CodexCredError::new(
            400,
            "credential_kind_mismatch",
            "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
        ));
    }
    if is_openai_api_key_only(doc) {
        return Err(CodexCredError::new(
            400,
            "not_oauth_account",
            "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
        ));
    }

    let mut candidates = Vec::new();
    collect_import_candidates(doc, "", &mut candidates, 0);
    for (_, candidate) in candidates {
        if codex_siwc::is_siwc_document(candidate) {
            return Err(siwc_document_error());
        }
        if is_openai_api_key_only(candidate) {
            return Err(CodexCredError::new(
                400,
                "not_oauth_account",
                "OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。",
            ));
        }
        let (access, refresh, id_token) = extract_oauth_tokens(candidate);
        if access.is_empty() && refresh.is_empty() {
            if contains_claude_secret_field(candidate) {
                return Err(CodexCredError::new(
                    400,
                    "credential_kind_mismatch",
                    "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
                ));
            }
            continue;
        }
        if looks_like_claude_secret(&access) || looks_like_claude_secret(&refresh) {
            return Err(CodexCredError::new(
                400,
                "credential_kind_mismatch",
                "不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。",
            ));
        }
        return Ok(account_from_tokens(candidate, access, refresh, id_token));
    }

    Err(CodexCredError::new(
        400,
        "missing_token",
        "需要 ChatGPT/Codex OAuth（access_token 或 refresh_token）。不能导入 Claude 凭证。",
    ))
}

pub(super) fn parse_codex_import_tokens(body: &Value) -> Result<ParsedCodexTokens, CodexCredError> {
    let mode = body
        .get("mode")
        .or_else(|| body.get("import_mode"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let raw = ["auth_json", "credentials_json", "raw", "text", "data"]
        .iter()
        .find_map(|k| {
            body.get(*k)
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        });
    if let Some(r) = raw {
        return parse_codex_credential_input(r, &mode);
    }
    parse_codex_credential_input(body, &mode)
}

#[cfg(test)]
mod tests;
