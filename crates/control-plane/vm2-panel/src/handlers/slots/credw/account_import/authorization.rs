use super::*;

fn random_hex_16() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::getrandom(&mut bytes);
    hex::encode(bytes)
}

fn codex_scope(scope: &str, proxy_id: Option<&str>, target: &Value) -> String {
    use sha2::{Digest, Sha256};
    let key = json!([scope, proxy_id, target]).to_string();
    format!("draft-{}", hex::encode(Sha256::digest(key.as_bytes())))
}

fn suggested_name_from_email(email: Option<&str>, fallback: Option<&str>) -> Option<String> {
    if let Some(e) = email.map(str::trim).filter(|s| !s.is_empty()) {
        let local = e.split('@').next().unwrap_or(e).trim();
        let cleaned: String = local.chars().take(48).collect();
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }
    fallback
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(48).collect())
}

pub fn extract_claude_non_secret_profile(
    oauth: &Value,
    proxy_id: Option<&str>,
    proxy_hint: Option<&str>,
    credential_kind: &str,
    source: &str,
) -> Value {
    let email = opt_str(oauth.get("email"));
    let account_uuid = opt_str(oauth.get("account_uuid"))
        .or_else(|| opt_str(oauth.get("accountUuid")))
        .or_else(|| opt_str(oauth.pointer("/account/uuid")));
    let org_uuid = opt_str(oauth.get("org_uuid"))
        .or_else(|| opt_str(oauth.get("orgUuid")))
        .or_else(|| opt_str(oauth.pointer("/organization/uuid")));
    let tier = opt_str(oauth.get("subscription_type"))
        .or_else(|| opt_str(oauth.get("account_tier")))
        .or_else(|| opt_str(oauth.get("plan_type")))
        .or_else(|| opt_str(oauth.pointer("/organization/subscription_type")));
    let sub_exp = opt_str(oauth.get("subscription_expires_at"))
        .or_else(|| opt_str(oauth.get("subscription_active_until")));
    let has_refresh = truthy(oauth.get("refresh_token")) || truthy(oauth.get("refreshToken"));
    let token_expires_at = oauth
        .get("expires_at")
        .or_else(|| oauth.get("expiresAt"))
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    let scope = opt_str(oauth.get("scope"));
    let auth_scheme = opt_str(oauth.get("auth_scheme")).unwrap_or_else(|| {
        if credential_kind == "apikey" {
            "x_api_key".into()
        } else {
            "authorization_bearer".into()
        }
    });
    let suggested_name = suggested_name_from_email(email.as_deref(), account_uuid.as_deref());
    json!({
        "email": email,
        "suggested_name": suggested_name,
        "account_uuid": account_uuid,
        "org_uuid": org_uuid,
        "tier": tier,
        "plan_type": tier,
        "subscription_expires_at": sub_exp,
        "has_refresh": has_refresh,
        "token_expires_at": token_expires_at,
        "scope": scope,
        "auth_scheme": auth_scheme,
        "proxy_id": proxy_id,
        "proxy_hint": proxy_hint,
        "source": source,
    })
}

pub fn sanitize_codex_non_secret_profile(
    raw: &Value,
    proxy_id: Option<&str>,
    proxy_hint: Option<&str>,
) -> Value {
    let email = opt_str(raw.get("email"));
    let account_uuid =
        opt_str(raw.get("account_uuid")).or_else(|| opt_str(raw.get("chatgpt_account_id")));
    let org_uuid = opt_str(raw.get("org_uuid")).or_else(|| opt_str(raw.get("chatgpt_account_id")));
    let plan_type = opt_str(raw.get("plan_type")).or_else(|| opt_str(raw.get("chatgpt_plan_type")));
    let sub_exp = opt_str(raw.get("subscription_expires_at"))
        .or_else(|| opt_str(raw.get("chatgpt_subscription_active_until")));
    let has_refresh = raw.get("has_refresh") == Some(&Value::Bool(true));
    let token_expires_at = raw
        .get("token_expires_at")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    let suggested_name = suggested_name_from_email(email.as_deref(), account_uuid.as_deref());
    json!({
        "email": email,
        "suggested_name": suggested_name,
        "account_uuid": account_uuid,
        "org_uuid": org_uuid,
        "tier": plan_type,
        "plan_type": plan_type,
        "subscription_expires_at": sub_exp,
        "has_refresh": has_refresh,
        "token_expires_at": token_expires_at,
        "scope": Value::Null,
        "auth_scheme": Value::Null,
        "proxy_id": proxy_id,
        "proxy_hint": proxy_hint,
        "source": "codex-oauth",
    })
}

