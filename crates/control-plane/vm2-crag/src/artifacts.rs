//! Purchased CRAG & CRAGGemini artifact broker client, grant verification, presigned link
//! issuance, and offline `.tar.gz` package builder.
//!
//! 1:1 port of:
//! - `src/lib/gemini/artifact-grant.mjs`
//! - `src/lib/admin/artifact-download.mjs`
//! - `src/lib/admin/artifact-routes.mjs` (service layer)

use crate::authority::AUTHORITY;
use crate::fetch::{Fetch, FetchRequest, NodeFetch};
use crate::host_id::{DMI_UUID_FILE, NET_DIRECTORY, dmi_device_raw, mac_device_raw};
use crate::kernel_catalog::{gemini_payload_version, is_crag_payload_tag};
use crate::license::token::{ed25519_from_pem, is_hex64, public_key_id, sha_hex};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_ARTIFACT_BROKER_URL: &str = "https://dl.vm2api.org";
pub const DEFAULT_GEMINI_AUTHORITY_URL: &str = "https://www.vm2api.org/gemini";

pub const PRODUCTS: &[&str] = &["crag", "craggemini"];
pub fn crag_asset() -> &'static str {
    if vm2_core::crag_target::process_arch() == "arm64" {
        crate::release_kernel::CRAG_ARM64_ASSET
    } else {
        crate::release_kernel::CRAG_AMD64_ASSET
    }
}

fn artifact_arch(product: &str) -> &'static str {
    if product == "crag" && vm2_core::crag_target::process_arch() == "arm64" {
        "linux-arm64"
    } else {
        "linux-amd64"
    }
}
pub const CRAG_OPTIONAL_ASSETS: &[&str] = &["manifest.json"];
pub const CRAGGEMINI_REQUIRED_ASSETS: &[&str] = &[
    "craggemini",
    "craggemini.payload.enc",
    "libagy_bridge.so",
    "crag-license-public.pem",
    "manifest.json",
];

const MAX_PACKAGE_MEMBER_BYTES: usize = 64 * 1024 * 1024;
const MAX_SMALL_ASSET_BYTES: usize = 65_536;
const BROKER_TIMEOUT: Duration = Duration::from_secs(8);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Debug)]
pub struct ArtifactError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl ArtifactError {
    pub fn new(code: impl Into<String>, status: u16) -> Self {
        let code = code.into();
        let message = code.clone();
        Self {
            status,
            code,
            message,
        }
    }

    pub fn mapped_status(&self) -> u16 {
        match self.status {
            400 | 401 | 403 | 404 | 410 | 503 => self.status,
            _ => 502,
        }
    }

    pub fn mapped_code(&self) -> String {
        if self.code == "crag_purchase_required"
            || self.code == "gemini_purchase_required"
            || (self.code.starts_with("artifact_")
                && self.code.len() > "artifact_".len()
                && self.code["artifact_".len()..]
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'_'))
        {
            self.code.clone()
        } else {
            "artifact_download_unavailable".to_owned()
        }
    }
}

#[derive(Clone, Debug)]
pub struct ArtifactBroker {
    pub broker_url: String,
    pub token: String,
    pub expires_at: i64,
    pub jti: String,
}

#[derive(Clone, Debug)]
pub struct BuiltPackage {
    pub filename: String,
    pub version: String,
    pub tag: String,
    pub sha256: String,
    pub bytes: Vec<u8>,
}

fn now_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn is_valid_product(product: &str) -> bool {
    PRODUCTS.contains(&product)
}

pub fn is_valid_asset(product: &str, asset: &str) -> bool {
    match product {
        "crag" => asset == crag_asset() || asset == "manifest.json",
        "craggemini" => CRAGGEMINI_REQUIRED_ASSETS.contains(&asset),
        _ => false,
    }
}

pub fn is_valid_tag(product: &str, tag: &str) -> bool {
    match product {
        "crag" => is_crag_payload_tag(tag),
        "craggemini" => !gemini_payload_version(tag).is_empty(),
        _ => false,
    }
}

pub fn is_allowed_broker_origin(url: &str) -> bool {
    let clean = url.trim().trim_end_matches('/');
    if clean == DEFAULT_ARTIFACT_BROKER_URL {
        return true;
    }
    let Some(port) = clean.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    let b = port.as_bytes();
    !b.is_empty() && b.len() <= 5 && b[0] != b'0' && b.iter().all(u8::is_ascii_digit)
}

pub fn resolve_artifact_broker_origin(override_url: Option<&str>) -> Result<String, ArtifactError> {
    let env_val = std::env::var("VM2API_ARTIFACT_BROKER_URL").ok();
    let raw = override_url
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env_val.as_deref().filter(|s| !s.trim().is_empty()))
        .unwrap_or(DEFAULT_ARTIFACT_BROKER_URL);
    let clean = raw.trim().trim_end_matches('/').to_owned();
    if !is_allowed_broker_origin(&clean) {
        return Err(ArtifactError::new("artifact_broker_url_invalid", 500));
    }
    Ok(clean)
}

pub fn read_artifact_issuer(
    project_root: &Path,
    product: &str,
) -> Result<VerifyingKey, ArtifactError> {
    if !is_valid_product(product) {
        return Err(ArtifactError::new("artifact_product_invalid", 400));
    }
    let payload_path = project_root.join("deploy").join("payload.json");
    let raw_text = std::fs::read_to_string(&payload_path)
        .map_err(|_| ArtifactError::new("artifact_authority_unconfigured", 503))?;
    let descriptor: Value = serde_json::from_str(&raw_text)
        .map_err(|_| ArtifactError::new("artifact_authority_unconfigured", 503))?;

    let auth = if product == "crag" {
        descriptor.get("crag_authorization")
    } else if descriptor
        .get("geminiPublicKeyPin")
        .and_then(|v| v.get("issuer_public_key_pem"))
        .and_then(Value::as_str)
        .is_some()
    {
        descriptor.get("geminiPublicKeyPin")
    } else {
        descriptor.get("geminiDefaultLinuxAmd64")
    }
    .ok_or_else(|| ArtifactError::new("artifact_authority_unconfigured", 503))?;

    let pem = auth
        .get("issuer_public_key_pem")
        .and_then(Value::as_str)
        .ok_or_else(|| ArtifactError::new("artifact_authority_unconfigured", 503))?;
    let key_id = auth
        .get("issuer_public_key_id")
        .and_then(Value::as_str)
        .ok_or_else(|| ArtifactError::new("artifact_authority_unconfigured", 503))?;
    let vk = ed25519_from_pem(pem)
        .ok_or_else(|| ArtifactError::new("artifact_authority_unconfigured", 503))?;

    if public_key_id(&vk) != key_id {
        return Err(ArtifactError::new("artifact_authority_unconfigured", 503));
    }

    let pem_sha = if product == "crag" {
        let (key, arch) = if vm2_core::crag_target::process_arch() == "arm64" {
            ("cragDefaultLinuxArm64", "arm64")
        } else {
            ("cragDefaultLinuxAmd64", "amd64")
        };
        descriptor
            .get(key)
            .and_then(|v| v.get("issuer_public_key_sha256"))
            .and_then(Value::as_str)
            .or_else(|| crate::package::issuer_pin(&descriptor, arch))
    } else {
        descriptor
            .get("geminiPublicKeyPin")
            .and_then(|v| v.get("crag-license-public.pem"))
            .and_then(|v| v.get("sha256"))
            .and_then(Value::as_str)
            .or_else(|| {
                descriptor
                    .get("geminiDefaultLinuxAmd64")
                    .and_then(|v| v.get("assets"))
                    .and_then(|v| v.get("crag-license-public.pem"))
                    .and_then(|v| v.get("sha256"))
                    .and_then(Value::as_str)
            })
    };

    if let Some(expected_sha) = pem_sha {
        if sha_hex(pem.as_bytes()) != expected_sha {
            return Err(ArtifactError::new("artifact_authority_unconfigured", 503));
        }
    }
    Ok(vk)
}

