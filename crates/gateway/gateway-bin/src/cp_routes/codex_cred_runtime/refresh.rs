use super::*;

pub(crate) const CODEX_REFRESH_BACKOFF_BASE_429_MS: i64 = 5_000;
pub(crate) const CODEX_REFRESH_BACKOFF_BASE_403_408_MS: i64 = 5_000;
pub(crate) const CODEX_REFRESH_BACKOFF_BASE_5XX_MS: i64 = 2_000;
pub(crate) const CODEX_REFRESH_BACKOFF_MAX_MS: i64 = 60_000;
const CODEX_REFRESH_BACKOFF_MIN_MS: i64 = 1_000;
const CODEX_REFRESH_BACKOFF_MAX_ENTRIES: usize = 2_048;

#[derive(Clone, Debug)]
struct SlotBackoffState {
    consecutive_failures: u32,
    backoff_until_ms: i64,
    last_status: u16,
}

#[derive(Default)]
pub(crate) struct CodexRefreshBackoff {
    slots: Mutex<HashMap<String, SlotBackoffState>>,
}

impl CodexRefreshBackoff {
    pub(crate) fn remaining_ms(&self, vm_id: &str, now_ms: i64) -> Option<i64> {
        let key = vm_id.trim();
        if key.is_empty() {
            return None;
        }
        let mut guard = self.slots.lock();
        let entry = guard.get(key)?;
        let rem = entry.backoff_until_ms.saturating_sub(now_ms);
        if rem > 0 {
            Some(rem)
        } else {
            if now_ms.saturating_sub(entry.backoff_until_ms) > CODEX_REFRESH_BACKOFF_MAX_MS {
                guard.remove(key);
            }
            None
        }
    }

    pub(crate) fn record_transient_failure(
        &self,
        vm_id: &str,
        status: u16,
        retry_after_ms: Option<i64>,
        now_ms: i64,
    ) -> i64 {
        let key = vm_id.trim();
        if key.is_empty() || !(matches!(status, 0 | 403 | 408 | 429) || status >= 500) {
            return 0;
        }
        let mut guard = self.slots.lock();
        if !guard.contains_key(key) && guard.len() >= CODEX_REFRESH_BACKOFF_MAX_ENTRIES {
            guard.retain(|_, v| v.backoff_until_ms > now_ms);
            if guard.len() >= CODEX_REFRESH_BACKOFF_MAX_ENTRIES {
                if let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.backoff_until_ms)
                    .map(|(k, _)| k.clone())
                {
                    guard.remove(&oldest);
                }
            }
        }
        let entry = guard.entry(key.to_owned()).or_insert(SlotBackoffState {
            consecutive_failures: 0,
            backoff_until_ms: 0,
            last_status: status,
        });
        if entry.backoff_until_ms > 0
            && now_ms.saturating_sub(entry.backoff_until_ms) > CODEX_REFRESH_BACKOFF_MAX_MS
        {
            entry.consecutive_failures = 0;
        }
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        entry.last_status = status;
        let base = match status {
            429 => CODEX_REFRESH_BACKOFF_BASE_429_MS,
            403 | 408 => CODEX_REFRESH_BACKOFF_BASE_403_408_MS,
            _ => CODEX_REFRESH_BACKOFF_BASE_5XX_MS,
        };
        let shift = entry.consecutive_failures.saturating_sub(1).min(5);
        let exp_delay = base.saturating_mul(1_i64 << shift);
        let delay = retry_after_ms
            .filter(|&ms| ms > 0)
            .map(|ms| exp_delay.max(ms))
            .unwrap_or(exp_delay)
            .clamp(CODEX_REFRESH_BACKOFF_MIN_MS, CODEX_REFRESH_BACKOFF_MAX_MS);
        entry.backoff_until_ms = now_ms.saturating_add(delay);
        delay
    }

    pub(crate) fn clear(&self, vm_id: &str) {
        let key = vm_id.trim();
        if !key.is_empty() {
            self.slots.lock().remove(key);
        }
    }
}