pub async fn auth_url(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let body = match read_json_body(body, 16 * 1024).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if has_siwc_marker(&body) {
        return siwc_not_supported();
    }
    let platform = match normalize_platform(body.get("platform")) {
        Ok(p) => p,
        Err(m) => return err(400, "invalid_platform", m),
    };
    let proxy_id = opt_str(body.get("proxy_id"));
    let resolved = match cx.rt.resolve_import_proxy_by_id(proxy_id.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            return err(
                e.status,
                e.reason.as_deref().unwrap_or("proxy_required"),
                &e.message,
            );
        }
    };
    let scope_id = format!("draft-{}", random_hex_16());
    if platform == "openai" {
        let target = match codex_target(&cx, &auth, &body) {
            Ok(target) => target,
            Err(e) => return e,
        };
        let scope = codex_scope(&scope_id, resolved.proxy_id.as_deref(), &target);
        return match cx
            .rt
            .codex_generate_auth_url(&scope, &resolved.proxy_url, &body)
            .await
        {
            Ok(generated) => {
                let mut out = generated.as_object().cloned().unwrap_or_default();
                out.insert("vm_id".into(), json!(scope_id));
                out.insert("draft_scope_id".into(), json!(scope_id));
                out.insert("platform".into(), json!("openai"));
                out.insert("flavor".into(), json!("codex"));
                out.insert("proxy_id".into(), json!(resolved.proxy_id));
                out.insert("proxy_hint".into(), json!(resolved.proxy_hint));
                ok(Value::Object(out))
            }
            Err(e) => codex_err_response(e),
        };
    }
    let flavor_raw = opt_str(body.get("flavor")).unwrap_or_else(|| "cai".into());
    let flavor = normalize_oauth_flavor(&flavor_raw);
    if flavor == "claude_code" {
        return err(
            409,
            "native_login_required",
            "Claude Code 终端授权需要先创建槽位；请使用标准 OAuth 或 Setup Token 授权链接",
        );
    }
    match cx
        .rt
        .generate_auth_url(&scope_id, &resolved.proxy_url, &json!(flavor))
        .await
    {
        Ok(generated) => {
            let mut out = generated.as_object().cloned().unwrap_or_default();
            out.insert("draft_scope_id".into(), json!(scope_id));
            out.insert("platform".into(), json!("anthropic"));
            out.insert("flavor".into(), json!(flavor));
            out.insert("proxy_id".into(), json!(resolved.proxy_id));
            out.insert("proxy_hint".into(), json!(resolved.proxy_hint));
            ok(Value::Object(out))
        }
        Err(e) => err(
            400,
            e.code.as_deref().unwrap_or("generate_auth_url_failed"),
            &vm2_oauth::js::slice_utf16(&e.message, 240),
        ),
    }
}

