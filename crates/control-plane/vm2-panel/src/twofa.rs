//! Optional TOTP two-factor sign-in, a port of `src/lib/core/panel-2fa.mjs` (lines 23-456:
//! `twoFactorKey`, `isTwoFactorEnabled`, `twoFactorStatus`, `normalizeRecoveryCode`,
//! `beginTwoFactorSetup`, `confirmTwoFactorSetup`, `disableTwoFactor`, `regenerateRecoveryCodes`,
//! the attempt throttle, `verifyTwoFactorCode`, `issueTwoFactorChallenge`, `consumeTwoFactorChallenge`).
//!
//! State lives in `settings` under `panel_2fa:<lower(trim(username))>`; secret and recovery-code
//! hashes are `enc:v1` strings ([`crate::password::encrypt_string`]). The sign-in challenge is
//! `base64url(JSON{u,exp,n,c}).base64url(HMAC-SHA256(settings.panel_2fa_challenge_secret, payload))`,
//! so Node- and Rust-issued challenges are interchangeable.
//!
//! Node runs these read-modify-write sequences inside one event-loop turn; here every operation on
//! one account is serialized by a per-account async lock so replay protection keeps holding.

use crate::jscompat_local::{
    iso_from_ms, js_string, js_trim, node_base64_decode, random_below, random_bytes,
    timing_safe_eq, truthy,
};
use crate::password::{decrypt_string, encrypt_string};
use crate::store::{SettingsStore, StoreError};
use crate::totp::{self, TotpOptions};
use base64::Engine as _;
use hmac::{Hmac, Mac};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

const KEY_PREFIX: &str = "panel_2fa:";
pub const CHALLENGE_SECRET_KEY: &str = "panel_2fa_challenge_secret";
pub const CHALLENGE_TTL_MS: i64 = 5 * 60 * 1000;
const RECOVERY_CODE_COUNT: usize = 10;
const RECOVERY_GROUP: usize = 5;
const MAX_ATTEMPTS: u32 = 5;
const ATTEMPT_WINDOW_MS: i64 = 15 * 60 * 1000;
const RECOVERY_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// `TwoFactorError` (and the `totp_failed` fallback the panel route uses for any other error).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TwoFactorError {
    pub message: String,
    pub code: &'static str,
    pub status: u16,
}

impl TwoFactorError {
    fn new(message: impl Into<String>, code: &'static str, status: u16) -> Self {
        Self {
            message: message.into(),
            code,
            status,
        }
    }

    /// Any non-`TwoFactorError` (TOTP option errors, storage failures) as `twoFactorFailure` renders it.
    pub fn foreign(message: impl Into<String>) -> Self {
        Self::new(message, "totp_failed", 400)
    }
}

impl From<StoreError> for TwoFactorError {
    fn from(e: StoreError) -> Self {
        Self::foreign(e.to_string())
    }
}

impl From<totp::TotpError> for TwoFactorError {
    fn from(e: totp::TotpError) -> Self {
        Self::foreign(e.message)
    }
}

impl std::fmt::Display for TwoFactorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TwoFactorError {}

/// `twoFactorKey(username)`.
pub fn two_factor_key(username: &str) -> String {
    format!("{KEY_PREFIX}{}", js_trim(username).to_lowercase())
}

/// `normalizeRecoveryCode(code)`.
pub fn normalize_recovery_code(code: &str) -> String {
    code.to_uppercase()
        .chars()
        .filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        .collect()
}

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// `twoFactorStatus(username)`.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct TwoFactorStatus {
    pub enabled: bool,
    pub pending: bool,
    pub confirmed_at: Value,
    pub recovery_total: usize,
    pub recovery_remaining: usize,
    pub digits: Value,
    pub period: Value,
}

/// `beginTwoFactorSetup` result.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct TwoFactorSetup {
    pub secret: String,
    pub uri: String,
    pub digits: u32,
    pub period: u64,
    pub algorithm: &'static str,
}

