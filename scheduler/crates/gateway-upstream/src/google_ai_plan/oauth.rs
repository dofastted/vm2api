//! Google AI Ultra Plan OAuth 2.0 + PKCE (S256) + ES256 DPoP (RFC 9449) implementation.
//!
//! Aligned 1:1 with `earendil-works/pi#12614` (`packages/ai/src/auth/oauth/google-ai-plan.ts`):
//! - P-256 ECDSA key generation & raw 64-byte `R||S` (`ECDSA_P256_SHA256_FIXED_SIGNING`) DPoP JWTs.
//! - Public-only JWK in DPoP header (`kty`, `crv`, `x`, `y` — never `d`, `ext`, or `key_ops`).
//! - Code exchange uses `jti = base64url(SHA-256(code))` so single-use codes are never burned.
//! - Verifies granted `generative-language.peruserquota` scope and OIDC ID token claims
//!   (`iss`, `aud`, `nonce`, `exp`).
//! - Refresh uses fresh random 24-byte `jti` and a 2-retry loop handling both `use_dpop_nonce`
//!   (`DPoP-Nonce` header) and `invalid_dpop_proof` (clock-skew retry once from HTTP `Date` header).
//! - Supports both loopback `127.0.0.1:0` `/oauth2callback` and remote manual pasted-URL completion
//!   (with strict pre-exchange `state` verification).

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::DateTime;
use gateway_platform::google_interactions::{
    GOOGLE_AI_PLAN_OAUTH_SCOPES, GOOGLE_AI_PLAN_PER_USER_QUOTA_SCOPE, GOOGLE_OAUTH_AUTHORIZE_URL,
    GOOGLE_OAUTH_TOKEN_URL,
};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use url::Url;

pub const OAUTH_CALLBACK_PATH: &str = "/oauth2callback";
pub const SIGN_IN_AGAIN_MESSAGE: &str = "Run /login to sign in again.";

#[derive(Debug, Error)]
pub enum GoogleAiPlanOAuthError {
    #[error("{0}")]
    ReauthRequired(String),
    #[error("sign-in state mismatch")]
    StateMismatch,
    #[error("sign-in was canceled")]
    Canceled,
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    Crypto(String),
    #[error("{0}")]
    Upstream(String),
}

impl GoogleAiPlanOAuthError {
    pub fn is_reauth_required(&self) -> bool {
        matches!(self, Self::ReauthRequired(_))
    }
}

/// P-256 private key stored in JWK format (`kty`, `crv`, `x`, `y`, `d`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EcPrivateJwk {
    pub kty: String,
    pub crv: String,
    pub x: String,
    pub y: String,
    pub d: String,
}

impl EcPrivateJwk {
    pub fn validate(&self) -> Result<(), GoogleAiPlanOAuthError> {
        if self.kty != "EC" || self.crv != "P-256" {
            return Err(GoogleAiPlanOAuthError::ReauthRequired(
                SIGN_IN_AGAIN_MESSAGE.to_owned(),
            ));
        }
        let x = URL_SAFE_NO_PAD.decode(&self.x).map_err(|_| {
            GoogleAiPlanOAuthError::ReauthRequired(SIGN_IN_AGAIN_MESSAGE.to_owned())
        })?;
        let y = URL_SAFE_NO_PAD.decode(&self.y).map_err(|_| {
            GoogleAiPlanOAuthError::ReauthRequired(SIGN_IN_AGAIN_MESSAGE.to_owned())
        })?;
        let d = URL_SAFE_NO_PAD.decode(&self.d).map_err(|_| {
            GoogleAiPlanOAuthError::ReauthRequired(SIGN_IN_AGAIN_MESSAGE.to_owned())
        })?;
        if x.len() != 32 || y.len() != 32 || d.len() != 32 {
            return Err(GoogleAiPlanOAuthError::ReauthRequired(
                SIGN_IN_AGAIN_MESSAGE.to_owned(),
            ));
        }
        Ok(())
    }