pub async fn exchange(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let body = match read_json_body(body, 32 * 1024).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if has_siwc_marker(&body) {
        return siwc_not_supported();
    }
    let platform = match normalize_platform(body.get("platform")) {
        Ok(p) => p,
        Err(m) => return err(400, "invalid_platform", m),
    };
    let draft_scope_id = opt_str(body.get("draft_scope_id")).unwrap_or_default();
    let session_id = opt_str(body.get("session_id"))
        .or_else(|| opt_str(body.get("sessionId")))
        .unwrap_or_default();
    let code = opt_str(body.get("code"))
        .or_else(|| opt_str(body.get("auth_code")))
        .or_else(|| opt_str(body.get("callback")))
        .or_else(|| opt_str(body.get("callback_url")))
        .unwrap_or_default();
    if code.is_empty() {
        return err(400, "code_required", "请粘贴授权回调链接或授权码");
    }
    let proxy_id = opt_str(body.get("proxy_id"));
    let resolved = match cx.rt.resolve_import_proxy_by_id(proxy_id.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            return err(
                e.status,
                e.reason.as_deref().unwrap_or("proxy_required"),
                &e.message,
            );
        }
    };
    let now_ms = cx.now();
    let owner_user_id = normalize_owner(
        auth.user_id
            .as_ref()
            .map(|s| Value::String(s.clone()))
            .as_ref(),
    );
    let caller_role = auth.identity().role.as_str().to_owned();
    let draft_id = format!("draft_{}", random_hex_16());

    if platform == "openai" {
        if draft_scope_id.is_empty() || session_id.is_empty() {
            return err(
                400,
                "session_expired",
                "缺少授权会话信息，请重新生成授权链接",
            );
        }
        let target = match codex_target(&cx, &auth, &body) {
            Ok(target) => target,
            Err(e) => return e,
        };
        let scope = codex_scope(&draft_scope_id, resolved.proxy_id.as_deref(), &target);
        let exchanged = match cx
            .rt
            .draft_exchange_codex(&scope, &session_id, &code, &resolved.proxy_url)
            .await
        {
            Ok(v) => v,
            Err(e) if e.code == "session_vm_mismatch" => return proxy_mismatch(),
            Err(e) => return codex_err_response(e),
        };
        let tokens_json = exchanged.get("tokens_json").cloned().unwrap_or(Value::Null);
        if !tokens_json.is_object() {
            return err(502, "exchange_empty", "Codex OAuth 换票结果无效");
        }
        let profile = sanitize_codex_non_secret_profile(
            exchanged.get("profile").unwrap_or(&Value::Null),
            resolved.proxy_id.as_deref(),
            resolved.proxy_hint.as_deref(),
        );
        let draft = AuthDraft {
            draft_id: draft_id.clone(),
            platform: "openai".into(),
            credential_kind: "codex".into(),
            owner_user_id,
            caller_role,
            proxy_id: resolved.proxy_id.clone(),
            target,
            proxy_url: resolved.proxy_url,
            profile: profile.clone(),
            secret: DraftSecret::Codex {
                tokens_json,
                source: "codex_oauth".into(),
            },
            created_at_ms: now_ms,
            expires_at_ms: now_ms + DRAFT_TTL_MS,
        };
        AUTH_DRAFTS.insert(draft, now_ms);
        return ok(json!({
            "draft_id": draft_id,
            "expires_at": now_ms + DRAFT_TTL_MS,
            "platform": "openai",
            "credential_kind": "codex",
            "profile": profile,
        }));
    }

    let flavor_raw = opt_str(body.get("flavor")).unwrap_or_else(|| "cai".into());
    let flavor = normalize_oauth_flavor(&flavor_raw);
    let official_setup = looks_like_official_setup_token(&code);
    if !official_setup && (draft_scope_id.is_empty() || session_id.is_empty()) {
        return err(
            400,
            "session_expired",
            "缺少授权会话信息，请重新生成授权链接",
        );
    }
    let mut grant = match cx
        .rt
        .draft_exchange_claude(
            &draft_scope_id,
            &session_id,
            &code,
            &resolved.proxy_url,
            flavor,
        )
        .await
    {
        Ok(g) => g,
        Err(e) => {
            let code_s = e.code.as_deref().unwrap_or("");
            if matches!(
                code_s,
                "session_expired" | "session_vm_mismatch" | "code_required"
            ) {
                return err(400, code_s, &vm2_oauth::js::slice_utf16(&e.message, 240));
            }
            let (status, error) =
                vm2_oauth::oauth_auth::panel_import_error_payload(&e.message, e.code.as_deref());
            let status = if status == 500 { 502 } else { status };
            return json(st(status), &json!({ "ok": false, "error": error }));
        }
    };
    if !grant.oauth.is_object() {
        grant.oauth = json!({});
    }
    let oflavor = string_or_empty(grant.oauth.get("flavor"));
    let wants_setup =
        flavor == "setup_token" || oflavor == "setup_token" || oflavor == "setup-token";
    let credential_kind = if official_setup
        || oflavor == SETUP_TOKEN_FLAVOR
        || vm2_oauth::mode::is_official_setup_token_grant(&grant.oauth)
    {
        if let Some(m) = grant.oauth.as_object_mut() {
            m.insert("type".into(), json!("official-setup-token"));
            m.insert("mode".into(), json!("official-setup-token"));
        }
        "setup-token"
    } else if wants_setup {
        if let Some(m) = grant.oauth.as_object_mut() {
            m.insert("type".into(), json!("setup-token"));
            m.insert("mode".into(), json!("setup-token"));
            m.insert("oauth_registration".into(), json!("console"));
        }
        "setup-token"
    } else {
        "oauth"
    };
    if truthy(grant.oauth.get("access_token")) {
        grant.oauth = cx
            .rt
            .enrich_identity(grant.oauth, &resolved.proxy_url)
            .await;
    }
    let source = opt_str(grant.oauth.get("source")).unwrap_or_else(|| "oauth-auth-url".into());
    let profile = extract_claude_non_secret_profile(
        &grant.oauth,
        resolved.proxy_id.as_deref(),
        resolved.proxy_hint.as_deref(),
        credential_kind,
        &source,
    );
    let draft = AuthDraft {
        draft_id: draft_id.clone(),
        platform: "anthropic".into(),
        credential_kind: credential_kind.into(),
        owner_user_id,
        caller_role,
        proxy_id: resolved.proxy_id.clone(),
        target: Value::Null,
        proxy_url: resolved.proxy_url,
        profile: profile.clone(),
        secret: DraftSecret::Claude { grant, source },
        created_at_ms: now_ms,
        expires_at_ms: now_ms + DRAFT_TTL_MS,
    };
    AUTH_DRAFTS.insert(draft, now_ms);
    ok(json!({
        "draft_id": draft_id,
        "expires_at": now_ms + DRAFT_TTL_MS,
        "platform": "anthropic",
        "credential_kind": credential_kind,
        "profile": profile,
    }))
}