fn decode_b64url_strict(s: &str) -> Result<Vec<u8>, ArtifactError> {
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ArtifactError::new("artifact_grant_invalid", 502));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(s.as_bytes())
        .map_err(|_| ArtifactError::new("artifact_grant_invalid", 502))?;
    if URL_SAFE_NO_PAD.encode(&bytes) != s {
        return Err(ArtifactError::new("artifact_grant_invalid", 502));
    }
    Ok(bytes)
}

pub fn validate_artifact_grant_response(
    data: &Value,
    product: &str,
    host_id: &str,
    public_key: &VerifyingKey,
    expected_broker_url: &str,
    now_s: i64,
) -> Result<ArtifactBroker, ArtifactError> {
    let invalid = || ArtifactError::new("artifact_grant_invalid", 502);
    let obj = data.as_object().ok_or_else(invalid)?;
    let grant = obj
        .get("grant")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if grant.len() > 2048
        || !is_valid_product(product)
        || !is_hex64(host_id)
        || !is_allowed_broker_origin(expected_broker_url)
        || obj.get("broker_url").and_then(Value::as_str) != Some(expected_broker_url)
    {
        return Err(invalid());
    }
    let parts: Vec<&str> = grant.split('.').collect();
    if parts.len() != 3 || parts[0] != "CRAGD1" {
        return Err(invalid());
    }
    let raw = decode_b64url_strict(parts[1])?;
    let sig_bytes = decode_b64url_strict(parts[2])?;
    if sig_bytes.len() != 64 {
        return Err(invalid());
    }
    let sig_arr: [u8; 64] = sig_bytes.try_into().map_err(|_| invalid())?;
    let sig = Signature::from_bytes(&sig_arr);
    let mut signed_msg = Vec::with_capacity(7 + raw.len());
    signed_msg.extend_from_slice(b"CRAGD1\0");
    signed_msg.extend_from_slice(&raw);
    public_key
        .verify(&signed_msg, &sig)
        .map_err(|_| invalid())?;

    let raw_str = std::str::from_utf8(&raw).map_err(|_| invalid())?;
    let claims: Value = serde_json::from_str(raw_str).map_err(|_| invalid())?;
    let cobj = claims.as_object().ok_or_else(invalid)?;
    let mut keys: Vec<&str> = cobj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys
        != [
            "arch", "channels", "exp", "host_id", "iat", "jti", "product", "v",
        ]
    {
        return Err(invalid());
    }
    let v = cobj.get("v").and_then(Value::as_i64).ok_or_else(invalid)?;
    let c_product = cobj
        .get("product")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let c_host = cobj
        .get("host_id")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let c_arch = cobj
        .get("arch")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let c_jti = cobj
        .get("jti")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let iat = cobj
        .get("iat")
        .and_then(Value::as_i64)
        .ok_or_else(invalid)?;
    let exp = cobj
        .get("exp")
        .and_then(Value::as_i64)
        .ok_or_else(invalid)?;
    let channels = cobj
        .get("channels")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let jti_ok = (8..=64).contains(&c_jti.len())
        && c_jti
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if v != 1
        || c_product != product
        || c_host != host_id
        || c_arch != artifact_arch(product)
        || !jti_ok
        || iat < 0
        || iat > now_s + 30
        || exp <= now_s
        || exp <= iat
        || exp - iat > 900
        || channels.len() != 1
        || channels[0].as_str() != Some("stable")
        || obj.get("product").and_then(Value::as_str) != Some(product)
        || obj.get("arch").and_then(Value::as_str) != Some(c_arch)
        || obj.get("jti").and_then(Value::as_str) != Some(c_jti)
        || obj.get("issued_at").and_then(Value::as_i64) != Some(iat)
        || obj.get("expires_at").and_then(Value::as_i64) != Some(exp)
    {
        return Err(invalid());
    }

    Ok(ArtifactBroker {
        broker_url: expected_broker_url.to_owned(),
        token: grant.to_owned(),
        expires_at: exp,
        jti: c_jti.to_owned(),
    })
}

fn read_trimmed_file(path: &Path, max_len: usize) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() > max_len {
        return None;
    }
    let s = String::from_utf8(bytes).ok()?;
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn sample_host_id(domain: &str) -> Option<String> {
    if let Ok(override_file) = std::env::var("KIN_CRAG_HOST_ID_FILE") {
        let trimmed = override_file.trim();
        if !trimmed.is_empty() {
            if let Some(raw) = read_trimmed_file(Path::new(trimmed), 256) {
                if let Some(norm) = crate::host_id::normalize_device_uuid(&raw) {
                    return Some(sha_hex(
                        format!("{domain}{}", norm.replace('-', "")).as_bytes(),
                    ));
                }
            }
        }
    }
    if let Some(raw) = read_trimmed_file(Path::new("/run/crag-host-machine-id"), 256) {
        if let Some(norm) = crate::host_id::normalize_device_uuid(&raw) {
            return Some(sha_hex(
                format!("{domain}{}", norm.replace('-', "")).as_bytes(),
            ));
        }
    }
    if let Some(mac_raw) = mac_device_raw(Path::new(NET_DIRECTORY)) {
        return Some(sha_hex(format!("{domain}{mac_raw}").as_bytes()));
    }
    if let Some(dmi_raw) = dmi_device_raw(Path::new(DMI_UUID_FILE)) {
        return Some(sha_hex(format!("{domain}{dmi_raw}").as_bytes()));
    }
    if let Some(mid) = read_trimmed_file(Path::new("/etc/machine-id"), 256) {
        if let Some(norm) = crate::host_id::normalize_device_uuid(&mid) {
            return Some(sha_hex(
                format!("{domain}{}", norm.replace('-', "")).as_bytes(),
            ));
        }
    }
    None
}

fn resolve_authority_origin(product: &str) -> Result<String, ArtifactError> {
    let raw = if product == "crag" {
        std::env::var("KIN_CRAG_AUTHORITY_URL")
            .ok()
            .or_else(|| std::env::var("VM2API_CRAG_AUTHORITY_URL").ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| AUTHORITY.to_owned())
    } else {
        std::env::var("KIN_GEMINI_CRAG_AUTHORITY_URL")
            .ok()
            .or_else(|| std::env::var("KIN_CRAG_GEMINI_AUTHORITY_URL").ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_GEMINI_AUTHORITY_URL.to_owned())
    };
    let clean = raw.trim().trim_end_matches('/').to_owned();
    let allowed = if product == "crag" {
        clean == AUTHORITY || clean.starts_with("http://127.0.0.1:")
    } else {
        clean == DEFAULT_GEMINI_AUTHORITY_URL || clean.starts_with("http://127.0.0.1:")
    };
    if !allowed {
        return Err(ArtifactError::new("artifact_authority_unavailable", 502));
    }
    Ok(clean)
}