    /// Encodes this P-256 JWK into RFC 5958 PKCS#8 v1 DER accepted by `ring::signature::EcdsaKeyPair`.
    pub fn to_pkcs8_der(&self) -> Result<Vec<u8>, GoogleAiPlanOAuthError> {
        self.validate()?;
        let x = URL_SAFE_NO_PAD
            .decode(&self.x)
            .map_err(|e| GoogleAiPlanOAuthError::Crypto(format!("invalid jwk.x: {e}")))?;
        let y = URL_SAFE_NO_PAD
            .decode(&self.y)
            .map_err(|e| GoogleAiPlanOAuthError::Crypto(format!("invalid jwk.y: {e}")))?;
        let d = URL_SAFE_NO_PAD
            .decode(&self.d)
            .map_err(|e| GoogleAiPlanOAuthError::Crypto(format!("invalid jwk.d: {e}")))?;
        if x.len() != 32 || y.len() != 32 || d.len() != 32 {
            return Err(GoogleAiPlanOAuthError::Crypto(
                "P-256 JWK coordinates must be exactly 32 bytes each".to_owned(),
            ));
        }

        // RFC 5915 ECPrivateKey (no redundant [0] parameters since PKCS#8 AlgId carries prime256v1):
        //   30 6b (SEQUENCE len 107)
        //     02 01 01 (version = 1)
        //     04 20 <32-byte d>
        //     a1 44 (context-specific [1] EXPLICIT len 68)
        //       03 42 00 04 <32-byte x> <32-byte y>
        let mut ec_priv = Vec::with_capacity(109);
        ec_priv.extend_from_slice(&[0x30, 0x6b, 0x02, 0x01, 0x01, 0x04, 0x20]);
        ec_priv.extend_from_slice(&d);
        ec_priv.extend_from_slice(&[0xa1, 0x44, 0x03, 0x42, 0x00, 0x04]);
        ec_priv.extend_from_slice(&x);
        ec_priv.extend_from_slice(&y);
        debug_assert_eq!(ec_priv.len(), 109);

        // RFC 5958 PrivateKeyInfo (PKCS#8 v1):
        //   30 81 87 (SEQUENCE len 135)
        //     02 01 00 (version = 0)
        //     30 13 06 07 2a 86 48 ce 3d 02 01 06 08 2a 86 48 ce 3d 03 01 07 (ecPublicKey + prime256v1)
        //     04 6d <109-byte ECPrivateKey>
        let mut pkcs8 = Vec::with_capacity(138);
        pkcs8.extend_from_slice(&[
            0x30, 0x81, 0x87, // SEQUENCE (135 bytes)
            0x02, 0x01, 0x00, // version = 0
            0x30, 0x13, // AlgorithmIdentifier (19 bytes)
            0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, // id-ecPublicKey
            0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, // prime256v1
            0x04, 0x6d, // OCTET STRING (109 bytes)
        ]);
        pkcs8.extend_from_slice(&ec_priv);
        Ok(pkcs8)
    }

    /// Public-only JWK JSON object for DPoP JWT headers (strictly `kty`, `crv`, `x`, `y`).
    pub fn public_jwk_json(&self) -> Value {
        json!({
            "kty": self.kty,
            "crv": self.crv,
            "x": self.x,
            "y": self.y,
        })
    }
}

/// Generates a fresh P-256 ECDSA DPoP keypair and exports it as [`EcPrivateJwk`].
pub fn generate_dpop_key() -> Result<EcPrivateJwk, GoogleAiPlanOAuthError> {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
        .map_err(|e| GoogleAiPlanOAuthError::Crypto(format!("generate P-256 key failed: {e}")))?;
    let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
        .map_err(|e| GoogleAiPlanOAuthError::Crypto(format!("load generated P-256 key: {e}")))?;

    let pub_bytes = key_pair.public_key().as_ref();
    if pub_bytes.len() != 65 || pub_bytes[0] != 0x04 {
        return Err(GoogleAiPlanOAuthError::Crypto(
            "unexpected uncompressed P-256 public key format".to_owned(),
        ));
    }
    let x = &pub_bytes[1..33];
    let y = &pub_bytes[33..65];
    let d = extract_p256_private_scalar_from_pkcs8(pkcs8.as_ref())?;

    Ok(EcPrivateJwk {
        kty: "EC".to_owned(),
        crv: "P-256".to_owned(),
        x: URL_SAFE_NO_PAD.encode(x),
        y: URL_SAFE_NO_PAD.encode(y),
        d: URL_SAFE_NO_PAD.encode(d),
    })
}

