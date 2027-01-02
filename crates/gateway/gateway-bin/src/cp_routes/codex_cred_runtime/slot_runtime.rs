use super::*;

const CODEX_OAUTH_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const CODEX_OAUTH_DESKTOP_AUTH_URL: &str = "https://chatgpt.com/codex/desktop-auth";
const CODEX_OAUTH_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const CODEX_APP_VERSION: &str = "0.180.0";
pub(super) const CODEX_OAUTH_SESSION_TTL_MS: i64 = 10 * 60 * 1000;
const CODEX_OAUTH_BATCH_SESSION_TTL_MS: i64 = 60 * 60 * 1000;
const MAX_CODEX_OAUTH_SESSIONS: usize = 1000;
const SURFACE_STABLE_ID_DOMAIN: &[u8] = b"openai/codex-desktop/surface-stable-id/v1\0";

fn derive_codex_surface_stable_id(installation_id: &str) -> String {
    let hex_clean: String = installation_id
        .trim()
        .chars()
        .filter(|c| *c != '-')
        .collect();
    let id_bytes: [u8; 16] =
        if hex_clean.len() == 32 && hex_clean.chars().all(|c| c.is_ascii_hexdigit()) {
            let mut buf = [0u8; 16];
            for i in 0..16 {
                buf[i] = u8::from_str_radix(&hex_clean[i * 2..i * 2 + 2], 16).unwrap_or(0);
            }
            buf
        } else {
            let d = Sha256::digest(
                if installation_id.trim().is_empty() {
                    "codex"
                } else {
                    installation_id.trim()
                }
                .as_bytes(),
            );
            let mut buf = [0u8; 16];
            buf.copy_from_slice(&d[..16]);
            buf
        };
    let mut hasher = Sha256::new();
    hasher.update(SURFACE_STABLE_ID_DOMAIN);
    hasher.update(id_bytes);
    let out = hasher.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&out[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Uuid::from_bytes(b).to_string()
}

fn build_codex_desktop_auth_url(
    state: &str,
    code_challenge: &str,
    installation_id: &str,
) -> String {
    let stable_id = derive_codex_surface_stable_id(installation_id);
    let mut inner = url::Url::parse(CODEX_OAUTH_AUTHORIZE_URL).expect("authorize url");
    inner
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CODEX_OAUTH_CLIENT_ID)
        .append_pair("redirect_uri", CODEX_OAUTH_REDIRECT_URI)
        .append_pair("scope", CODEX_OAUTH_SCOPE)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("state", state)
        .append_pair("originator", CODEX_OAUTH_ORIGINATOR)
        .append_pair("codex_app_version", CODEX_APP_VERSION)
        .append_pair("source_surface_stable_id", &stable_id)
        .append_pair("codex_origin_stable_id", &stable_id)
        .append_pair("codex_streamlined_login", "true");
    let mut outer = url::Url::parse(CODEX_OAUTH_DESKTOP_AUTH_URL).expect("desktop auth url");
    outer
        .query_pairs_mut()
        .append_pair("authorize_url", inner.as_str())
        .append_pair("codex_streamlined_login", "true")
        .append_pair("no_universal_links", "1");
    outer.to_string()
}

fn parse_codex_oauth_callback(raw: &str) -> (String, String) {
    let text = raw.trim();
    if text.is_empty() {
        return (String::new(), String::new());
    }
    if let Ok(parsed) = url::Url::parse(text) {
        let mut code = String::new();
        let mut state = String::new();
        for (k, v) in parsed.query_pairs() {
            if k == "code" {
                code = v.trim().to_owned();
            } else if k == "state" {
                state = v.trim().to_owned();
            }
        }
        return (code, state);
    }
    if let Some((left, right)) = text.split_once('#') {
        return (left.trim().to_owned(), right.trim().to_owned());
    }
    let query_part = text.split_once('?').map_or(text, |(_, q)| q);
    if query_part.contains("code=") {
        let mut code = String::new();
        let mut state = String::new();
        for (k, v) in url::form_urlencoded::parse(query_part.as_bytes()) {
            if k == "code" {
                code = v.trim().to_owned();
            } else if k == "state" {
                state = v.trim().to_owned();
            }
        }
        return (code, state);
    }
    (text.to_owned(), String::new())
}