async fn call_subscription_authority(
    fetch: &dyn Fetch,
    origin: &str,
    action: &str,
    host_id: &str,
    credential: Option<&str>,
    extra: Value,
) -> Result<Value, ArtifactError> {
    let mut body_map = match extra {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    body_map.insert("host_id".into(), Value::String(host_id.to_owned()));
    let body_bytes = serde_json::to_vec(&Value::Object(body_map))
        .map_err(|_| ArtifactError::new("artifact_authority_unavailable", 502))?;
    let mut headers = vec![
        ("content-type".to_owned(), "application/json".to_owned()),
        ("accept".to_owned(), "application/json".to_owned()),
    ];
    if let Some(c) = credential.filter(|s| !s.trim().is_empty()) {
        headers.push(("authorization".to_owned(), format!("Bearer {}", c.trim())));
    }
    let resp = fetch
        .fetch(FetchRequest {
            method: "POST".to_owned(),
            url: format!("{origin}/v1/host-subscriptions/{action}"),
            headers,
            body: Some(body_bytes),
            cache_no_store: true,
            timeout: BROKER_TIMEOUT,
            max_body: 2 * 1024 * 1024,
        })
        .await
        .map_err(|_| ArtifactError::new("artifact_authority_unavailable", 502))?;

    let envelope: Value = serde_json::from_slice(&resp.body)
        .map_err(|_| ArtifactError::new("artifact_authority_unavailable", 502))?;
    if resp.ok() && envelope.get("ok") == Some(&Value::Bool(true)) {
        if let Some(data) = envelope.get("data") {
            return Ok(data.clone());
        }
    }
    if envelope.get("ok") == Some(&Value::Bool(false)) {
        if let Some(code) = envelope
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
        {
            return Err(ArtifactError::new(code, resp.status));
        }
    }
    Err(ArtifactError::new("artifact_authority_unavailable", 502))
}

fn purchase_required_code(product: &str) -> &'static str {
    if product == "craggemini" {
        "gemini_purchase_required"
    } else {
        "crag_purchase_required"
    }
}

pub async fn get_purchased_artifact_broker(
    project_root: &Path,
    data_dir: &Path,
    product: &str,
    broker_url_override: Option<&str>,
) -> Result<ArtifactBroker, ArtifactError> {
    if !is_valid_product(product) {
        return Err(ArtifactError::new("artifact_product_invalid", 400));
    }
    let purchase_code = purchase_required_code(product);
    let expected_broker = resolve_artifact_broker_origin(broker_url_override)?;
    let issuer_key = read_artifact_issuer(project_root, product)?;

    let sub_root = if product == "crag" {
        data_dir.join("crag-subscription")
    } else {
        data_dir.join("crag-gemini-subscription")
    };
    let public_dir = sub_root.join("public");
    let private_dir = sub_root.join("private");
    let host_file = public_dir.join("host_id");
    let cred_file = private_dir.join("credential");
    let domain = if product == "crag" {
        "crag-host-v1:"
    } else {
        "crag-gemini-host-v1:"
    };

    let host_id = read_trimmed_file(&host_file, 128)
        .filter(|s| is_hex64(s))
        .or_else(|| sample_host_id(domain))
        .ok_or_else(|| ArtifactError::new(purchase_code, 403))?;
    let mut credential = read_trimmed_file(&cred_file, 256);

    let origin = resolve_authority_origin(product)?;
    let fetch = NodeFetch;

    // If credential is missing, attempt placeholder bootstrap from authority `status` + `recover`.
    if credential.is_none() {
        if let Ok(remote) =
            call_subscription_authority(&fetch, &origin, "status", &host_id, None, json!({})).await
        {
            if let Some(ent) = remote
                .get("entitlement")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let mut raw = [0u8; 32];
                if getrandom::getrandom(&mut raw).is_ok() {
                    let replacement = URL_SAFE_NO_PAD.encode(raw);
                    if call_subscription_authority(
                        &fetch,
                        &origin,
                        "recover",
                        &host_id,
                        Some(&replacement),
                        json!({ "entitlement": ent }),
                    )
                    .await
                    .is_ok()
                    {
                        let _ = std::fs::create_dir_all(&private_dir);
                        let _ = std::fs::write(&cred_file, format!("{replacement}\n"));
                        credential = Some(replacement);
                    }
                }
            }
        }
    }

    let Some(cred) = credential else {
        return Err(ArtifactError::new(purchase_code, 403));
    };

    let issued = match call_subscription_authority(
        &fetch,
        &origin,
        "artifact-grant",
        &host_id,
        Some(&cred),
        json!({ "arch": artifact_arch(product) }),
    )
    .await
    {
        Ok(d) => d,
        Err(err) => {
            if matches!(
                err.code.as_str(),
                "not_found" | "host_subscription_inactive" | "auth_forbidden"
            ) {
                return Err(ArtifactError::new(purchase_code, 403));
            }
            return Err(err);
        }
    };

    validate_artifact_grant_response(
        &issued,
        product,
        &host_id,
        &issuer_key,
        &expected_broker,
        now_sec(),
    )
}

fn parse_semver(s: &str) -> Option<(u64, u64, u64, u8, u64)> {
    let (core, suffix) = match s.split_once('-') {
        Some((c, suf)) => (c, Some(suf)),
        None => (s, None),
    };
    let nums: Vec<u64> = core
        .split('.')
        .map(|p| p.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    if nums.len() != 3 {
        return None;
    }
    let (tier, rc_num) = match suffix {
        None => (2u8, 0u64),
        Some("legacy") => (1u8, 0u64),
        Some(other) => {
            let n = other.strip_prefix("rc.")?.parse::<u64>().ok()?;
            (0u8, n)
        }
    };
    Some((nums[0], nums[1], nums[2], tier, rc_num))
}

fn normalize_catalog_release(product: &str, row: &Value) -> Option<Value> {
    let obj = row.as_object()?;
    let tag = obj.get("tag")?.as_str()?;
    let raw_assets = obj.get("assets")?.as_object()?;
    let mut assets = Map::new();

    if product == "craggemini" {
        let ver_match = gemini_payload_version(tag);
        if ver_match.is_empty() {
            return None;
        }
        for name in CRAGGEMINI_REQUIRED_ASSETS {
            let entry = raw_assets.get(*name)?.as_object()?;
            let size = entry.get("size")?.as_i64()?;
            let sha = entry.get("sha256")?.as_str()?;
            if size <= 0 || !is_hex64(sha) {
                return None;
            }
            assets.insert((*name).to_owned(), json!({ "size": size, "sha256": sha }));
        }
        let version = obj
            .get("version")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ver_match);
        let channel = obj
            .get("channel")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("stable");
        return Some(json!({
            "tag": tag,
            "version": version,
            "channel": channel,
            "assets": assets,
        }));
    }

    if product == "crag" {
        if !is_crag_payload_tag(tag) {
            return None;
        }
        let ver_match = tag.split("-crag-").nth(1)?.to_owned();
        let name = crag_asset();
        let entry = raw_assets.get(name)?.as_object()?;
        let size = entry.get("size")?.as_i64()?;
        let sha = entry.get("sha256")?.as_str()?;
        if size <= 0 || !is_hex64(sha) {
            return None;
        }
        assets.insert(name.to_owned(), json!({ "size": size, "sha256": sha }));
        for name in CRAG_OPTIONAL_ASSETS {
            if let Some(entry) = raw_assets.get(*name).and_then(Value::as_object) {
                if let (Some(size), Some(sha)) = (
                    entry.get("size").and_then(Value::as_i64),
                    entry.get("sha256").and_then(Value::as_str),
                ) {
                    if size > 0 && is_hex64(sha) {
                        assets.insert((*name).to_owned(), json!({ "size": size, "sha256": sha }));
                    }
                }
            }
        }
        let version = obj
            .get("version")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ver_match);
        let channel = obj
            .get("channel")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("stable");
        let mut out = Map::new();
        out.insert("tag".into(), json!(tag));
        out.insert("version".into(), json!(version));
        out.insert("channel".into(), json!(channel));
        if let Some(msha) = obj
            .get("manifest_sha256")
            .and_then(Value::as_str)
            .filter(|s| is_hex64(s))
        {
            out.insert("manifest_sha256".into(), json!(msha));
        }
        out.insert("assets".into(), Value::Object(assets));
        return Some(Value::Object(out));
    }

    None
}