/// Minimal DER TLV reader to extract the 32-byte private scalar `d` from PKCS#8 P-256 bytes.
fn extract_p256_private_scalar_from_pkcs8(der: &[u8]) -> Result<[u8; 32], GoogleAiPlanOAuthError> {
    fn read_tlv(buf: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        let &tag = buf.first()?;
        let &len_b = buf.get(1)?;
        let (len, header_len) = if len_b & 0x80 == 0 {
            (len_b as usize, 2usize)
        } else {
            let num_bytes = (len_b & 0x7f) as usize;
            if num_bytes == 0 || num_bytes > 4 || buf.len() < 2 + num_bytes {
                return None;
            }
            let mut l = 0usize;
            for &b in &buf[2..2 + num_bytes] {
                l = (l << 8) | (b as usize);
            }
            (l, 2 + num_bytes)
        };
        let end = header_len.checked_add(len)?;
        if end > buf.len() {
            return None;
        }
        Some((tag, &buf[header_len..end], &buf[end..]))
    }

    let (outer_tag, outer_val, _) = read_tlv(der)
        .ok_or_else(|| GoogleAiPlanOAuthError::Crypto("invalid PKCS#8 outer DER TLV".to_owned()))?;
    if outer_tag != 0x30 {
        return Err(GoogleAiPlanOAuthError::Crypto(
            "PKCS#8 outer tag is not SEQUENCE".to_owned(),
        ));
    }
    // Skip version INTEGER, AlgorithmIdentifier SEQUENCE, then read privateKey OCTET STRING.
    let (v_tag, _, rest) = read_tlv(outer_val)
        .ok_or_else(|| GoogleAiPlanOAuthError::Crypto("missing PKCS#8 version".to_owned()))?;
    if v_tag != 0x02 {
        return Err(GoogleAiPlanOAuthError::Crypto(
            "PKCS#8 version tag is not INTEGER".to_owned(),
        ));
    }
    let (alg_tag, _, rest) = read_tlv(rest)
        .ok_or_else(|| GoogleAiPlanOAuthError::Crypto("missing PKCS#8 AlgId".to_owned()))?;
    if alg_tag != 0x30 {
        return Err(GoogleAiPlanOAuthError::Crypto(
            "PKCS#8 AlgId tag is not SEQUENCE".to_owned(),
        ));
    }
    let (priv_oct_tag, ec_der, _) = read_tlv(rest).ok_or_else(|| {
        GoogleAiPlanOAuthError::Crypto("missing PKCS#8 privateKey OCTET STRING".to_owned())
    })?;
    if priv_oct_tag != 0x04 {
        return Err(GoogleAiPlanOAuthError::Crypto(
            "PKCS#8 privateKey is not OCTET STRING".to_owned(),
        ));
    }

    let (ec_seq_tag, ec_val, _) = read_tlv(ec_der)
        .ok_or_else(|| GoogleAiPlanOAuthError::Crypto("invalid ECPrivateKey DER".to_owned()))?;
    if ec_seq_tag != 0x30 {
        return Err(GoogleAiPlanOAuthError::Crypto(
            "ECPrivateKey is not SEQUENCE".to_owned(),
        ));
    }
    let (ec_v_tag, _, ec_rest) = read_tlv(ec_val)
        .ok_or_else(|| GoogleAiPlanOAuthError::Crypto("missing ECPrivateKey version".to_owned()))?;
    if ec_v_tag != 0x02 {
        return Err(GoogleAiPlanOAuthError::Crypto(
            "ECPrivateKey version is not INTEGER".to_owned(),
        ));
    }
    let (d_tag, d_bytes, _) = read_tlv(ec_rest)
        .ok_or_else(|| GoogleAiPlanOAuthError::Crypto("missing ECPrivateKey scalar".to_owned()))?;
    if d_tag != 0x04 || d_bytes.len() > 32 {
        return Err(GoogleAiPlanOAuthError::Crypto(format!(
            "unexpected ECPrivateKey scalar tag=0x{d_tag:02x} len={}",
            d_bytes.len()
        )));
    }
    let mut scalar = [0u8; 32];
    scalar[32 - d_bytes.len()..].copy_from_slice(d_bytes);
    Ok(scalar)
}

/// Generates a URL-safe base64url random token of `num_bytes` cryptographic random bytes.
pub fn random_base64url_token(num_bytes: usize) -> Result<String, GoogleAiPlanOAuthError> {
    let rng = SystemRandom::new();
    let mut buf = vec![0u8; num_bytes];
    rng.fill(&mut buf)
        .map_err(|e| GoogleAiPlanOAuthError::Crypto(format!("random generation failed: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

/// Generates an RFC 7636 PKCE S256 verifier + challenge pair.
pub fn generate_pkce() -> Result<PkcePair, GoogleAiPlanOAuthError> {
    let verifier = random_base64url_token(32)?;
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(digest);
    Ok(PkcePair {
        verifier,
        challenge,
    })
}

/// Computes `base64url(SHA-256(code))` used as the required `jti` on authorization_code DPoP proofs.
pub fn code_exchange_dpop_jti(code: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(code.as_bytes()))
}

/// Builds and ES256-signs an RFC 9449 DPoP proof JWT using fixed 64-byte `R||S` signature encoding.
///
/// Header strictly contains public JWK fields only (`kty`, `crv`, `x`, `y`).
pub fn create_dpop_proof(
    dpop_key: &EcPrivateJwk,
    token_url: &str,
    jti: &str,
    nonce: Option<&str>,
    iat_override: Option<i64>,
) -> Result<String, GoogleAiPlanOAuthError> {
    let pkcs8 = dpop_key.to_pkcs8_der()?;
    let rng = SystemRandom::new();
    let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng)
        .map_err(|e| GoogleAiPlanOAuthError::Crypto(format!("invalid DPoP P-256 key: {e}")))?;

    let iat = iat_override.unwrap_or_else(current_unix_secs);
    let header_json = json!({
        "typ": "dpop+jwt",
        "alg": "ES256",
        "jwk": dpop_key.public_jwk_json(),
    });
    let mut payload_map = serde_json::Map::new();
    payload_map.insert("htm".to_owned(), Value::String("POST".to_owned()));
    payload_map.insert("htu".to_owned(), Value::String(token_url.to_owned()));
    payload_map.insert("jti".to_owned(), Value::String(jti.to_owned()));
    payload_map.insert("iat".to_owned(), json!(iat));
    if let Some(n) = nonce.filter(|s| !s.is_empty()) {
        payload_map.insert("nonce".to_owned(), Value::String(n.to_owned()));
    }

    let header_b64 = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&header_json)
            .map_err(|e| GoogleAiPlanOAuthError::Crypto(format!("serialize DPoP header: {e}")))?,
    );
    let payload_b64 = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&Value::Object(payload_map))
            .map_err(|e| GoogleAiPlanOAuthError::Crypto(format!("serialize DPoP payload: {e}")))?,
    );
    let signing_input = format!("{header_b64}.{payload_b64}");

    let sig = key_pair
        .sign(&rng, signing_input.as_bytes())
        .map_err(|e| GoogleAiPlanOAuthError::Crypto(format!("ES256 sign failed: {e}")))?;
    if sig.as_ref().len() != 64 {
        return Err(GoogleAiPlanOAuthError::Crypto(format!(
            "unexpected ES256 raw signature length: {}",
            sig.as_ref().len()
        )));
    }
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
    Ok(format!("{signing_input}.{sig_b64}"))
}