pub(super) fn build_manual_claude_oauth(
    manual: &Value,
    existing: &Value,
    now_ms: i64,
) -> Result<Option<(Value, Option<String>, bool)>, Response> {
    let session_key = opt_str(manual.get("session_key"))
        .or_else(|| opt_str(manual.get("sessionKey")))
        .unwrap_or_default();
    let access_token = opt_str(manual.get("access_token"))
        .or_else(|| opt_str(manual.get("token")))
        .unwrap_or_default();
    let api_key_raw = opt_str(manual.get("api_key"))
        .or_else(|| opt_str(manual.get("apiKey")))
        .unwrap_or_default();
    let requested = opt_str(manual.get("type"))
        .or_else(|| opt_str(manual.get("credential_mode")))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let export_doc = [manual.get("sub2api"), manual.get("account"), Some(manual)]
        .into_iter()
        .flatten()
        .find(|c| is_sub2api_account_export(Some(c), 0))
        .cloned();
    let key_probe = [&api_key_raw, &session_key, &access_token]
        .into_iter()
        .find(|s| !s.is_empty())
        .cloned()
        .unwrap_or_default();
    let wants_api_key = looks_like_console_api_key(Some(&json!(key_probe)))
        || requested == "apikey"
        || requested == "console";
    let inference = matches!(
        requested.as_str(),
        "inference" | "setup-token" | "setup_token"
    ) || opt_str(manual.get("scope"))
        .is_some_and(|s| s.eq_ignore_ascii_case("inference"));

    if !wants_api_key && session_key.is_empty() && export_doc.is_none() && access_token.is_empty() {
        return Ok(None);
    }
    if wants_api_key {
        let key = trim(&key_probe).to_owned();
        if !looks_like_console_api_key(Some(&json!(key))) {
            return Err(msg(400, "需要 sk-ant-api03-… Console API Key"));
        }
        let mut o = Map::new();
        o.insert("type".into(), json!("apikey"));
        o.insert("mode".into(), json!("apikey"));
        o.insert("api_key".into(), json!(key));
        o.insert("access_token".into(), json!(key));
        o.insert(
            "base_url".into(),
            manual
                .get("base_url")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!("https://api.anthropic.com")),
        );
        o.insert("source".into(), json!("console-api-key"));
        if let Some(s) = manual.get("auth_scheme").filter(|v| truthy(Some(v))) {
            o.insert("auth_scheme".into(), s.clone());
        }
        return Ok(Some((Value::Object(o), None, false)));
    }
    if !session_key.is_empty() {
        return Ok(Some((Value::Null, Some(session_key), inference)));
    }
    if let Some(doc) = &export_doc {
        return Ok(Some((
            sub2api_account_to_oauth(doc, existing, now_ms),
            None,
            inference,
        )));
    }
    let mut o = Map::new();
    o.insert("access_token".into(), json!(trim(&access_token)));
    o.insert(
        "refresh_token".into(),
        manual
            .get("refresh_token")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    o.insert(
        "expires_at".into(),
        manual
            .get("expires_at")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    o.insert(
        "email".into(),
        manual
            .get("email")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    o.insert(
        "account_uuid".into(),
        manual
            .get("account_uuid")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    o.insert(
        "org_uuid".into(),
        manual
            .get("org_uuid")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null),
    );
    let rt_text = opt_str(manual.get("refresh_token")).unwrap_or_default();
    if looks_like_official_setup_token(&access_token) || (inference && rt_text.is_empty()) {
        o.insert("type".into(), json!("official-setup-token"));
        o.insert("mode".into(), json!("official-setup-token"));
        o.insert("refresh_token".into(), json!(""));
        o.insert("scope".into(), json!("user:inference"));
        o.insert("source".into(), json!("claude-setup-token"));
        if !truthy(o.get("expires_at")) {
            o.insert(
                "expires_at".into(),
                json!(now_ms + 365 * 24 * 60 * 60 * 1000),
            );
        }
    } else if inference {
        o.insert("type".into(), json!("setup-token"));
        o.insert("mode".into(), json!("setup-token"));
        o.insert("source".into(), json!("claude-setup-token"));
    } else {
        o.insert("source".into(), json!("access-token"));
    }
    if let Some(s) = manual.get("auth_scheme").filter(|v| truthy(Some(v))) {
        o.insert("auth_scheme".into(), s.clone());
    }
    Ok(Some((Value::Object(o), None, inference)))
}