pub async fn list_purchased_artifact_releases(
    project_root: &Path,
    data_dir: &Path,
    product: &str,
) -> Result<Value, ArtifactError> {
    let broker = get_purchased_artifact_broker(project_root, data_dir, product, None).await?;
    let fetch = NodeFetch;
    let url = format!(
        "{}/v1/catalog?product={}&arch={}",
        broker.broker_url,
        product,
        artifact_arch(product)
    );
    let resp = fetch
        .fetch(FetchRequest {
            method: "GET".to_owned(),
            url,
            headers: vec![
                (
                    "authorization".to_owned(),
                    format!("Bearer {}", broker.token),
                ),
                ("accept".to_owned(), "application/json".to_owned()),
                (
                    "user-agent".to_owned(),
                    "vm2api-artifact-client/1.0".to_owned(),
                ),
            ],
            body: None,
            cache_no_store: false,
            timeout: BROKER_TIMEOUT,
            max_body: 4 * 1024 * 1024,
        })
        .await
        .map_err(|_| ArtifactError::new("artifact_download_unavailable", 502))?;

    if !resp.ok() {
        return Err(if resp.status == 403 {
            ArtifactError::new("artifact_forbidden", 403)
        } else {
            ArtifactError::new("artifact_download_unavailable", 502)
        });
    }

    let data: Value = serde_json::from_slice(&resp.body)
        .map_err(|_| ArtifactError::new("artifact_catalog_invalid", 502))?;
    if data.get("ok") != Some(&Value::Bool(true))
        || data
            .get("arch")
            .is_some_and(|a| a != artifact_arch(product))
        || data.get("product").is_some_and(|p| p != product)
    {
        return Err(ArtifactError::new("artifact_catalog_invalid", 502));
    }
    let raw_releases = data
        .get("releases")
        .and_then(Value::as_array)
        .ok_or_else(|| ArtifactError::new("artifact_catalog_invalid", 502))?;
    let mut releases: Vec<Value> = raw_releases
        .iter()
        .filter_map(|row| normalize_catalog_release(product, row))
        .collect();
    releases.sort_by(|a, b| {
        let va = a.get("version").and_then(Value::as_str).unwrap_or("");
        let vb = b.get("version").and_then(Value::as_str).unwrap_or("");
        let ord = match (parse_semver(va), parse_semver(vb)) {
            (Some(pa), Some(pb)) => pb.cmp(&pa),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => vb.cmp(va),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
        let ta = a.get("tag").and_then(Value::as_str).unwrap_or("");
        let tb = b.get("tag").and_then(Value::as_str).unwrap_or("");
        tb.cmp(ta)
    });

    Ok(json!({
        "product": product,
        "arch": artifact_arch(product),
        "broker_url": broker.broker_url,
        "releases": releases,
    }))
}

fn is_valid_signed_pathname(pathname: &str) -> bool {
    let Some(rest) = pathname.strip_prefix("/v1/signed/") else {
        return false;
    };
    let Some((tok, sig)) = rest.split_once('.') else {
        return false;
    };
    !tok.is_empty()
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && is_hex64(sig)
}

async fn presign_with_broker(
    fetch: &dyn Fetch,
    broker: &ArtifactBroker,
    product: &str,
    tag: &str,
    asset: &str,
    ttl_seconds: i64,
) -> Result<Value, ArtifactError> {
    let now_s = now_sec();
    let ttl = ttl_seconds.min(900).min(broker.expires_at - now_s);
    if ttl < 1 {
        return Err(ArtifactError::new("artifact_grant_expired", 403));
    }
    let body = serde_json::to_vec(&json!({
        "product": product,
        "arch": artifact_arch(product),
        "tag": tag,
        "asset": asset,
        "ttl_seconds": ttl,
        "mode": "worker_signed",
    }))
    .map_err(|_| ArtifactError::new("artifact_download_unavailable", 502))?;
    let resp = fetch
        .fetch(FetchRequest {
            method: "POST".to_owned(),
            url: format!("{}/v1/presign", broker.broker_url),
            headers: vec![
                (
                    "authorization".to_owned(),
                    format!("Bearer {}", broker.token),
                ),
                ("content-type".to_owned(), "application/json".to_owned()),
                (
                    "user-agent".to_owned(),
                    "vm2api-artifact-client/1.0".to_owned(),
                ),
            ],
            body: Some(body),
            cache_no_store: false,
            timeout: BROKER_TIMEOUT,
            max_body: 64 * 1024,
        })
        .await
        .map_err(|_| ArtifactError::new("artifact_download_unavailable", 502))?;

    if !resp.ok() {
        return Err(match resp.status {
            403 => ArtifactError::new("artifact_forbidden", 403),
            404 => ArtifactError::new("artifact_not_found", 404),
            410 => ArtifactError::new("artifact_yanked", 410),
            _ => ArtifactError::new("artifact_download_unavailable", 502),
        });
    }

    let data: Value = serde_json::from_slice(&resp.body)
        .map_err(|_| ArtifactError::new("artifact_link_invalid", 502))?;
    let raw_url = data
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| ArtifactError::new("artifact_link_invalid", 502))?;
    let parsed =
        url::Url::parse(raw_url).map_err(|_| ArtifactError::new("artifact_link_invalid", 502))?;
    let expires_str = data
        .get("expires_at")
        .and_then(Value::as_str)
        .ok_or_else(|| ArtifactError::new("artifact_link_invalid", 502))?;
    let expires_ms = vm2_core::jscompat_local::time::date_parse(expires_str)
        .filter(|ms| ms.is_finite())
        .map(|ms| ms as i64)
        .ok_or_else(|| ArtifactError::new("artifact_link_invalid", 502))?;
    let origin = parsed.origin().ascii_serialization();
    if data.get("ok") != Some(&Value::Bool(true))
        || data
            .get("arch")
            .is_some_and(|a| a != artifact_arch(product))
        || data.get("product").is_some_and(|p| p != product)
        || data.get("asset").is_some_and(|a| a != asset)
        || data.get("tag").is_some_and(|t| t != tag)
        || data.get("route").and_then(Value::as_str) != Some("worker_signed")
        || origin != broker.broker_url
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !is_valid_signed_pathname(parsed.path())
        || expires_ms > broker.expires_at * 1000
        || expires_ms > (now_s + ttl + 2) * 1000
        || expires_ms <= now_ms()
    {
        return Err(ArtifactError::new("artifact_link_invalid", 502));
    }

    let mut out = Map::new();
    out.insert("tag".into(), json!(tag));
    out.insert("asset".into(), json!(asset));
    out.insert("url".into(), json!(parsed.as_str()));
    out.insert("expires_at".into(), json!(expires_str));
    if let Some(size) = data.get("size").and_then(Value::as_i64).filter(|s| *s > 0) {
        out.insert("size".into(), json!(size));
    }
    if let Some(sha) = data
        .get("sha256")
        .and_then(Value::as_str)
        .filter(|s| is_hex64(s))
    {
        out.insert("sha256".into(), json!(sha));
    }
    Ok(Value::Object(out))
}