/// Builds the Google OAuth 2.0 authorization URL with PKCE S256, `state`, `nonce`, and required scopes.
pub fn build_authorize_url(
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
    nonce: &str,
) -> Result<String, GoogleAiPlanOAuthError> {
    let mut url = Url::parse(GOOGLE_OAUTH_AUTHORIZE_URL)
        .map_err(|e| GoogleAiPlanOAuthError::InvalidInput(format!("invalid authorize url: {e}")))?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", GOOGLE_AI_PLAN_OAUTH_SCOPES)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        .append_pair("nonce", nonce);
    Ok(url.to_string())
}

/// Parses and validates a pasted callback URL (remote-host Option B) BEFORE exchanging the code.
pub fn parse_and_validate_callback_url(
    pasted_input: &str,
    expected_state: &str,
) -> Result<String, GoogleAiPlanOAuthError> {
    let trimmed = pasted_input.trim();
    if trimmed.is_empty() {
        return Err(GoogleAiPlanOAuthError::InvalidInput(
            "callback URL must not be empty".to_owned(),
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        GoogleAiPlanOAuthError::InvalidInput(
            "please paste the full redirect URL from your browser address bar".to_owned(),
        )
    })?;
    let mut state: Option<String> = None;
    let mut error: Option<String> = None;
    let mut code: Option<String> = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            "code" => code = Some(v.into_owned()),
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Err(GoogleAiPlanOAuthError::StateMismatch);
    }
    if let Some(err) = error {
        if err == "access_denied" {
            return Err(GoogleAiPlanOAuthError::Canceled);
        }
        return Err(GoogleAiPlanOAuthError::Upstream(format!(
            "Google sign-in failed: {err}"
        )));
    }
    let code = code.filter(|c| !c.trim().is_empty()).ok_or_else(|| {
        GoogleAiPlanOAuthError::InvalidInput("Missing authorization code".to_owned())
    })?;
    Ok(code)
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ValidatedIdToken {
    pub email: Option<String>,
    pub sub: Option<String>,
}

/// Validates OIDC ID token claims (`iss`, `aud`, `nonce`, `exp`) per OpenID Connect Core 3.1.3.7.
pub fn validate_id_token(
    id_token: Option<&str>,
    expected_nonce: &str,
    expected_client_id: &str,
    now_ms: u64,
) -> Result<ValidatedIdToken, GoogleAiPlanOAuthError> {
    let raw = id_token
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            GoogleAiPlanOAuthError::Upstream("Google sign-in returned no ID token".to_owned())
        })?;
    let payload_seg = raw.split('.').nth(1).ok_or_else(|| {
        GoogleAiPlanOAuthError::Upstream(
            "Google sign-in returned an ID token that failed validation".to_owned(),
        )
    })?;
    let payload_bytes = URL_SAFE_NO_PAD.decode(payload_seg).map_err(|_| {
        GoogleAiPlanOAuthError::Upstream(
            "Google sign-in returned an ID token that failed validation".to_owned(),
        )
    })?;
    let claims: Value = serde_json::from_slice(&payload_bytes).map_err(|_| {
        GoogleAiPlanOAuthError::Upstream(
            "Google sign-in returned an ID token that failed validation".to_owned(),
        )
    })?;

    let iss = claims.get("iss").and_then(Value::as_str).unwrap_or("");
    let aud_ok = match claims.get("aud") {
        Some(Value::String(s)) => s == expected_client_id,
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .any(|s| s == expected_client_id),
        _ => false,
    };
    let nonce = claims.get("nonce").and_then(Value::as_str).unwrap_or("");
    let exp_secs = claims
        .get("exp")
        .and_then(|v| {
            v.as_u64().or_else(|| {
                v.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as u64)
            })
        })
        .unwrap_or(0);
    let exp_ms = exp_secs.saturating_mul(1000);

    let issuer_ok = iss == "https://accounts.google.com" || iss == "accounts.google.com";
    let not_expired = exp_ms > now_ms.saturating_sub(60_000);
    if !issuer_ok || !aud_ok || nonce != expected_nonce || !not_expired {
        return Err(GoogleAiPlanOAuthError::Upstream(
            "Google sign-in returned an ID token that failed validation".to_owned(),
        ));
    }

    Ok(ValidatedIdToken {
        email: claims
            .get("email")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        sub: claims
            .get("sub")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    })
}