pub(crate) fn parse_retry_after_ms(header_val: Option<&str>, now_ms: i64) -> Option<i64> {
    let raw = header_val?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<i64>() {
        if secs <= 0 {
            return None;
        }
        return Some(
            secs.saturating_mul(1_000)
                .clamp(CODEX_REFRESH_BACKOFF_MIN_MS, CODEX_REFRESH_BACKOFF_MAX_MS),
        );
    }
    if let Some(target_ms) = parse_http_date_ms(raw) {
        let delta = target_ms.saturating_sub(now_ms);
        if delta > 0 {
            return Some(delta.clamp(CODEX_REFRESH_BACKOFF_MIN_MS, CODEX_REFRESH_BACKOFF_MAX_MS));
        }
    }
    None
}

fn parse_http_date_ms(raw: &str) -> Option<i64> {
    let (_, rest) = raw.split_once(',')?;
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 5 || !parts[4].eq_ignore_ascii_case("gmt") {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month: i64 = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let mut hms = parts[3].split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let min: i64 = hms.next()?.parse().ok()?;
    let sec: i64 = hms.next()?.parse().ok()?;
    if hms.next().is_some()
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + hour) * 60 + min) * 60_000 + sec * 1_000)
}

fn extract_oauth_error_details(payload: &Value, raw_text: &str) -> (String, Option<String>) {
    let mut parts: Vec<String> = Vec::new();
    let mut description: Option<String> = None;
    if let Some(obj) = payload.as_object() {
        if let Some(err_val) = obj.get("error") {
            match err_val {
                Value::String(s) if !s.trim().is_empty() => {
                    parts.push(s.trim().to_owned());
                }
                Value::Object(eo) => {
                    for k in ["code", "type", "error", "message"] {
                        if let Some(s) = clean_opt_str(eo.get(k)) {
                            parts.push(s);
                        }
                    }
                    description =
                        clean_opt_str(eo.get("message")).or_else(|| clean_opt_str(eo.get("code")));
                }
                _ => {}
            }
        }
        if let Some(s) = clean_opt_str(obj.get("error_description")) {
            if description.is_none() {
                description = Some(s.clone());
            }
            parts.push(s);
        }
        if let Some(s) = clean_opt_str(obj.get("code")) {
            parts.push(s);
        }
        if let Some(s) = clean_opt_str(obj.get("message")) {
            if description.is_none() {
                description = Some(s.clone());
            }
            parts.push(s);
        }
        if description.is_none() {
            description = clean_opt_str(obj.get("error"));
        }
    }
    if parts.is_empty() && !raw_text.trim().is_empty() {
        let trimmed = raw_text.trim();
        parts.push(trimmed.to_owned());
        if description.is_none() {
            description = Some(trimmed.chars().take(300).collect());
        }
    }
    (parts.join(" "), description)
}