pub async fn create_purchased_artifact_link(
    project_root: &Path,
    data_dir: &Path,
    product: &str,
    tag: &str,
    asset: &str,
    ttl_seconds: i64,
) -> Result<Value, ArtifactError> {
    let broker = get_purchased_artifact_broker(project_root, data_dir, product, None).await?;
    presign_with_broker(&NodeFetch, &broker, product, tag, asset, ttl_seconds).await
}

pub async fn create_purchased_artifact_bundle_links(
    project_root: &Path,
    data_dir: &Path,
    product: &str,
    tag: &str,
    ttl_seconds: i64,
) -> Result<Value, ArtifactError> {
    if product != "craggemini" {
        return Err(ArtifactError::new("artifact_product_invalid", 400));
    }
    let broker = get_purchased_artifact_broker(project_root, data_dir, product, None).await?;
    let fetch = NodeFetch;
    let futs = CRAGGEMINI_REQUIRED_ASSETS
        .iter()
        .map(|asset| presign_with_broker(&fetch, &broker, product, tag, asset, ttl_seconds));
    let files = futures_util::future::try_join_all(futs).await?;
    let expires_at = files
        .first()
        .and_then(|f| f.get("expires_at"))
        .cloned()
        .unwrap_or(Value::Null);
    Ok(json!({
        "product": product,
        "arch": artifact_arch(product),
        "tag": tag,
        "expires_at": expires_at,
        "files": files,
    }))
}

fn write_octal(target: &mut [u8], offset: usize, length: usize, value: u64) {
    let width = length - 1;
    let digits = format!("{value:0>width$o}");
    let slice = if digits.len() > width {
        &digits[digits.len() - width..]
    } else {
        &digits
    };
    target[offset..offset + width].copy_from_slice(slice.as_bytes());
    target[offset + width] = 0;
}

fn build_ustar_tar(entries: &[(&str, &[u8], u64)]) -> Result<Vec<u8>, ArtifactError> {
    let now_s = now_sec().max(0) as u64;
    let mut out = Vec::new();
    for &(name, content, mode) in entries {
        let name_bytes = name.as_bytes();
        if name_bytes.is_empty()
            || name_bytes.len() > 100
            || name.starts_with('/')
            || name.contains("..")
        {
            return Err(ArtifactError::new("artifact_package_invalid", 500));
        }
        let mut header = [0u8; 512];
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        write_octal(&mut header, 100, 8, mode);
        write_octal(&mut header, 108, 8, 0);
        write_octal(&mut header, 116, 8, 0);
        write_octal(&mut header, 124, 12, content.len() as u64);
        write_octal(&mut header, 136, 12, now_s);
        header[148..156].fill(b' ');
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[265..269].copy_from_slice(b"root");
        header[297..301].copy_from_slice(b"root");
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let chk = format!("{sum:06o}");
        header[148..154].copy_from_slice(chk.as_bytes());
        header[154] = 0;
        header[155] = b' ';
        out.extend_from_slice(&header);
        if !content.is_empty() {
            out.extend_from_slice(content);
            let rem = content.len() % 512;
            if rem != 0 {
                out.resize(out.len() + (512 - rem), 0);
            }
        }
    }
    out.resize(out.len() + 1024, 0);
    Ok(out)
}

fn build_craggemini_install_script(tag: &str, version: &str) -> String {
    format!(
        r#"#!/usr/bin/env bash
set -euo pipefail

# CRAGGemini 一键离线/本地安装脚本
# 版本: v{version} ({tag})
# 用法: sudo bash install.sh [--dir /opt/vm2api]

INSTALL_DIR="/opt/vm2api"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dir)
      INSTALL_DIR="${{2:?缺少 --dir 参数}}"
      shift 2
      ;;
    -h|--help)
      echo "用法: sudo bash install.sh [--dir /opt/vm2api]"
      exit 0
      ;;
    *)
      echo "未知参数: $1" >&2
      exit 1
      ;;
  esac
done

if [[ "$(uname -s)" != "Linux" ]] || [[ "$(uname -m)" != "x86_64" && "$(uname -m)" != "amd64" ]]; then
  echo "错误: CRAGGemini 仅支持 Linux amd64 (x86_64) 宿主机。" >&2
  exit 1
fi

if [[ "${{EUID:-$(id -u)}}" -ne 0 ]]; then
  echo "错误: 请使用 root 或 sudo 运行此安装脚本（sudo bash install.sh）。" >&2
  exit 1
fi

if ! command -v python3 >/dev/null 2>&1; then
  echo "错误: 安装 CRAGGemini 需要 python3（用于校验清单并对齐 Antigravity CLI）。" >&2
  exit 1
fi

GEMINI_FETCHER=/usr/local/lib/vm2api-gemini/scripts/fetch-default-gemini.py