/// `verifyTwoFactorCode` result.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct VerifiedCode {
    pub ok: bool,
    pub method: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_remaining: Option<usize>,
}

/// `issueTwoFactorChallenge` result.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Challenge {
    pub challenge: String,
    pub expires_in: i64,
}

/// `consumeTwoFactorChallenge` result.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenedChallenge {
    pub username: String,
    pub claims: Value,
}

#[derive(Clone, Copy, Debug)]
struct Attempt {
    count: u32,
    first: i64,
}

/// The 2FA service. Clock values are passed in (ms since epoch).
pub struct TwoFactorService {
    settings: Arc<dyn SettingsStore>,
    db_secret: String,
    attempts: Mutex<HashMap<String, Attempt>>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

fn rec_get<'a>(rec: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    rec.get(key)
}

fn options_of(rec: &Map<String, Value>) -> TotpOptions {
    let num = |k: &str| -> Option<f64> {
        let v = rec_get(rec, k);
        if !truthy(v) {
            return None;
        }
        Some(v.and_then(Value::as_f64).unwrap_or(f64::NAN))
    };
    TotpOptions {
        digits: num("digits"),
        period: num("period"),
        algorithm: {
            let v = rec_get(rec, "algorithm");
            truthy(v).then(|| js_string(v))
        },
        skew: Some(totp::DEFAULT_SKEW as f64),
    }
}

fn status_of(rec: Option<&Map<String, Value>>) -> TwoFactorStatus {
    let get = |k: &str| rec.and_then(|r| r.get(k));
    let recovery: &[Value] = match get("recovery") {
        Some(Value::Array(items)) => items,
        _ => &[],
    };
    let enabled = truthy(get("enabled")) && truthy(get("secret"));
    let pending = rec.is_some() && !truthy(get("enabled")) && truthy(get("secret"));
    let or_default = |k: &str, d: Value| {
        if truthy(get(k)) {
            get(k).cloned().unwrap_or(d)
        } else {
            d
        }
    };
    TwoFactorStatus {
        enabled,
        pending,
        confirmed_at: or_default("confirmed_at", Value::Null),
        recovery_total: recovery.len(),
        recovery_remaining: recovery
            .iter()
            .filter(|item| !truthy(item.as_object().and_then(|o| o.get("used_at"))))
            .count(),
        digits: or_default("digits", json!(totp::DEFAULT_DIGITS)),
        period: or_default("period", json!(totp::DEFAULT_PERIOD)),
    }
}

fn format_recovery_code() -> String {
    let mut out = String::with_capacity(RECOVERY_GROUP * 2 + 1);
    for i in 0..RECOVERY_GROUP * 2 {
        if i == RECOVERY_GROUP {
            out.push('-');
        }
        out.push(RECOVERY_ALPHABET[random_below(RECOVERY_ALPHABET.len() as u32) as usize] as char);
    }
    out
}