#[derive(Clone, Debug, Deserialize, Default)]
struct TokenEndpointBody {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

struct TokenPostResult {
    status: u16,
    body: TokenEndpointBody,
    dpop_nonce: Option<String>,
    server_time_secs: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct OAuthClientCredentials {
    pub client_id: String,
    pub client_secret: String,
    pub token_url: String,
    pub user_agent: String,
}

impl OAuthClientCredentials {
    pub fn new(client_id: String, client_secret: String, user_agent: String) -> Self {
        Self {
            client_id,
            client_secret,
            token_url: GOOGLE_OAUTH_TOKEN_URL.to_owned(),
            user_agent,
        }
    }

    pub fn with_token_url(mut self, token_url: String) -> Self {
        self.token_url = token_url;
        self
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OAuthExchangedToken {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at_ms: u64,
    pub dpop_key: EcPrivateJwk,
    pub dpop_nonce: Option<String>,
    pub granted_scopes: Vec<String>,
    pub email: Option<String>,
    pub sub: Option<String>,
}

#[derive(Clone, Debug)]
pub struct OAuthRefreshedToken {
    pub access_token: String,
    pub expires_at_ms: u64,
    pub dpop_nonce: Option<String>,
}

async fn post_token_request(
    http_client: &reqwest::Client,
    creds: &OAuthClientCredentials,
    form_fields: &[(&str, &str)],
    dpop_proof: &str,
    timeout: Duration,
) -> Result<TokenPostResult, GoogleAiPlanOAuthError> {
    let mut form: Vec<(&str, &str)> = Vec::with_capacity(form_fields.len() + 2);
    form.push(("client_id", creds.client_id.as_str()));
    form.push(("client_secret", creds.client_secret.as_str()));
    form.extend_from_slice(form_fields);

    let resp = http_client
        .post(&creds.token_url)
        .timeout(timeout)
        .header("DPoP", dpop_proof)
        .header("User-Agent", &creds.user_agent)
        .header("Accept", "application/json")
        .form(&form)
        .send()
        .await
        .map_err(|e| {
            GoogleAiPlanOAuthError::Upstream(format!("Google token request failed: {e}"))
        })?;

    let status = resp.status().as_u16();
    let dpop_nonce = resp
        .headers()
        .get("dpop-nonce")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let server_time_secs = resp
        .headers()
        .get("date")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_http_date_unix_secs);

    let raw_text = resp.text().await.unwrap_or_default();
    let body: TokenEndpointBody =
        serde_json::from_str(&raw_text).unwrap_or_else(|_| TokenEndpointBody {
            error: Some(format!("HTTP {status}")),
            error_description: (!raw_text.is_empty()).then_some(raw_text),
            ..Default::default()
        });

    Ok(TokenPostResult {
        status,
        body,
        dpop_nonce,
        server_time_secs,
    })
}

fn describe_token_error(prefix: &str, status: u16, body: &TokenEndpointBody) -> String {
    let mut parts = vec![format!("{prefix}: {status}")];
    if let Some(err) = body
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(err.to_owned());
    }
    if let Some(desc) = body
        .error_description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(desc.to_owned());
    }
    parts.join(" ")
}

/// Exchanges a Google OAuth authorization code for access + refresh tokens with PKCE + DPoP.
pub async fn exchange_authorization_code(
    http_client: &reqwest::Client,
    creds: &OAuthClientCredentials,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    expected_nonce: &str,
    dpop_key: &EcPrivateJwk,
) -> Result<OAuthExchangedToken, GoogleAiPlanOAuthError> {
    // Required by Google partner docs: code exchange DPoP jti MUST be base64url(SHA-256(code)).
    let jti = code_exchange_dpop_jti(code);
    let dpop_proof = create_dpop_proof(dpop_key, &creds.token_url, &jti, None, None)?;

    let res = post_token_request(
        http_client,
        creds,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", code_verifier),
            ("redirect_uri", redirect_uri),
        ],
        &dpop_proof,
        Duration::from_secs(30),
    )
    .await?;

    let (Some(access_token), Some(refresh_token)) = (
        res.body
            .access_token
            .as_deref()
            .filter(|s| !s.trim().is_empty()),
        res.body
            .refresh_token
            .as_deref()
            .filter(|s| !s.trim().is_empty()),
    ) else {
        return Err(GoogleAiPlanOAuthError::Upstream(describe_token_error(
            "Google sign-in failed",
            res.status,
            &res.body,
        )));
    };
    if res.status != 200 {
        return Err(GoogleAiPlanOAuthError::Upstream(describe_token_error(
            "Google sign-in failed",
            res.status,
            &res.body,
        )));
    }

    let granted_scopes: Vec<String> = res
        .body
        .scope
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if !granted_scopes
        .iter()
        .any(|s| s == GOOGLE_AI_PLAN_PER_USER_QUOTA_SCOPE)
    {
        return Err(GoogleAiPlanOAuthError::Upstream(
            "Google did not grant access to the Google AI Ultra plan. Try signing in again."
                .to_owned(),
        ));
    }