fn is_permanent_revocation_error(status: u16, blob: &str) -> bool {
    if !matches!(status, 400 | 401 | 403) {
        return false;
    }
    let lower = blob.to_ascii_lowercase();
    [
        "token_revoked",
        "invalidated oauth token",
        "token has been revoked",
        "oauth_revoked",
        "invalid_grant",
        "refresh_token_reused",
        "refresh_token_expired",
        "reauth_required",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub(super) fn is_shared_kernel_revocation(code: &str, status: u16, message: &str) -> bool {
    let lower_code = code.trim().to_ascii_lowercase();
    if matches!(
        lower_code.as_str(),
        "reauth_required"
            | "oauth_revoked"
            | "token_revoked"
            | "invalid_grant"
            | "refresh_token_reused"
            | "refresh_token_expired"
    ) {
        return true;
    }
    is_permanent_revocation_error(status, message)
}

impl GatewaySlotCredRuntime {
    pub(crate) async fn lock_grant(&self, vm_id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        Some(
            self.codex_per_slot_refresher
                .as_ref()?
                .slot_lock(vm_id)
                .lock_owned()
                .await,
        )
    }

    pub(super) fn check_grant(
        &self,
        vm_id: &str,
        grant: &scheduler_proto::CodexGrant,
    ) -> Result<(), CodexCredError> {
        let current = self
            .vm_store
            .read(vm_id)
            .map_err(|_| CodexCredError::new(500, "vm_read_failed", "读取槽位记录失败"))?
            .ok_or_else(|| CodexCredError::new(404, "vm_not_found", "VM not found"))?;
        if record_grant(&current) != *grant {
            return Err(CodexCredError::new(
                409,
                "account_changed",
                "槽位授权已更换",
            ));
        }
        Ok(())
    }

    pub(super) async fn exchange_codex_refresh_token(
        &self,
        vm: &Value,
        refresh_token: &str,
        proxy_url: Option<&str>,
    ) -> Result<ParsedCodexTokens, CodexRefreshFailure> {
        let rt = refresh_token.trim();
        if rt.is_empty() {
            return Err(CodexRefreshFailure {
                status: 400,
                code: "missing_refresh_token",
                message: "GPT 槽没有 refresh_token，请重新导入 OAuth".to_owned(),
                description: None,
                revoked: false,
                retry_after_ms: None,
            });
        }
        let routing_cur = self.routing.current();
        let ua = codex_user_agent_override(&routing_cur);
        let client = self
            .build_http_client(proxy_url, Duration::from_secs(20))
            .map_err(|e| CodexRefreshFailure {
                status: 502,
                code: "refresh_failed",
                message: e,
                description: None,
                revoked: false,
                retry_after_ms: None,
            })?;
        let token_url = self.resolved_token_url();
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", rt),
            ("client_id", CODEX_OAUTH_CLIENT_ID),
            ("scope", CODEX_OAUTH_SCOPE),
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
            .map_err(|e| {
                let (code, message) = if e.is_connect()
                    && is_local_egress_proxy(vm.get("proxy"))
                    && vm2_hostports::host::node_id(vm).is_some()
                {
                    (
                        "node_egress_unavailable",
                        "节点 SOCKS5 出口连接失败".to_owned(),
                    )
                } else {
                    ("refresh_failed", format!("GPT OAuth 刷新失败: {e}"))
                };
                CodexRefreshFailure {
                    status: 502,
                    code,
                    message,
                    description: None,
                    revoked: false,
                    retry_after_ms: None,
                }
            })?;
        let status = resp.status().as_u16();
        let retry_after_ms = parse_retry_after_ms(
            resp.headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            CpRoutesState::now_ms(),
        );
        let raw_text = resp.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&raw_text).unwrap_or(Value::Null);
        if status >= 400 {
            let (blob, description) = extract_oauth_error_details(&payload, &raw_text);
            if is_permanent_revocation_error(status, &blob) {
                return Err(CodexRefreshFailure {
                    status,
                    code: "oauth_revoked",
                    message: "GPT OAuth 凭证已被吊销，需重新授权导入".to_owned(),
                    description: description.or_else(|| Some("oauth_revoked".to_owned())),
                    revoked: true,
                    retry_after_ms: None,
                });
            }
            if status == 401 || status == 403 {
                return Err(CodexRefreshFailure {
                    status,
                    code: "refresh_rejected",
                    message: "GPT OAuth 刷新失败，请重新导入".to_owned(),
                    description,
                    revoked: false,
                    retry_after_ms: if status == 403 { retry_after_ms } else { None },
                });
            }
            return Err(CodexRefreshFailure {
                status,
                code: "refresh_failed",
                message: "GPT OAuth 刷新失败，请重新导入".to_owned(),
                description,
                revoked: false,
                retry_after_ms,
            });
        }
        let access = payload
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if access.is_empty() {
            return Err(CodexRefreshFailure {
                status: 502,
                code: "refresh_empty",
                message: "GPT OAuth 刷新返回空 token".to_owned(),
                description: None,
                revoked: false,
                retry_after_ms: None,
            });
        }
        let next_refresh = payload
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(rt);
        let id_tok = payload
            .get("id_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let expires_at = payload
            .get("expires_in")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|s| CpRoutesState::now_ms() + (s * 1000.0) as i64)
            .or_else(|| decode_openai_jwt_full(access).expires_at_ms)
            .or_else(|| {
                (!id_tok.is_empty())
                    .then(|| decode_openai_jwt_full(id_tok).expires_at_ms)
                    .flatten()
            });
        Ok(ParsedCodexTokens {
            access_token: access.to_owned(),
            refresh_token: next_refresh.to_owned(),
            id_token: id_tok.to_owned(),
            expires_at,
            ..Default::default()
        })
    }

    pub(super) async fn refresh_per_slot_when(
        &self,
        vm_id: &str,
        vm: &Value,
        automatic: Option<AutomaticRefresh<'_>>,
    ) -> Result<Value, CodexCredError> {
        let _guard = self.lock_grant(vm_id).await;
        self.check_grant(vm_id, &refresh_grant(vm))?;
        if let Some(check) = automatic
            && let Some(out) = self.skip_automatic_refresh(vm_id, check)?
        {
            return Ok(out);
        }
        if automatic.is_none()
            && let Some(rem_ms) = self
                .refresh_backoff
                .remaining_ms(vm_id, CpRoutesState::now_ms())
        {
            return Err(CodexCredError::new(
                429,
                "refresh_backoff",
                format!(
                    "GPT OAuth 刷新处于短期退避中，请 {} 秒后重试",
                    (rem_ms + 999) / 1000
                ),
            ));
        }
        let accounts = read_codex_accounts(&self.project_root, vm_id);
        let refresh_tok = accounts
            .first()
            .and_then(|a| a.get("refresh_token"))
            .or_else(|| vm.get("codex").and_then(|c| c.get("refresh_token")))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        if refresh_tok.is_empty() {
            return Err(CodexCredError::new(
                400,
                "credential_mode_unsupported",
                "GPT 槽没有 refresh_token，请重新导入 OAuth",
            ));
        }

        let Some(proxy_url) = credential_proxy(vm)? else {
            return Err(CodexCredError::new(
                400,
                "proxy_required",
                "GPT 槽未绑定 SOCKS5",
            ));
        };

        let account = refresh_grant(vm);
        let tokens = match self
            .exchange_codex_refresh_token(vm, &refresh_tok, Some(&proxy_url))
            .await
        {
            Ok(t) => {
                self.refresh_backoff.clear(vm_id);
                t
            }
            Err(fail) => {
                if fail.revoked {
                    self.refresh_backoff.clear(vm_id);
                    self.mark_codex_grant_dead(
                        vm_id,
                        account,
                        fail.description.as_deref().unwrap_or("oauth_revoked"),
                        Some(fail.status),
                    )
                    .await;
                } else if fail.code != "node_egress_unavailable" {
                    self.refresh_backoff.record_transient_failure(
                        vm_id,
                        fail.status,
                        fail.retry_after_ms,
                        CpRoutesState::now_ms(),
                    );
                }
                return Err(CodexCredError::new(502, fail.code, fail.message));
            }
        };

        let mut out = self
            .commit_codex_tokens(
                vm_id,
                &tokens,
                "codex-refresh",
                TokenCommit::Refresh(&account),
            )
            .await?;
        if let Some(ref refresher) = self.codex_per_slot_refresher {
            refresher.record_rotation(vm_id, &tokens.access_token);
        }
        if let Some(m) = out.as_object_mut() {
            m.insert("refreshed".into(), json!(true));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