# 按载荷 manifest.json 的 min_agy_version 准备 $1/agy（$2 为现有 agy）。对不齐时返回非零，
# 绝不把新内核和不满足要求的旧 agy 装在一起。
align_agy() {{
  local stage="$1" current_agy="$2" min have=""
  if [[ -f "$GEMINI_FETCHER" ]] && grep -Fq -- '--payload-manifest' "$GEMINI_FETCHER"; then
    local -a args=(--agy-only --payload-manifest "$stage/manifest.json" --dest "$stage/agy")
    if [[ -f "$current_agy" ]]; then
      args+=(--reuse-agy "$current_agy")
    fi
    python3 -I "$GEMINI_FETCHER" "${{args[@]}}" || return 1
    return 0
  fi
  local bounds min="" max=""
  bounds="$(python3 - "$stage/manifest.json" << 'PY'
import json, re, sys
m = json.load(open(sys.argv[1], encoding="utf-8"))
caps = m.get("protocol_capabilities") if isinstance(m.get("protocol_capabilities"), dict) else {{}}
min_v = m.get("min_agy_version") or caps.get("min_agy_version") or ""
max_v = m.get("max_agy_version") or caps.get("max_agy_version") or ""
if not max_v:
    gates = set()
    for item in (m.get("capabilities") or []):
        if isinstance(item, str):
            hit = re.fullmatch(r"agy_(\d+)_(\d+)_(\d+)_canonical_gate_v\d+", item.strip())
            if hit:
                gates.add(".".join(hit.groups()))
    for k, val in caps.items():
        if val is True and isinstance(k, str):
            hit = re.fullmatch(r"agy_(\d+)_(\d+)_(\d+)_canonical_gate_v\d+", k.strip())
            if hit:
                gates.add(".".join(hit.groups()))
    if gates:
        max_v = max(gates, key=lambda s: tuple(int(p) for p in s.split(".")))
print(f"{{min_v if isinstance(min_v, str) else ''}}|{{max_v if isinstance(max_v, str) else ''}}")
PY
)" || return 1
  IFS='|' read -r min max <<< "$bounds"
  if [[ -n "$min" || -n "$max" ]]; then
    if [[ -x "$current_agy" ]]; then
      have="$(AGY_CLI_DISABLE_AUTO_UPDATE=true "$current_agy" --version 2>/dev/null | head -n 1)" || have=""
    fi
    python3 - "$have" "$min" "$max" << 'PY' || return 1
import re, sys
# 与宿主 gemini_agy_patch.parse_agy_semver 一致：同号预发布版低于正式版。
def parse(v):
    m = re.fullmatch(r"(\d+)\.(\d+)\.(\d+)(?:-([A-Za-z0-9._-]+))?", v.strip())
    if not m:
        return None
    major, minor, patch, pre = m.groups()
    return (int(major), int(minor), int(patch), pre is None, pre or "")
have = parse(sys.argv[1])
if sys.argv[2]:
    need = parse(sys.argv[2])
    if need is None:
        raise SystemExit(f"manifest.json 的 min_agy_version 无效: {{sys.argv[2]}}")
    if have is None or have < need:
        raise SystemExit(f"现有 Antigravity CLI {{sys.argv[1] or '缺失'}} 低于载荷要求 {{sys.argv[2]}}")
if sys.argv[3]:
    ceiling = parse(sys.argv[3])
    if ceiling is None:
        raise SystemExit(f"manifest.json 的 max_agy_version 无效: {{sys.argv[3]}}")
    if have is None or have > ceiling:
        raise SystemExit(f"现有 Antigravity CLI {{sys.argv[1] or '缺失'}} 高于载荷支持上限 {{sys.argv[3]}}")
PY
  fi
  if [[ -f "$current_agy" ]]; then
    cp -a "$current_agy" "$stage/agy" || return 1
  fi
  return 0
}}

SCRIPT_DIR="$(cd "$(dirname "${{BASH_SOURCE[0]}}")" && pwd)"
for f in craggemini craggemini.payload.enc libagy_bridge.so crag-license-public.pem manifest.json; do
  if [[ ! -f "$SCRIPT_DIR/$f" ]]; then
    echo "错误: 安装包缺少必要文件 $f" >&2
    exit 1
  fi
done

echo "[1/3] 校验 CRAGGemini v{version} 签名清单摘要..."
if command -v python3 >/dev/null 2>&1; then
  python3 - "$SCRIPT_DIR" << 'PY'
import hashlib, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
manifest = json.loads((root / "manifest.json").read_text("utf-8"))
expected = manifest.get("sha256") or {{}}
for name in ("craggemini", "craggemini.payload.enc", "libagy_bridge.so"):
    want = expected.get(name)
    if not want:
        raise SystemExit(f"manifest.json 缺少 {{name}} 摘要")
    got = hashlib.sha256((root / name).read_bytes()).hexdigest()
    if got != want:
        raise SystemExit(f"{{name}} SHA-256 校验失败: got={{got}} want={{want}}")
print("SHA-256 校验通过")
PY
fi

echo "[2/3] 安装文件到 $INSTALL_DIR/share/gemini/current ..."
TARGET="$INSTALL_DIR/share/gemini/current"
STAGE="$INSTALL_DIR/share/gemini/.staging-v{version}-$$"
mkdir -p "$STAGE"
trap 'rm -rf "$STAGE"' EXIT

install -m 0755 -o root -g root "$SCRIPT_DIR/craggemini" "$STAGE/craggemini"
install -m 0755 -o root -g root "$SCRIPT_DIR/libagy_bridge.so" "$STAGE/libagy_bridge.so"
install -m 0644 -o root -g root "$SCRIPT_DIR/craggemini.payload.enc" "$STAGE/craggemini.payload.enc"
install -m 0644 -o root -g root "$SCRIPT_DIR/crag-license-public.pem" "$STAGE/crag-license-public.pem"
install -m 0644 -o root -g root "$SCRIPT_DIR/manifest.json" "$STAGE/manifest.json"

if ! align_agy "$STAGE" "$TARGET/agy"; then
  echo "错误: 无法按载荷要求（min_agy_version）准备 Antigravity CLI (agy)，现有安装未改动。" >&2
  echo "请先同步宿主 Gemini 组件后重试（会按载荷自动下载并校验匹配的 agy）:" >&2
  echo "  sudo bash $INSTALL_DIR/deploy/install.sh prepare-gemini --dir $INSTALL_DIR" >&2
  exit 1
fi

if [[ -d "$TARGET" ]]; then
  BACKUP="$INSTALL_DIR/share/gemini/previous.$(date -u +%Y%m%dT%H%M%SZ)"
  mv "$TARGET" "$BACKUP"
fi
mv "$STAGE" "$TARGET"
trap - EXIT

echo "[3/3] 检查并重启宿主机服务..."
if command -v systemctl >/dev/null 2>&1 && systemctl list-unit-files vm2api-gemini.service >/dev/null 2>&1; then
  systemctl restart vm2api-gemini.service
  echo "完成: CRAGGemini v{version} 已安装并重启 vm2api-gemini.service。"
else
  echo "完成: CRAGGemini v{version} 已安装到 $TARGET。"
  echo "提示: 若宿主机尚未初始化 Gemini 服务，请运行:"
  echo "  sudo bash $INSTALL_DIR/deploy/install.sh prepare-gemini --dir $INSTALL_DIR"
fi
"#
    )
}