#[async_trait]
impl SlotCredRuntime for GatewaySlotCredRuntime {
    fn routing(&self) -> Value {
        (*self.routing.current()).clone()
    }

    fn require_slot_proxy(&self, vm: &Value, body: &Value) -> Result<String, ProxyRefusal> {
        if let Some(raw) = body
            .get("proxy_url")
            .or_else(|| body.get("proxyUrl"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(raw.to_owned());
        }
        if let Some(url) = credential_proxy(vm).map_err(|e| ProxyRefusal {
            status: e.status,
            message: e.message,
            reason: Some(e.code),
        })? {
            return Ok(url);
        }
        Err(ProxyRefusal {
            status: 400,
            message: "虚拟机未绑定 SOCKS5，请先分配代理再生成授权链接".to_owned(),
            reason: Some("proxy_required".to_owned()),
        })
    }

    fn proxy_label(&self, _proxy_id: Option<&str>) -> Option<String> {
        None
    }

    fn supplier_tag(&self, vm_id: &str) -> Option<Value> {
        self.supplier_tags.get("vm", vm_id)
    }

    fn egress_view(&self, vm: &Value) -> EgressView {
        egress_view_for_vm(vm)
    }

    fn invalidate_live_credentials(&self) {
        self.trigger_resync("live_credentials_invalidated");
    }

    async fn generate_auth_url(
        &self,
        _vm_id: &str,
        _proxy_url: &str,
        _flavor: &Value,
    ) -> Result<Value, HelperError> {
        Err(HelperError::new(
            "claude_oauth_helper_unavailable",
            "Claude OAuth helper not configured on this gateway",
        ))
    }

    async fn exchange_auth_code(
        &self,
        _vm: &Value,
        _session_id: &str,
        _code: &str,
    ) -> Result<Grant, HelperError> {
        Err(HelperError::new(
            "claude_oauth_helper_unavailable",
            "Claude OAuth exchange not configured on this gateway",
        ))
    }

    async fn complete_setup_token(
        &self,
        _vm_id: &str,
        _session_id: &str,
        _code: &str,
    ) -> Result<Grant, HelperError> {
        Err(HelperError::new(
            "claude_oauth_helper_unavailable",
            "Claude setup-token not configured on this gateway",
        ))
    }

    async fn session_key_to_oauth(
        &self,
        _vm: &Value,
        _session_key: &str,
        _inference: bool,
    ) -> Result<Grant, HelperError> {
        Err(HelperError::new(
            "claude_oauth_helper_unavailable",
            "Claude sessionKey exchange not configured on this gateway",
        ))
    }

    async fn enrich_identity(&self, oauth: Value, _proxy_url: &str) -> Value {
        oauth
    }

    async fn finish_oauth_import(&self, _attempt: &str, _ok: bool) -> Option<Value> {
        None
    }

    fn ensure_machine_profile(
        &self,
        _vm: &mut Value,
        _account_uuid: Option<&str>,
        _email: Option<&str>,
        _org_uuid: Option<&str>,
        _timezone_hint: Option<&str>,
        _force_reseed: bool,
    ) -> ProfileEnsured {
        ProfileEnsured::default()
    }

    fn sync_claude_profile_json(&self, _vm: &Value, _wipe_account_state: bool) {}

    fn kernel_supports_machine_profile(&self, _vm: &Value, _health: Option<&Value>) -> bool {
        false
    }

    fn write_guest_machine_id(&self, _vm_id: &str, _machine_id: &str) {}

    fn apply_official_fingerprint(&self, _vm_id: &str) {}

    async fn sync_identity_timezone(&self, _vm: &Value, _telemetry: Option<bool>) {}

    fn host_native(&self, _vm: &Value) -> bool {
        true
    }

    fn host_supports_official_cc(&self, _vm: &Value) -> bool {
        false
    }

    async fn host_wipe_credentials(&self, _vm: &Value) {}

    async fn host_sync_credentials(&self, _vm: &Value) -> Result<(), String> {
        Ok(())
    }

    async fn host_sync_claude_profile(&self, _vm: &Value) {}

    fn custom_kvm_slot(&self, _vm: &Value) -> bool {
        false
    }

    async fn sync_custom_kvm(&self, _vm: &Value, _targets: &[&str]) {}

    fn proxy_desynced(&self, _vm: &Value) -> bool {
        false
    }

    fn adopt_pool_proxy(&self, _vm_id: &str, _existing: &mut Value) {}

    async fn kernel_health(&self, _vm: &Value, _timeout_ms: Option<u64>) -> Option<Value> {
        None
    }

    fn kernel_reachable(&self, _health: Option<&Value>) -> bool {
        false
    }

    fn kernel_busy(&self, _health: Option<&Value>) -> bool {
        false
    }

    async fn prepare_slot(&self, _vm: &Value, _reload: bool) -> Result<Value, String> {
        Ok(json!({ "type": "host" }))
    }

    fn write_kernel_config(&self, _vm: &Value, _publish: bool, _capabilities: Option<&Value>) {}

    async fn kernel_slot_reset(&self, _vm: &Value, _health: Option<&Value>) {}

    fn trigger_kernel_slot_reset(&self, _vm: &Value) {}

    async fn restart_kernel(&self, _vm: &Value) -> Value {
        json!({ "ok": true })
    }

    fn wrap_hop_inflight(&self, _vm: &Value) -> f64 {
        0.0
    }

    fn reload_kernel_when_idle(&self, _vm: &Value) {}

    async fn client_credentials_sync(&self, _vm: &Value) -> Value {
        json!({ "ok": true })
    }

    fn write_seed_files(
        &self,
        _vm: &Value,
        _existing_settings: Option<&Value>,
        _replace_env: Option<bool>,
    ) -> Value {
        json!({ "wrote": false })
    }

    fn host_kind(&self, _vm: &Value) -> String {
        "host".to_owned()
    }

    async fn host_seed_files(&self, _vm: &Value) -> Result<Value, String> {
        Ok(json!({ "files": {} }))
    }

    async fn host_sync_seed(&self, _vm: &Value) -> Result<Value, String> {
        Ok(json!({ "published": false }))
    }

    async fn telemetry_runtime(&self, _vm: &Value) -> Option<Value> {
        None
    }

    async fn telemetry_log(&self, _vm: &Value) -> Result<Value, String> {
        Ok(json!({ "entries": [], "status": "unavailable" }))
    }

    async fn timezone_from_proxy(&self, _vm_id: &str) -> Value {
        json!({ "ok": false })
    }

    async fn apply_native_telemetry(&self, _vm: &Value, _replace_env: bool) -> ServiceOutcome {
        json!({ "ok": true })
    }

    fn clear_auth_cooldowns(&self, _vm_id: &str, _account_id: &str) {}

    fn rebind_account(&self, _account_uuid: &str, _vm_id: &str, _email: Option<&str>) {}

    fn set_max_rpm(&self, _account_uuid: &str, _rpm: f64) {}

    fn ensure_slot(
        &self,
        _vm_id: &str,
        _email: Option<&str>,
        _display_name: Option<&str>,
    ) -> Option<Value> {
        None
    }

    fn sync_slot_metadata(&self, vm_id: &str, email: Option<&str>, clear_email: bool) {
        let mut patch = Map::new();
        if clear_email {
            patch.insert("email".into(), Value::Null);
        } else if let Some(e) = email.map(str::trim).filter(|s| !s.is_empty()) {
            patch.insert("email".into(), json!(e));
        } else {
            return;
        }
        let provider = self
            .vm_store
            .read(vm_id)
            .ok()
            .flatten()
            .map(|v| {
                if vm2_slot::kind::is_codex_vm(&JsValue::Object(v)) {
                    "openai"
                } else {
                    "anthropic"
                }
            })
            .unwrap_or("openai");
        let slot_id = vm2_slot::slot_code::canonical_slot_id(vm_id, provider);
        let store = Vm2Store::from_gateway(&self.gateway_store);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Ok(c) = store
                    .slot_identities()
                    .update_metadata(&slot_id, &patch)
                    .await
                {
                    c.publish(store.cache().as_ref());
                }
            });
        }
    }

    fn lifecycle(&self, _call: TrackerCall) {}

    async fn delete_sticky(&self, _vm_id: &str) {}

    fn reset_session_state(&self, _vm_id: &str, _account_id: Option<&str>, _epoch: f64) {}

    async fn sync_config_now(&self, reason: &str) {
        self.trigger_resync(reason);
    }

    async fn unrest_node(&self, vm_id: &str) {
        let is_codex = self
            .vm_store
            .read(vm_id)
            .ok()
            .flatten()
            .is_some_and(|v| vm2_slot::kind::is_codex_vm(&JsValue::Object(v)));
        let node_key = if is_codex {
            format!("codex_vm:{vm_id}")
        } else {
            format!("claude_vm:{vm_id}")
        };
        let _ = self.engine.unrest(UnrestRequest {
            node_key: NodeKey::from(node_key),
            model_scope: None,
            permanent_only: false,
            clear_ban: false,
            credential_replaced: true,
        });
    }

    fn account_repo_clear_email(&self, _vm_id: &str) {}

    fn schedule_official_cc(
        &self,
        _vm_id: &str,
        _mode: &str,
        _account_uuid: Option<&str>,
        _email: Option<&str>,
    ) -> Value {
        json!({ "scheduled": false })
    }

    fn probe_usage(&self, _vm_id: &str) {}

    async fn codex_generate_auth_url(
        &self,
        vm_id: &str,
        proxy_url: &str,
        body: &Value,
    ) -> Result<Value, CodexCredError> {
        if codex_siwc::is_siwc_flavor(body) {
            return self.siwc().generate(vm_id, proxy_url, body);
        }
        self.siwc().refuse_codex(vm_id)?;
        let proxy = match self
            .vm_store
            .read(vm_id)
            .map_err(|_| CodexCredError::new(500, "vm_read_failed", "读取槽位记录失败"))?
        {
            Some(record) => {
                let proxy = LoginProxy::for_slot(&to_serde(&JsValue::Object(record)))?;
                if !proxy.matches_url(proxy_url)
                    || clean_opt_str(body.get("expected_proxy_id"))
                        .is_some_and(|id| Some(id) != proxy.id)
                {
                    return Err(proxy_changed());
                }
                proxy
            }
            None if vm_id.starts_with("draft-") => LoginProxy::new(None, proxy_url),
            None => return Err(CodexCredError::new(404, "vm_not_found", "槽位不存在")),
        };
        let now_ms = CpRoutesState::now_ms();
        let state = random_b64url_32();
        let code_verifier = random_b64url_32();
        let code_challenge = sha256_b64url(&code_verifier);
        let session_id = Uuid::new_v4().simple().to_string();

        let explicit_install = body
            .get("installation_id")
            .or_else(|| body.get("installationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let install_id = explicit_install
            .or_else(|| {
                let comp_dir = self.project_root.join("data").join("computers").join(vm_id);
                let profile = vm2_slot::identity::unified::read_computer_profile(
                    &comp_dir.to_string_lossy(),
                )?;
                let profile_js = JsValue::Object(profile);
                let derived =
                    vm2_slot::identity::native::derive_codex_identity_from_computer_profile(
                        Some(&profile_js),
                        None,
                    );
                derived
                    .get("deviceId")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        let auth_url = build_codex_desktop_auth_url(&state, &code_challenge, &install_id);
        let ttl_ms = if flag(body, "batch") {
            CODEX_OAUTH_BATCH_SESSION_TTL_MS
        } else {
            CODEX_OAUTH_SESSION_TTL_MS
        };
        {
            let mut guard = self.pkce_sessions.lock();
            guard.retain(|_, s| now_ms <= s.expires_at_ms);
            if guard.len() >= MAX_CODEX_OAUTH_SESSIONS {
                if let Some(oldest_k) = guard
                    .iter()
                    .min_by_key(|(_, s)| s.created_at_ms)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest_k);
                }
            }
            guard.insert(
                session_id.clone(),
                CodexPkceSession {
                    proxy,
                    state: state.clone(),
                    code_verifier,
                    vm_id: vm_id.to_owned(),
                    created_at_ms: now_ms,
                    expires_at_ms: now_ms + ttl_ms,
                },
            );
        }

        Ok(json!({
            "auth_url": auth_url,
            "session_id": session_id,
            "state": state,
            "expires_at": now_ms + ttl_ms,
            "vm_id": vm_id,
            "flavor": "codex",
        }))
    }

    async fn codex_batch_preview(&self, body: &Value) -> Result<Value, CodexCredError> {
        self.preview_accounts(body)
    }

    async fn codex_exchange_auth_code(
        &self,
        vm: &Value,
        session_id: &str,
        code: &str,
        proxy_url: &str,
        body: &Value,
        _actor: &str,
    ) -> Result<Value, CodexCredError> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if vm_id.is_empty() {
            return Err(CodexCredError::new(400, "vm_required", "vm_id required"));
        }
        if codex_siwc::is_siwc_flavor(body) {
            return self.siwc().exchange(vm_id, session_id, code).await;
        }
        self.siwc().refuse_codex(vm_id)?;
        let now_ms = CpRoutesState::now_ms();
        let session = {
            let mut guard = self.pkce_sessions.lock();
            guard.retain(|_, s| now_ms <= s.expires_at_ms);
            guard.get(session_id).cloned()
        }
        .ok_or_else(|| {
            CodexCredError::new(
                400,
                "session_expired",
                "授权会话不存在或已过期，请重新生成授权链接",
            )
        })?;
        if session.vm_id != vm_id {
            return Err(CodexCredError::new(
                400,
                "session_vm_mismatch",
                "授权会话与当前虚拟机不匹配",
            ));
        }
        let (parsed_code, parsed_state) = parse_codex_oauth_callback(code);
        if parsed_code.is_empty() {
            return Err(CodexCredError::new(
                400,
                "code_required",
                "请粘贴 Codex 回调 URL 或授权码",
            ));
        }
        if !parsed_state.is_empty() && parsed_state != session.state {
            return Err(CodexCredError::new(
                400,
                "state_mismatch",
                "回调 state 与授权会话不匹配",
            ));
        }

        if !session.proxy.matches_url(proxy_url) || LoginProxy::for_slot(vm)? != session.proxy {
            self.pkce_sessions.lock().remove(session_id);
            return Err(proxy_changed());
        }
        let effective_px = normalize_proxy_url(Some(proxy_url));
        let routing_cur = self.routing.current();
        let ua = codex_user_agent_override(&routing_cur);
        let client = self
            .build_http_client(effective_px.as_deref(), Duration::from_secs(20))
            .map_err(|e| CodexCredError::new(502, "exchange_failed", e))?;
        let token_url = self.resolved_token_url();
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", CODEX_OAUTH_CLIENT_ID),
            ("code", parsed_code.as_str()),
            ("redirect_uri", CODEX_OAUTH_REDIRECT_URI),
            ("code_verifier", session.code_verifier.as_str()),
        ];
        let resp = client
            .post(&token_url)
            .header("accept", "application/json")
            .header(
                "user-agent",
                ua.as_deref().unwrap_or(CODEX_DEFAULT_USER_AGENT),
            )
            .form(&form)
            .send()
            .await
            .map_err(|_| {
                CodexCredError::new(
                    502,
                    "exchange_failed",
                    "Codex OAuth 换票失败，请重新生成授权链接",
                )
            })?;
        let status = resp.status().as_u16();
        let payload: Value = resp.json().await.unwrap_or(Value::Null);
        if status >= 400 {
            return Err(CodexCredError::new(
                502,
                "exchange_failed",
                "Codex OAuth 换票失败，请重新生成授权链接",
            ));
        }
        let access_token = payload
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if access_token.is_empty() {
            return Err(CodexCredError::new(
                502,
                "exchange_empty",
                "Codex OAuth 返回空 access_token",
            ));
        }
        let refresh_token = payload
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let id_token = payload
            .get("id_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let expires_at = payload
            .get("expires_in")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|s| CpRoutesState::now_ms() + (s * 1000.0) as i64);

        self.pkce_sessions.lock().remove(session_id);
        let current = self
            .vm_store
            .read(vm_id)
            .map_err(|_| proxy_changed())?
            .ok_or_else(proxy_changed)?;
        if LoginProxy::for_slot(&to_serde(&JsValue::Object(current)))? != session.proxy {
            return Err(proxy_changed());
        }
        let tokens = ParsedCodexTokens {
            access_token: access_token.to_owned(),
            refresh_token: refresh_token.to_owned(),
            id_token: id_token.to_owned(),
            expires_at,
            ..Default::default()
        };
        let _new_account = self.claim_new_account(vm_id, &tokens, body).await?;
        self.commit_codex_tokens(vm_id, &tokens, "codex-oauth", TokenCommit::Replace)
            .await
    }

    async fn codex_import_credential(
        &self,
        vm: &Value,
        body: &Value,
        proxy_url: &str,
        _actor: &str,
    ) -> Result<Value, CodexCredError> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if vm_id.is_empty() {
            return Err(CodexCredError::new(400, "vm_required", "vm_id required"));
        }
        self.siwc().refuse_codex(vm_id)?;
        let mut tokens = parse_codex_import_tokens(body)?;
        if flag(body, "skip_existing") {
            self.refuse_existing_account(vm_id, &tokens)?;
        }
        if tokens.access_token.is_empty() && !tokens.refresh_token.is_empty() {
            let effective_px = if !proxy_url.trim().is_empty() {
                Some(proxy_url.trim().to_owned())
            } else if let Some(raw) = body
                .get("proxy_url")
                .or_else(|| body.get("proxyUrl"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw.to_owned())
            } else {
                credential_proxy(vm)?
            };
            if effective_px.is_none() {
                return Err(CodexCredError::new(
                    400,
                    "proxy_required",
                    "虚拟机未绑定 SOCKS5，请先分配代理再换取 Access Token",
                ));
            }
            let exchanged = self
                .exchange_codex_refresh_token(vm, &tokens.refresh_token, effective_px.as_deref())
                .await
                .map_err(|fail| {
                    CodexCredError::new(
                        502,
                        fail.code,
                        "Refresh Token 换票失败，请检查 RT 或改用 OAuth / 账号文件。",
                    )
                })?;
            tokens.access_token = exchanged.access_token;
            tokens.refresh_token = exchanged.refresh_token;
            if !exchanged.id_token.is_empty() {
                tokens.id_token = exchanged.id_token;
            }
            if exchanged.expires_at.is_some() {
                tokens.expires_at = exchanged.expires_at;
            }
        }
        let load_source = body
            .get("mode")
            .or_else(|| body.get("import_mode"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("codex-import");
        let _new_account = self.claim_new_account(vm_id, &tokens, body).await?;
        self.commit_codex_import(vm_id, &tokens, load_source).await
    }

    async fn codex_edit_credential(
        &self,
        vm: &Value,
        body: &Value,
        _actor: &str,
    ) -> Result<Value, CodexCredError> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if vm_id.is_empty() {
            return Err(CodexCredError::new(400, "vm_required", "vm_id required"));
        }
        self.siwc().refuse_codex(vm_id)?;
        let tokens = parse_codex_import_tokens(body)?;
        self.commit_codex_import(vm_id, &tokens, "codex-edit").await
    }

    async fn codex_refresh_credential(&self, vm: &Value) -> Result<Value, CodexCredError> {
        let vm_id = vm
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if vm_id.is_empty() {
            return Err(CodexCredError::new(400, "vm_required", "vm_id required"));
        }

        if self.siwc().holds(vm_id) {
            return self.siwc().refresh(vm_id).await;
        }

        if self.codex_supervisor.mode() == CodexKernelMode::Shared {
            return self.refresh_via_shared_kernel(vm_id, vm).await;
        }

        self.refresh_per_slot(vm_id, vm).await
    }

    async fn draft_exchange_codex(
        &self,
        draft_scope_id: &str,
        session_id: &str,
        code: &str,
        proxy_url: &str,
    ) -> Result<Value, CodexCredError> {
        let now_ms = CpRoutesState::now_ms();
        let session = {
            let mut guard = self.pkce_sessions.lock();
            guard.retain(|_, s| now_ms <= s.expires_at_ms);
            guard.get(session_id).cloned()
        }
        .ok_or_else(|| {
            CodexCredError::new(
                400,
                "session_expired",
                "授权会话不存在或已过期，请重新生成授权链接",
            )
        })?;
        if session.vm_id != draft_scope_id {
            return Err(CodexCredError::new(
                400,
                "session_vm_mismatch",
                "授权会话与当前草稿不匹配",
            ));
        }
        let (parsed_code, parsed_state) = parse_codex_oauth_callback(code);
        if parsed_code.is_empty() {
            return Err(CodexCredError::new(
                400,
                "code_required",
                "请粘贴 Codex 回调 URL 或授权码",
            ));
        }
        if !parsed_state.is_empty() && parsed_state != session.state {
            return Err(CodexCredError::new(
                400,
                "state_mismatch",
                "回调 state 与授权会话不匹配",
            ));
        }
        if !session.proxy.matches_url(proxy_url) {
            self.pkce_sessions.lock().remove(session_id);
            return Err(proxy_changed());
        }
        let effective_px = (!proxy_url.trim().is_empty()).then(|| proxy_url.trim());
        let routing_cur = self.routing.current();
        let ua = codex_user_agent_override(&routing_cur);
        let client = self
            .build_http_client(effective_px, Duration::from_secs(20))
            .map_err(|e| CodexCredError::new(502, "exchange_failed", e))?;
        let token_url = self.resolved_token_url();
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", CODEX_OAUTH_CLIENT_ID),
            ("code", parsed_code.as_str()),
            ("redirect_uri", CODEX_OAUTH_REDIRECT_URI),
            ("code_verifier", session.code_verifier.as_str()),
        ];
        let resp = client
            .post(&token_url)
            .header("accept", "application/json")
            .header(
                "user-agent",
                ua.as_deref().unwrap_or(CODEX_DEFAULT_USER_AGENT),
            )
            .form(&form)
            .send()
            .await
            .map_err(|_| {
                CodexCredError::new(
                    502,
                    "exchange_failed",
                    "Codex OAuth 换票失败，请重新生成授权链接",
                )
            })?;
        let status = resp.status().as_u16();
        let payload: Value = resp.json().await.unwrap_or(Value::Null);
        if status >= 400 {
            return Err(CodexCredError::new(
                502,
                "exchange_failed",
                "Codex OAuth 换票失败，请重新生成授权链接",
            ));
        }
        let access_token = payload
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if access_token.is_empty() {
            return Err(CodexCredError::new(
                502,
                "exchange_empty",
                "Codex OAuth 返回空 access_token",
            ));
        }
        let refresh_token = payload
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let id_token = payload
            .get("id_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let expires_at = payload
            .get("expires_in")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|s| CpRoutesState::now_ms() + (s * 1000.0) as i64);

        self.pkce_sessions.lock().remove(session_id);
        let id_claims = decode_openai_jwt_full(id_token);
        let access_claims = decode_openai_jwt_full(access_token);
        let email = id_claims.email.or(access_claims.email);
        let chatgpt_account_id = id_claims
            .chatgpt_account_id
            .or(access_claims.chatgpt_account_id);
        let plan_type = if id_claims.has_plan_type {
            id_claims.chatgpt_plan_type
        } else {
            access_claims.chatgpt_plan_type
        };
        let sub_until = if id_claims.has_active_until {
            id_claims.chatgpt_subscription_active_until
        } else {
            access_claims.chatgpt_subscription_active_until
        };
        let token_expires_at = expires_at
            .or(access_claims.expires_at_ms)
            .or(id_claims.expires_at_ms);

        Ok(json!({
            "tokens_json": {
                "tokens": {
                    "access_token": access_token,
                    "refresh_token": refresh_token,
                    "id_token": id_token,
                },
                "expires_at": token_expires_at,
            },
            "profile": {
                "email": email,
                "chatgpt_account_id": chatgpt_account_id,
                "chatgpt_plan_type": plan_type,
                "plan_type": plan_type,
                "chatgpt_subscription_active_until": sub_until,
                "has_refresh": !refresh_token.is_empty(),
                "token_expires_at": token_expires_at,
            }
        }))
    }
}