    let now_ms = current_time_ms();
    let id_info = validate_id_token(
        res.body.id_token.as_deref(),
        expected_nonce,
        &creds.client_id,
        now_ms,
    )?;

    let expires_in_secs = res.body.expires_in.unwrap_or(3599);
    Ok(OAuthExchangedToken {
        access_token: access_token.to_owned(),
        refresh_token: refresh_token.to_owned(),
        expires_at_ms: now_ms.saturating_add(expires_in_secs.saturating_mul(1000)),
        dpop_key: dpop_key.clone(),
        // Refreshes use a separate DPoP nonce from code exchange per pi#12614.
        dpop_nonce: None,
        granted_scopes,
        email: id_info.email,
        sub: id_info.sub,
    })
}

/// Refreshes an access token using DPoP with exact 2-retry handling for `use_dpop_nonce` and
/// clock-skew `invalid_dpop_proof` (`Date` header).
pub async fn refresh_oauth_token(
    http_client: &reqwest::Client,
    creds: &OAuthClientCredentials,
    refresh_token: &str,
    dpop_key: &EcPrivateJwk,
    existing_nonce: Option<&str>,
) -> Result<OAuthRefreshedToken, GoogleAiPlanOAuthError> {
    dpop_key.validate()?;

    let mut active_nonce: Option<String> = existing_nonce
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut iat_override: Option<i64> = None;

    let mut result = {
        let jti = random_base64url_token(24)?;
        let proof = create_dpop_proof(
            dpop_key,
            &creds.token_url,
            &jti,
            active_nonce.as_deref(),
            iat_override,
        )?;
        post_token_request(
            http_client,
            creds,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ],
            &proof,
            Duration::from_secs(30),
        )
        .await?
    };

    for _retry in 0..2 {
        let err_code = result.body.error.as_deref().unwrap_or("");
        if err_code == "use_dpop_nonce" {
            if let Some(fresh_nonce) = result.dpop_nonce.as_deref() {
                if active_nonce.as_deref() != Some(fresh_nonce) {
                    active_nonce = Some(fresh_nonce.to_owned());
                } else {
                    break;
                }
            } else {
                break;
            }
        } else if err_code == "invalid_dpop_proof" && iat_override.is_none() {
            if let Some(server_secs) = result.server_time_secs {
                iat_override = Some(server_secs);
            } else {
                break;
            }
        } else {
            break;
        }

        let jti = random_base64url_token(24)?;
        let proof = create_dpop_proof(
            dpop_key,
            &creds.token_url,
            &jti,
            active_nonce.as_deref(),
            iat_override,
        )?;
        result = post_token_request(
            http_client,
            creds,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ],
            &proof,
            Duration::from_secs(30),
        )
        .await?;
    }

    if result.status != 200
        || result
            .body
            .access_token
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
    {
        let err_code = result.body.error.as_deref().unwrap_or("");
        if err_code == "invalid_grant" || err_code == "unauthorized_client" {
            return Err(GoogleAiPlanOAuthError::ReauthRequired(
                SIGN_IN_AGAIN_MESSAGE.to_owned(),
            ));
        }
        return Err(GoogleAiPlanOAuthError::Upstream(describe_token_error(
            "Google token refresh failed",
            result.status,
            &result.body,
        )));
    }

    let access_token = result.body.access_token.unwrap_or_default();
    let expires_in_secs = result.body.expires_in.unwrap_or(3599);
    let now_ms = current_time_ms();
    // Keep Google's newest DPoP nonce, else preserve the one that just succeeded.
    let persisted_nonce = result.dpop_nonce.or(active_nonce);

    Ok(OAuthRefreshedToken {
        access_token,
        expires_at_ms: now_ms.saturating_add(expires_in_secs.saturating_mul(1000)),
        dpop_nonce: persisted_nonce,
    })
}

pub fn parse_http_date_unix_secs(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc2822(raw.trim())
        .ok()
        .map(|dt| dt.timestamp())
}