async fn download_broker_asset(
    fetch: &dyn Fetch,
    broker: &ArtifactBroker,
    product: &str,
    tag: &str,
    asset: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, ArtifactError> {
    let url = format!(
        "{}/v1/download/{}/{}/{}/{}",
        broker.broker_url,
        product,
        artifact_arch(product),
        tag,
        asset
    );
    let resp = fetch
        .fetch(FetchRequest {
            method: "GET".to_owned(),
            url,
            headers: vec![
                (
                    "authorization".to_owned(),
                    format!("Bearer {}", broker.token),
                ),
                ("accept".to_owned(), "application/octet-stream".to_owned()),
                (
                    "user-agent".to_owned(),
                    "vm2api-artifact-client/1.0".to_owned(),
                ),
            ],
            body: None,
            cache_no_store: false,
            timeout: DOWNLOAD_TIMEOUT,
            max_body: max_bytes,
        })
        .await
        .map_err(|e| match e {
            crate::fetch::FetchError::TooLarge => {
                ArtifactError::new("artifact_integrity_failed", 502)
            }
            _ => ArtifactError::new("artifact_download_unavailable", 502),
        })?;

    if !resp.ok() {
        return Err(match resp.status {
            403 => ArtifactError::new("artifact_forbidden", 403),
            404 => ArtifactError::new("artifact_not_found", 404),
            410 => ArtifactError::new("artifact_yanked", 410),
            _ => ArtifactError::new("artifact_download_unavailable", 502),
        });
    }
    if resp.body.is_empty() || resp.body.len() > max_bytes {
        return Err(ArtifactError::new("artifact_integrity_failed", 502));
    }
    Ok(resp.body)
}

pub async fn build_purchased_craggemini_package(
    project_root: &Path,
    data_dir: &Path,
    tag: &str,
) -> Result<BuiltPackage, ArtifactError> {
    let version = gemini_payload_version(tag);
    if version.is_empty() {
        return Err(ArtifactError::new("artifact_request_invalid", 400));
    }
    let broker = get_purchased_artifact_broker(project_root, data_dir, "craggemini", None).await?;
    let fetch = NodeFetch;
    let futs = CRAGGEMINI_REQUIRED_ASSETS.iter().map(|asset| {
        let max_bytes = if *asset == "manifest.json" || *asset == "crag-license-public.pem" {
            MAX_SMALL_ASSET_BYTES
        } else {
            MAX_PACKAGE_MEMBER_BYTES
        };
        let fetch_ref = &fetch;
        let broker_ref = &broker;
        async move {
            let bytes =
                download_broker_asset(fetch_ref, broker_ref, "craggemini", tag, asset, max_bytes)
                    .await?;
            Ok::<(&str, Vec<u8>), ArtifactError>((*asset, bytes))
        }
    });
    let downloaded: std::collections::HashMap<&str, Vec<u8>> =
        futures_util::future::try_join_all(futs)
            .await?
            .into_iter()
            .collect();

    let manifest_bytes = downloaded
        .get("manifest.json")
        .ok_or_else(|| ArtifactError::new("artifact_integrity_failed", 502))?;
    let manifest: Value = serde_json::from_slice(manifest_bytes)
        .map_err(|_| ArtifactError::new("artifact_integrity_failed", 502))?;
    let expected_hashes = manifest
        .get("sha256")
        .and_then(Value::as_object)
        .ok_or_else(|| ArtifactError::new("artifact_integrity_failed", 502))?;

    for name in ["craggemini", "craggemini.payload.enc", "libagy_bridge.so"] {
        let want = expected_hashes
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| is_hex64(s))
            .ok_or_else(|| ArtifactError::new("artifact_integrity_failed", 502))?;
        let data = downloaded
            .get(name)
            .ok_or_else(|| ArtifactError::new("artifact_integrity_failed", 502))?;
        if sha_hex(data) != want {
            return Err(ArtifactError::new("artifact_integrity_failed", 502));
        }
    }

    let pinned_key = read_artifact_issuer(project_root, "craggemini")?;
    let pem_bytes = downloaded
        .get("crag-license-public.pem")
        .ok_or_else(|| ArtifactError::new("artifact_integrity_failed", 502))?;
    let pem_str = std::str::from_utf8(pem_bytes)
        .map_err(|_| ArtifactError::new("artifact_integrity_failed", 502))?;
    let downloaded_key = ed25519_from_pem(pem_str)
        .ok_or_else(|| ArtifactError::new("artifact_integrity_failed", 502))?;
    if downloaded_key.as_bytes() != pinned_key.as_bytes() {
        return Err(ArtifactError::new("artifact_integrity_failed", 502));
    }

    let root_dir = format!("craggemini-{version}-linux-amd64");
    let script = build_craggemini_install_script(tag, &version);
    let n1 = format!("{root_dir}/craggemini");
    let n2 = format!("{root_dir}/craggemini.payload.enc");
    let n3 = format!("{root_dir}/libagy_bridge.so");
    let n4 = format!("{root_dir}/crag-license-public.pem");
    let n5 = format!("{root_dir}/manifest.json");
    let n6 = format!("{root_dir}/install.sh");
    let tar_bytes = build_ustar_tar(&[
        (&n1, downloaded["craggemini"].as_slice(), 0o755),
        (&n2, downloaded["craggemini.payload.enc"].as_slice(), 0o644),
        (&n3, downloaded["libagy_bridge.so"].as_slice(), 0o755),
        (&n4, pem_bytes.as_slice(), 0o644),
        (&n5, manifest_bytes.as_slice(), 0o644),
        (&n6, script.as_bytes(), 0o755),
    ])?;

    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&tar_bytes)
        .map_err(|_| ArtifactError::new("artifact_package_invalid", 500))?;
    let gz = enc
        .finish()
        .map_err(|_| ArtifactError::new("artifact_package_invalid", 500))?;
    let sha256 = hex::encode(Sha256::digest(&gz));
    Ok(BuiltPackage {
        filename: format!("{root_dir}.tar.gz"),
        version,
        tag: tag.to_owned(),
        sha256,
        bytes: gz,
    })
}

/// Resolve the data directory matching Node (`KIN_DATA_DIR || <project_root>/src/data`).
pub fn resolve_subscription_data_dir(
    project_root: &Path,
    explicit_data_dir: Option<&Path>,
) -> PathBuf {
    if let Some(d) = explicit_data_dir {
        return d.to_path_buf();
    }
    if let Ok(env_dir) = std::env::var("KIN_DATA_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    project_root.join("src").join("data")
}

/// SHA-256 raw 32-byte digest.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(&Sha256::digest(data));
    out
}

/// Lowercase hex SHA-256 digest.
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// Decode base64url (tolerating optional padding) for JWT payload inspection.
pub fn b64url_decode_lax(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim().trim_end_matches('=');
    URL_SAFE_NO_PAD.decode(trimmed.as_bytes()).ok()
}