fn sign(secret: &str, payload: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac accepts any key");
    mac.update(payload.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

fn invalid_challenge() -> TwoFactorError {
    TwoFactorError::new(
        "验证会话无效，请重新登录",
        "totp_challenge_invalid",
        crate::auth::CHALLENGE_REJECTED_STATUS,
    )
}

impl TwoFactorService {
    /// `db_secret`: `VM2API_DB_SECRET || KIN_DB_SECRET`, or `"undefined"` like Node.
    pub fn new(settings: Arc<dyn SettingsStore>, db_secret: impl Into<String>) -> Self {
        Self {
            settings,
            db_secret: db_secret.into(),
            attempts: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
        }
    }

    fn account_lock(&self, username: &str) -> Arc<tokio::sync::Mutex<()>> {
        let key = js_trim(username).to_lowercase();
        let mut locks = self.locks.lock();
        if locks.len() > 4096 {
            locks.retain(|_, l| Arc::strong_count(l) > 1);
        }
        locks.entry(key).or_default().clone()
    }

    async fn load_record(
        &self,
        username: &str,
    ) -> Result<Option<Map<String, Value>>, TwoFactorError> {
        let name = js_trim(username);
        if name.is_empty() {
            return Ok(None);
        }
        match self.settings.get(&two_factor_key(name)).await? {
            Some(Value::Object(map)) => Ok(Some(map)),
            // `typeof rec === 'object'` also admits arrays; they carry no fields, like an empty record.
            Some(Value::Array(_)) => Ok(Some(Map::new())),
            _ => Ok(None),
        }
    }

    async fn save_record(
        &self,
        username: &str,
        rec: &Map<String, Value>,
        now_ms: i64,
    ) -> Result<(), TwoFactorError> {
        self.settings
            .set(
                &two_factor_key(username),
                &Value::Object(rec.clone()),
                &iso_from_ms(now_ms),
            )
            .await?;
        Ok(())
    }

    fn read_secret(&self, rec: &Map<String, Value>) -> Result<String, TwoFactorError> {
        let v = rec.get("secret");
        if !truthy(v) {
            return Ok(String::new());
        }
        match decrypt_string(&js_string(v), &self.db_secret) {
            Ok(plain) => Ok(totp::normalize_secret(&plain)),
            Err(_) => Err(TwoFactorError::new(
                "两步验证密钥无法解密，请联系管理员重置",
                "totp_secret_unreadable",
                500,
            )),
        }
    }

    fn mint_recovery_codes(&self) -> (Vec<String>, Vec<Value>) {
        let mut plain: Vec<String> = Vec::with_capacity(RECOVERY_CODE_COUNT);
        let mut stored = Vec::with_capacity(RECOVERY_CODE_COUNT);
        while plain.len() < RECOVERY_CODE_COUNT {
            let code = format_recovery_code();
            if plain.contains(&code) {
                continue;
            }
            let hash = encrypt_string(
                &sha256_hex(&normalize_recovery_code(&code)),
                &self.db_secret,
            );
            stored.push(json!({ "hash": hash, "used_at": null }));
            plain.push(code);
        }
        (plain, stored)
    }

    fn recovery_hash(&self, item: &Value) -> String {
        let h = item.as_object().and_then(|o| o.get("hash"));
        if !truthy(h) {
            return String::new();
        }
        decrypt_string(&js_string(h), &self.db_secret).unwrap_or_default()
    }

    /// `isTwoFactorEnabled(username)`.
    pub async fn is_enabled(&self, username: &str) -> Result<bool, TwoFactorError> {
        let rec = self.load_record(username).await?;
        Ok(rec.is_some_and(|r| truthy(r.get("enabled")) && truthy(r.get("secret"))))
    }

    /// `twoFactorStatus(username)`.
    pub async fn status(&self, username: &str) -> Result<TwoFactorStatus, TwoFactorError> {
        let rec = self.load_record(username).await?;
        Ok(status_of(rec.as_ref()))
    }

    /// `beginTwoFactorSetup(username, { issuer, account })`.
    pub async fn begin_setup(
        &self,
        username: &str,
        issuer: &str,
        account: &str,
        now_ms: i64,
    ) -> Result<TwoFactorSetup, TwoFactorError> {
        let name = js_trim(username);
        if name.is_empty() {
            return Err(TwoFactorError::new("缺少用户名", "invalid_user", 400));
        }
        let lock = self.account_lock(name);
        let _guard = lock.lock().await;
        if let Some(existing) = self.load_record(name).await? {
            if truthy(existing.get("enabled")) && truthy(existing.get("secret")) {
                return Err(TwoFactorError::new(
                    "两步验证已开启，请先关闭再重新绑定",
                    "totp_already_enabled",
                    409,
                ));
            }
        }
        let secret = totp::generate_secret();
        let mut rec = Map::new();
        rec.insert("enabled".into(), json!(false));
        rec.insert(
            "secret".into(),
            json!(encrypt_string(&secret, &self.db_secret)),
        );
        rec.insert("digits".into(), json!(totp::DEFAULT_DIGITS));
        rec.insert("period".into(), json!(totp::DEFAULT_PERIOD));
        rec.insert("algorithm".into(), json!("SHA1"));
        rec.insert("created_at".into(), json!(iso_from_ms(now_ms)));
        rec.insert("confirmed_at".into(), Value::Null);
        rec.insert("last_counter".into(), Value::Null);
        rec.insert("recovery".into(), json!([]));
        self.save_record(name, &rec, now_ms).await?;
        let account = if account.is_empty() { name } else { account };
        let uri = totp::build_otpauth_uri(&secret, issuer, account, &TotpOptions::default())?;
        Ok(TwoFactorSetup {
            secret,
            uri,
            digits: totp::DEFAULT_DIGITS,
            period: totp::DEFAULT_PERIOD,
            algorithm: "SHA1",
        })
    }

    /// `confirmTwoFactorSetup(username, code)` -> recovery codes.
    pub async fn confirm_setup(
        &self,
        username: &str,
        code: &str,
        now_ms: i64,
    ) -> Result<Vec<String>, TwoFactorError> {
        let name = js_trim(username);
        let lock = self.account_lock(name);
        let _guard = lock.lock().await;
        let rec = self.load_record(name).await?;
        let Some(mut rec) = rec.filter(|r| truthy(r.get("secret"))) else {
            return Err(TwoFactorError::new(
                "请先获取绑定密钥",
                "totp_setup_missing",
                409,
            ));
        };
        if truthy(rec.get("enabled")) {
            return Err(TwoFactorError::new(
                "两步验证已开启",
                "totp_already_enabled",
                409,
            ));
        }
        let secret = self.read_secret(&rec)?;
        let counter = totp::match_counter(code, &secret, now_ms, &options_of(&rec))?;
        let Some(counter) = counter else {
            return Err(TwoFactorError::new(
                "验证码不正确",
                "totp_invalid_code",
                400,
            ));
        };
        let (plain, stored) = self.mint_recovery_codes();
        rec.insert("enabled".into(), json!(true));
        rec.insert("confirmed_at".into(), json!(iso_from_ms(now_ms)));
        rec.insert("last_counter".into(), json!(counter));
        rec.insert("recovery".into(), Value::Array(stored));
        self.save_record(name, &rec, now_ms).await?;
        self.clear_attempts(name);
        Ok(plain)
    }

    /// `disableTwoFactor(username)`.
    pub async fn disable(&self, username: &str) -> Result<bool, TwoFactorError> {
        let name = js_trim(username);
        let lock = self.account_lock(name);
        let _guard = lock.lock().await;
        if self.load_record(name).await?.is_none() {
            return Ok(false);
        }
        self.settings.remove(&two_factor_key(name)).await?;
        self.clear_attempts(name);
        Ok(true)
    }

    /// `regenerateRecoveryCodes(username)`.
    pub async fn regenerate_recovery_codes(
        &self,
        username: &str,
        now_ms: i64,
    ) -> Result<Vec<String>, TwoFactorError> {
        let name = js_trim(username);
        let lock = self.account_lock(name);
        let _guard = lock.lock().await;
        let rec = self.load_record(name).await?;
        let Some(mut rec) = rec.filter(|r| truthy(r.get("enabled")) && truthy(r.get("secret")))
        else {
            return Err(TwoFactorError::new(
                "两步验证未开启",
                "totp_not_enabled",
                409,
            ));
        };
        let (plain, stored) = self.mint_recovery_codes();
        rec.insert("recovery".into(), Value::Array(stored));
        self.save_record(name, &rec, now_ms).await?;
        Ok(plain)
    }

    /// `clearAttempts(username)`.
    pub fn clear_attempts(&self, username: &str) {
        self.attempts
            .lock()
            .remove(&js_trim(username).to_lowercase());
    }

    fn note_failure(&self, username: &str, now_ms: i64) {
        let key = js_trim(username).to_lowercase();
        let mut attempts = self.attempts.lock();
        match attempts.get_mut(&key) {
            Some(entry) if now_ms - entry.first <= ATTEMPT_WINDOW_MS => entry.count += 1,
            _ => {
                attempts.insert(
                    key,
                    Attempt {
                        count: 1,
                        first: now_ms,
                    },
                );
            }
        }
    }

    fn assert_not_locked(&self, username: &str, now_ms: i64) -> Result<(), TwoFactorError> {
        let key = js_trim(username).to_lowercase();
        let mut attempts = self.attempts.lock();
        let Some(entry) = attempts.get(&key).copied() else {
            return Ok(());
        };
        if now_ms - entry.first > ATTEMPT_WINDOW_MS {
            attempts.remove(&key);
            return Ok(());
        }
        if entry.count >= MAX_ATTEMPTS {
            let wait = ((ATTEMPT_WINDOW_MS - (now_ms - entry.first)) as f64 / 1000.0).ceil() as i64;
            return Err(TwoFactorError::new(
                format!("验证码错误次数过多，请 {wait} 秒后再试"),
                "totp_too_many_attempts",
                429,
            ));
        }
        Ok(())
    }

    /// `verifyTwoFactorCode(username, code)`; `code` is `String(code || '')` from the caller.
    pub async fn verify_code(
        &self,
        username: &str,
        code: &str,
        now_ms: i64,
    ) -> Result<VerifiedCode, TwoFactorError> {
        let name = js_trim(username);
        let lock = self.account_lock(name);
        let _guard = lock.lock().await;
        let rec = self.load_record(name).await?;
        let Some(mut rec) = rec.filter(|r| truthy(r.get("enabled")) && truthy(r.get("secret")))
        else {
            return Err(TwoFactorError::new(
                "两步验证未开启",
                "totp_not_enabled",
                409,
            ));
        };
        self.assert_not_locked(name, now_ms)?;
        let raw = js_trim(code);
        if raw.is_empty() {
            self.note_failure(name, now_ms);
            return Err(TwoFactorError::new(
                "请输入验证码",
                "totp_invalid_code",
                400,
            ));
        }
        let secret = self.read_secret(&rec)?;
        if let Some(counter) = totp::match_counter(raw, &secret, now_ms, &options_of(&rec))? {
            let last = rec.get("last_counter").filter(|v| !v.is_null());
            if let Some(last) = last {
                let last_n = match last {
                    Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
                    other => crate::config::js_number(&js_string(Some(other))),
                };
                if (counter as f64) <= last_n {
                    self.note_failure(name, now_ms);
                    return Err(TwoFactorError::new(
                        "该验证码已使用，请等待下一个验证码",
                        "totp_code_reused",
                        400,
                    ));
                }
            }
            rec.insert("last_counter".into(), json!(counter));
            self.save_record(name, &rec, now_ms).await?;
            self.clear_attempts(name);
            return Ok(VerifiedCode {
                ok: true,
                method: "totp",
                recovery_remaining: None,
            });
        }

        let normalized = normalize_recovery_code(raw);
        if !normalized.is_empty() {
            let wanted = sha256_hex(&normalized);
            let recovery: Vec<Value> = match rec.get("recovery") {
                Some(Value::Array(items)) => items.clone(),
                _ => Vec::new(),
            };
            let idx = recovery.iter().position(|item| {
                if !truthy(Some(item)) || truthy(item.as_object().and_then(|o| o.get("used_at"))) {
                    return false;
                }
                let stored = self.recovery_hash(item);
                stored.len() == wanted.len() && timing_safe_eq(stored.as_bytes(), wanted.as_bytes())
            });
            if let Some(idx) = idx {
                let mut next = recovery;
                if let Some(Value::Object(item)) = next.get_mut(idx) {
                    item.insert("used_at".into(), json!(iso_from_ms(now_ms)));
                }
                let remaining = next
                    .iter()
                    .filter(|item| !truthy(item.as_object().and_then(|o| o.get("used_at"))))
                    .count();
                rec.insert("recovery".into(), Value::Array(next));
                self.save_record(name, &rec, now_ms).await?;
                self.clear_attempts(name);
                return Ok(VerifiedCode {
                    ok: true,
                    method: "recovery",
                    recovery_remaining: Some(remaining),
                });
            }
        }
        self.note_failure(name, now_ms);
        Err(TwoFactorError::new(
            "验证码不正确",
            "totp_invalid_code",
            400,
        ))
    }

    async fn challenge_secret(&self, now_ms: i64) -> Result<String, TwoFactorError> {
        if let Some(Value::String(s)) = self.settings.get(CHALLENGE_SECRET_KEY).await? {
            if s.encode_utf16().count() >= 32 {
                return Ok(s);
            }
        }
        let secret = hex::encode(random_bytes::<32>());
        self.settings
            .set(CHALLENGE_SECRET_KEY, &json!(secret), &iso_from_ms(now_ms))
            .await?;
        Ok(secret)
    }

    /// `issueTwoFactorChallenge(username, { ttlMs, claims })`.
    pub async fn issue_challenge(
        &self,
        username: &str,
        ttl_ms: i64,
        claims: Value,
        now_ms: i64,
    ) -> Result<Challenge, TwoFactorError> {
        let name = js_trim(username);
        if name.is_empty() {
            return Err(TwoFactorError::new("缺少用户名", "invalid_user", 400));
        }
        let nonce = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes::<8>());
        let body = json!({ "u": name, "exp": now_ms + ttl_ms, "n": nonce, "c": claims });
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_string(&body).unwrap_or_default());
        let secret = self.challenge_secret(now_ms).await?;
        Ok(Challenge {
            challenge: format!("{payload}.{}", sign(&secret, &payload)),
            expires_in: ttl_ms.div_euclid(1000),
        })
    }

    /// `consumeTwoFactorChallenge(challenge)`.
    pub async fn consume_challenge(
        &self,
        challenge: &str,
        now_ms: i64,
    ) -> Result<OpenedChallenge, TwoFactorError> {
        let Some(dot) = challenge.rfind('.').filter(|d| *d > 0) else {
            return Err(invalid_challenge());
        };
        let payload = &challenge[..dot];
        let provided = &challenge[dot + 1..];
        let secret = self.challenge_secret(now_ms).await?;
        let expected = sign(&secret, payload);
        if !timing_safe_eq(provided.as_bytes(), expected.as_bytes()) {
            return Err(invalid_challenge());
        }
        let decoded = node_base64_decode(payload);
        let parsed: Value = serde_json::from_str(&String::from_utf8_lossy(&decoded))
            .map_err(|_| invalid_challenge())?;
        let u = parsed.as_object().and_then(|o| o.get("u"));
        let exp = parsed
            .as_object()
            .and_then(|o| o.get("exp"))
            .and_then(Value::as_f64);
        let (true, Some(exp)) = (truthy(u), exp.filter(|e| e.is_finite())) else {
            return Err(invalid_challenge());
        };
        if (now_ms as f64) > exp {
            return Err(TwoFactorError::new(
                "验证超时，请重新登录",
                "totp_challenge_expired",
                crate::auth::CHALLENGE_REJECTED_STATUS,
            ));
        }
        let claims = match parsed.as_object().and_then(|o| o.get("c")) {
            Some(c @ (Value::Object(_) | Value::Array(_))) => c.clone(),
            _ => Value::Object(Map::new()),
        };
        Ok(OpenedChallenge {
            username: js_string(u),
            claims,
        })
    }
}