pub fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{Request, Response, StatusCode};
    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    #[test]
    fn dpop_key_roundtrip_and_raw_64byte_es256_signature_verification() {
        let jwk = generate_dpop_key().unwrap();
        assert_eq!(jwk.kty, "EC");
        assert_eq!(jwk.crv, "P-256");

        let proof = create_dpop_proof(
            &jwk,
            GOOGLE_OAUTH_TOKEN_URL,
            "jti-test-1",
            Some("nonce-abc"),
            Some(1_764_072_000),
        )
        .unwrap();
        let parts: Vec<&str> = proof.split('.').collect();
        assert_eq!(parts.len(), 3);

        // Verify header has public JWK fields ONLY (never `d`, `ext`, `key_ops`).
        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["typ"], "dpop+jwt");
        assert_eq!(header["alg"], "ES256");
        let jwk_obj = header["jwk"].as_object().unwrap();
        assert_eq!(jwk_obj.len(), 4);
        assert!(jwk_obj.get("d").is_none());
        assert!(jwk_obj.get("ext").is_none());
        assert!(jwk_obj.get("key_ops").is_none());

        // Verify payload claims.
        let payload: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(payload["htm"], "POST");
        assert_eq!(payload["htu"], GOOGLE_OAUTH_TOKEN_URL);
        assert_eq!(payload["jti"], "jti-test-1");
        assert_eq!(payload["nonce"], "nonce-abc");
        assert_eq!(payload["iat"], 1_764_072_000);

        // Verify raw 64-byte R||S signature cryptographically using public coordinates (0x04||x||y)!
        let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(
            sig_bytes.len(),
            64,
            "ES256 signature must be raw 64-byte R||S"
        );

        let mut uncompressed_pub = Vec::with_capacity(65);
        uncompressed_pub.push(0x04);
        uncompressed_pub.extend_from_slice(&URL_SAFE_NO_PAD.decode(&jwk.x).unwrap());
        uncompressed_pub.extend_from_slice(&URL_SAFE_NO_PAD.decode(&jwk.y).unwrap());
        let pub_key = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &uncompressed_pub);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        pub_key
            .verify(signing_input.as_bytes(), &sig_bytes)
            .expect("raw 64-byte ES256 DPoP signature must verify against public JWK");
    }

    #[test]
    fn pasted_callback_url_checks_state_before_extracting_code() {
        assert!(matches!(
            parse_and_validate_callback_url(
                "http://127.0.0.1:4321/oauth2callback?code=4%2F0Aabc",
                "expected"
            ),
            Err(GoogleAiPlanOAuthError::StateMismatch)
        ));
        assert!(matches!(
            parse_and_validate_callback_url(
                "http://127.0.0.1:4321/oauth2callback?code=4%2F0Aabc&state=wrong",
                "expected"
            ),
            Err(GoogleAiPlanOAuthError::StateMismatch)
        ));
        assert!(matches!(
            parse_and_validate_callback_url(
                "http://127.0.0.1:4321/oauth2callback?error=access_denied&state=expected",
                "expected"
            ),
            Err(GoogleAiPlanOAuthError::Canceled)
        ));
        let decoded = parse_and_validate_callback_url(
            "http://127.0.0.1:4321/oauth2callback?state=expected&code=4%2F0Aabc",
            "expected",
        )
        .unwrap();
        assert_eq!(decoded, "4/0Aabc");
    }

    #[test]
    fn id_token_validation_enforces_iss_aud_nonce_and_exp() {
        let mk_jwt = |claims: Value| {
            let h = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#);
            let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
            format!("{h}.{p}.sig")
        };
        let now_ms = 1_764_072_000_000u64;
        let valid = mk_jwt(json!({
            "iss": "https://accounts.google.com",
            "aud": "cid-1",
            "nonce": "nonce-1",
            "exp": 1_764_075_600u64,
            "email": "ultra@example.com",
            "sub": "sub-42"
        }));
        let info = validate_id_token(Some(&valid), "nonce-1", "cid-1", now_ms).unwrap();
        assert_eq!(info.email.as_deref(), Some("ultra@example.com"));
        assert_eq!(info.sub.as_deref(), Some("sub-42"));

        // Wrong nonce fails
        assert!(validate_id_token(Some(&valid), "nonce-other", "cid-1", now_ms).is_err());
        // Expired > 60s ago fails
        let expired = mk_jwt(json!({
            "iss": "https://accounts.google.com",
            "aud": "cid-1",
            "nonce": "nonce-1",
            "exp": 1_764_071_900u64
        }));
        assert!(validate_id_token(Some(&expired), "nonce-1", "cid-1", now_ms).is_err());
    }

    type MockTokenResponse = (StatusCode, Vec<(&'static str, &'static str)>, String);
    type CapturedTokenCalls = Arc<Mutex<Vec<(String, Value)>>>;

    async fn spawn_mock_token_server(
        responses: Vec<MockTokenResponse>,
    ) -> (String, CapturedTokenCalls) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(responses)));
        let captured = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let captured_clone = Arc::clone(&captured);

        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let q = Arc::clone(&queue);
                let cap = Arc::clone(&captured_clone);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let q = Arc::clone(&q);
                        let cap = Arc::clone(&cap);
                        async move {
                            let dpop = req
                                .headers()
                                .get("dpop")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_owned();
                            let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
                            let body_str = String::from_utf8_lossy(&body_bytes).to_string();
                            let claims = dpop
                                .split('.')
                                .nth(1)
                                .and_then(|p| URL_SAFE_NO_PAD.decode(p).ok())
                                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                                .unwrap_or(Value::Null);
                            cap.lock().unwrap().push((body_str, claims));

                            let (status, hdrs, resp_body) =
                                q.lock().unwrap().pop_front().unwrap_or((
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    vec![],
                                    r#"{"error":"queue_empty"}"#.to_owned(),
                                ));
                            let mut builder = Response::builder().status(status);
                            for (k, v) in hdrs {
                                builder = builder.header(k, v);
                            }
                            Ok::<_, Infallible>(
                                builder.body(Full::new(Bytes::from(resp_body))).unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        (format!("http://127.0.0.1:{}/token", addr.port()), captured)
    }

    #[tokio::test]
    async fn refresh_handles_nonce_and_clock_skew_in_one_refresh_and_reauth_on_invalid_grant() {
        let server_date = "Wed, 25 Nov 2026 12:00:00 GMT";
        let expected_ts = parse_http_date_unix_secs(server_date).unwrap();
        let (url, captured) = spawn_mock_token_server(vec![
            (
                StatusCode::BAD_REQUEST,
                vec![("dpop-nonce", "n1"), ("date", server_date)],
                r#"{"error":"use_dpop_nonce"}"#.to_owned(),
            ),
            (
                StatusCode::BAD_REQUEST,
                vec![("date", server_date)],
                r#"{"error":"invalid_dpop_proof"}"#.to_owned(),
            ),
            (
                StatusCode::OK,
                vec![],
                r#"{"access_token":"fresh-tok","expires_in":3599}"#.to_owned(),
            ),
        ])
        .await;

        let key = generate_dpop_key().unwrap();
        let http_client = reqwest::Client::new();
        let creds = OAuthClientCredentials::new(
            "app-client".to_owned(),
            "app-secret".to_owned(),
            "pi/0.68.0".to_owned(),
        )
        .with_token_url(url);

        let refreshed = refresh_oauth_token(&http_client, &creds, "rt-1", &key, None)
            .await
            .unwrap();
        assert_eq!(refreshed.access_token, "fresh-tok");
        assert_eq!(refreshed.dpop_nonce.as_deref(), Some("n1"));

        {
            let calls = captured.lock().unwrap();
            assert_eq!(calls.len(), 3);
            assert!(calls[0].1.get("nonce").is_none());
            assert_eq!(calls[1].1["nonce"], "n1");
            assert_eq!(calls[2].1["nonce"], "n1");
            assert_eq!(calls[2].1["iat"], expected_ts);
            assert_ne!(calls[0].1["jti"], calls[1].1["jti"]);
            assert_ne!(calls[1].1["jti"], calls[2].1["jti"]);
        }

        // Test terminal `invalid_grant` -> ReauthRequired
        let (url2, _) = spawn_mock_token_server(vec![(
            StatusCode::BAD_REQUEST,
            vec![],
            r#"{"error":"invalid_grant"}"#.to_owned(),
        )])
        .await;
        let creds2 = OAuthClientCredentials::new(
            "app-client".to_owned(),
            "app-secret".to_owned(),
            "pi/0.68.0".to_owned(),
        )
        .with_token_url(url2);
        let err = refresh_oauth_token(&http_client, &creds2, "rt-expired", &key, None)
            .await
            .unwrap_err();
        assert!(err.is_reauth_required());
        assert!(err.to_string().contains(SIGN_IN_AGAIN_MESSAGE));
    }

    #[tokio::test]
    async fn code_exchange_uses_sha256_code_as_jti_and_verifies_scope() {
        let now_secs = current_unix_secs() + 3600;
        let id_claims = json!({
            "iss": "https://accounts.google.com",
            "aud": "app-client",
            "nonce": "nonce-xyz",
            "exp": now_secs,
            "email": "user@ultra.test",
            "sub": "u-1"
        });
        let id_token = format!(
            "{}.{}.sig",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&id_claims).unwrap())
        );
        let ok_body = json!({
            "access_token": "acc-1",
            "refresh_token": "ref-1",
            "expires_in": 3599,
            "scope": GOOGLE_AI_PLAN_OAUTH_SCOPES,
            "id_token": id_token
        })
        .to_string();

        let (url, captured) =
            spawn_mock_token_server(vec![(StatusCode::OK, vec![("dpop-nonce", "ign")], ok_body)])
                .await;
        let key = generate_dpop_key().unwrap();
        let http_client = reqwest::Client::new();
        let creds = OAuthClientCredentials::new(
            "app-client".to_owned(),
            "app-secret".to_owned(),
            "pi/0.68.0".to_owned(),
        )
        .with_token_url(url);

        let exchanged = exchange_authorization_code(
            &http_client,
            &creds,
            "4/0Acode",
            "verifier-1",
            "http://127.0.0.1:12345/oauth2callback",
            "nonce-xyz",
            &key,
        )
        .await
        .unwrap();
        assert_eq!(exchanged.access_token, "acc-1");
        assert_eq!(exchanged.refresh_token, "ref-1");
        assert_eq!(exchanged.email.as_deref(), Some("user@ultra.test"));
        assert!(
            exchanged.dpop_nonce.is_none(),
            "exchange DPoP nonce is not reused for refresh"
        );

        let calls = captured.lock().unwrap();
        assert_eq!(calls.len(), 1);
        // Independently precomputed base64url(SHA-256("4/0Acode")).
        assert_eq!(
            calls[0].1["jti"],
            "jG1YvHsoTdLxg58L0e2KdHCQvf3qh3h2eQXMx4FtSKU"
        );
    }
}