/// Generate `n` cryptographically random bytes encoded as lowercase hex.
pub fn random_hex_bytes(n: usize) -> String {
    let mut buf = vec![0u8; n];
    let _ = getrandom::getrandom(&mut buf);
    hex::encode(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;

    // #4773: the offline package used to copy the host's old agy next to a kernel that needs a
    // newer one. Run the generated install.sh end to end against a fake agy (no host fetcher).
    #[test]
    fn offline_install_refuses_an_agy_below_the_payload_minimum() {
        let mut script =
            build_craggemini_install_script("payload-2026.12.20-gemini-0.6.52", "0.6.52");
        // Run the real entry unprivileged: drop the root gate and root ownership, and
        // leave no host fetcher so the script's own min_agy_version check decides.
        for (from, to) in [
            (
                r#"if [[ "${EUID:-$(id -u)}" -ne 0 ]]"#,
                r#"if false && [[ "${EUID:-$(id -u)}" -ne 0 ]]"#,
            ),
            (" -o root -g root ", " "),
            (
                "GEMINI_FETCHER=/usr/local/lib/vm2api-gemini/scripts/fetch-default-gemini.py",
                "GEMINI_FETCHER=/nonexistent/fetch-default-gemini.py",
            ),
        ] {
            assert!(script.contains(from), "generated install.sh lost {from:?}");
            script = script.replace(from, to);
        }
        let dir = std::env::temp_dir().join(format!("vm2-crag-offline-agy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (pkg, bin, install) = (dir.join("pkg"), dir.join("bin"), dir.join("install"));
        let gemini = install.join("share/gemini");
        let current = gemini.join("current");
        for d in [&pkg, &bin, &current] {
            std::fs::create_dir_all(d).unwrap();
        }
        let write_exec = |path: &Path, body: &str| {
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // Exercise the complete platform gate even on ARM64 or macOS test hosts.
        write_exec(
            &bin.join("uname"),
            "#!/bin/sh\ncase $1 in -s) echo Linux ;; -m) echo x86_64 ;; *) exit 1 ;; esac\n",
        );
        // No systemd unit: the script ends with the "installed to $TARGET" branch.
        write_exec(&bin.join("systemctl"), "#!/bin/sh\nexit 1\n");
        write_exec(&pkg.join("install.sh"), &script);
        let mut sha = serde_json::Map::new();
        for name in ["craggemini", "craggemini.payload.enc", "libagy_bridge.so"] {
            std::fs::write(pkg.join(name), format!("new {name}")).unwrap();
            let digest = hex::encode(Sha256::digest(format!("new {name}").as_bytes()));
            sha.insert(name.into(), Value::from(digest));
        }
        std::fs::write(pkg.join("crag-license-public.pem"), "pem").unwrap();
        std::fs::write(
            pkg.join("manifest.json"),
            json!({
                "min_agy_version": "1.6.0",
                "capabilities": ["agy_1_6_0_canonical_gate_v1"],
                "sha256": sha,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(current.join("craggemini"), "old kernel").unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let entries = || {
            let mut names: Vec<String> = std::fs::read_dir(&gemini)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let run = |agy_version: &str| {
            write_exec(
                &current.join("agy"),
                &format!("#!/bin/sh\necho {agy_version}\n"),
            );
            Command::new("bash")
                .arg(pkg.join("install.sh"))
                .arg("--dir")
                .arg(&install)
                .env("PATH", &path)
                .status()
                .unwrap()
                .success()
        };
        for stale in ["1.5.27", "1.6.0-rc.1", "1.6.1"] {
            assert!(
                !run(stale),
                "agy {stale} must not be paired with 1.6.0-only canonical gate payload"
            );
            assert_eq!(entries(), ["current"], "agy {stale}: no swap, no leftovers");
            assert_eq!(
                std::fs::read_to_string(current.join("craggemini")).unwrap(),
                "old kernel"
            );
            assert!(
                std::fs::read_to_string(current.join("agy"))
                    .unwrap()
                    .contains(stale)
            );
        }
        assert!(run("1.6.0"));
        let after = entries();
        assert_eq!(after.len(), 2, "{after:?}");
        assert!(after[1].starts_with("previous."), "{after:?}");
        assert_eq!(
            std::fs::read_to_string(current.join("craggemini")).unwrap(),
            "new craggemini"
        );
        assert!(
            std::fs::read_to_string(current.join("agy"))
                .unwrap()
                .contains("1.6.0")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Regression: Bash IFS whitespace (`\t`) strips leading delimiters when min_agy_version is
    // omitted, shifting max_agy_version into min so 1.6.1 falsely passes and 1.5.27 falsely fails.
    #[test]
    fn offline_install_enforces_ceiling_when_min_agy_version_is_absent() {
        let mut script =
            build_craggemini_install_script("payload-2026.12.30-gemini-0.6.64", "0.6.64");
        for (from, to) in [
            (
                r#"if [[ "${EUID:-$(id -u)}" -ne 0 ]]"#,
                r#"if false && [[ "${EUID:-$(id -u)}" -ne 0 ]]"#,
            ),
            (" -o root -g root ", " "),
            (
                "GEMINI_FETCHER=/usr/local/lib/vm2api-gemini/scripts/fetch-default-gemini.py",
                "GEMINI_FETCHER=/nonexistent/fetch-default-gemini.py",
            ),
        ] {
            assert!(script.contains(from), "generated install.sh lost {from:?}");
            script = script.replace(from, to);
        }
        let dir = std::env::temp_dir().join(format!(
            "vm2-crag-offline-agy-ceiling-only-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let (pkg, bin, install) = (dir.join("pkg"), dir.join("bin"), dir.join("install"));
        let gemini = install.join("share/gemini");
        let current = gemini.join("current");
        for d in [&pkg, &bin, &current] {
            std::fs::create_dir_all(d).unwrap();
        }
        let write_exec = |path: &Path, body: &str| {
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_exec(
            &bin.join("uname"),
            "#!/bin/sh\ncase $1 in -s) echo Linux ;; -m) echo x86_64 ;; *) exit 1 ;; esac\n",
        );
        write_exec(&bin.join("systemctl"), "#!/bin/sh\nexit 1\n");
        write_exec(&pkg.join("install.sh"), &script);
        let mut sha = serde_json::Map::new();
        for name in ["craggemini", "craggemini.payload.enc", "libagy_bridge.so"] {
            std::fs::write(pkg.join(name), format!("new {name}")).unwrap();
            let digest = hex::encode(Sha256::digest(format!("new {name}").as_bytes()));
            sha.insert(name.into(), Value::from(digest));
        }
        std::fs::write(pkg.join("crag-license-public.pem"), "pem").unwrap();
        std::fs::write(
            pkg.join("manifest.json"),
            json!({
                "capabilities": ["agy_1_6_0_canonical_gate_v1"],
                "sha256": sha,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(current.join("craggemini"), "old kernel").unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let entries = || {
            let mut names: Vec<String> = std::fs::read_dir(&gemini)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let run = |agy_version: &str| {
            write_exec(
                &current.join("agy"),
                &format!("#!/bin/sh\necho {agy_version}\n"),
            );
            Command::new("bash")
                .arg(pkg.join("install.sh"))
                .arg("--dir")
                .arg(&install)
                .env("PATH", &path)
                .status()
                .unwrap()
                .success()
        };

        assert!(
            !run("1.6.1"),
            "agy 1.6.1 must be rejected by ceiling even when min_agy_version is omitted"
        );
        assert_eq!(entries(), ["current"], "agy 1.6.1: no swap, no leftovers");
        assert_eq!(
            std::fs::read_to_string(current.join("craggemini")).unwrap(),
            "old kernel"
        );

        assert!(
            run("1.5.27"),
            "agy 1.5.27 must be accepted when only a 1.6.0 ceiling is declared"
        );
        let after = entries();
        assert_eq!(after.len(), 2, "{after:?}");
        assert!(after[1].starts_with("previous."), "{after:?}");
        assert_eq!(
            std::fs::read_to_string(current.join("craggemini")).unwrap(),
            "new craggemini"
        );
        assert!(
            std::fs::read_to_string(current.join("agy"))
                .unwrap()
                .contains("1.5.27")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
