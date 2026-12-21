//! Release-host metadata for the kernel routes (P8): `admin/release-kernel.mjs`
//! `listKernelReleaseVersions` (:331), `kernelReleasePages` (:282), `fetchReleaseJson` (:268),
//! `selectReleaseAsset` (:112) with the per-asset selectors, `isAllowedKernelUrl` (:81),
//! `hasUniqueAssets` / `hasValidGeminiReleaseAssets` (:312-329), `parseCragPayloadTag` (:19),
//! `kernelReleaseHttpStatus` (:56), and the GitHub API headers of `release.mjs:234`.
//!
//! The transport is vm2-crag's [`Fetch`] (redirects refused, as `redirect: 'manual'` + status
//! check); tests point it at a fake release host. Downloads (`openKernelReleaseAsset`,
//! `pullKernelRelease`) stay with the installer that owns the cache.

use crate::fetch::{Fetch, FetchRequest};
use serde_json::{Map, Value, json};
use std::time::Duration;

pub const GITHUB_REPO: &str = "dofastted/vm2api";
pub const KERNEL_RELEASE_ASSET: &str = "kin-kernel";
pub const CLI_NODE_RELEASE_ASSET: &str = "cli-node";
pub const CC_NODE_RELEASE_ASSET: &str = "cc-node";
pub const KERNEL_CRAG_RELEASE_ASSET: &str = "kin-kernel-crag";
pub const NATIVE_ARM64: bool = cfg!(all(target_os = "linux", target_arch = "aarch64"));
pub const CRAG_AMD64_ASSET: &str = "crag-v2-licensed-amd64.tar.gz";
pub const CRAG_ARM64_ASSET: &str = "crag-v2-licensed-arm64.tar.gz";
pub const CRAG_V2_RELEASE_ASSET: &str = if NATIVE_ARM64 {
    CRAG_ARM64_ASSET
} else {
    CRAG_AMD64_ASSET
};

pub fn is_crag_archive(name: &str) -> bool {
    matches!(name, CRAG_AMD64_ASSET | CRAG_ARM64_ASSET)
}
pub const MAX_CRAG_V2_DOWNLOAD_BYTES: f64 = 512.0 * 1024.0 * 1024.0;
pub const MAX_KERNEL_DOWNLOAD_BYTES: f64 = 32.0 * 1024.0 * 1024.0;
pub const MAX_CLI_NODE_DOWNLOAD_BYTES: f64 = 64.0 * 1024.0 * 1024.0;
pub const GEMINI_REQUIRED_ASSETS: [&str; 5] = [
    "craggemini",
    "craggemini.payload.enc",
    "libagy_bridge.so",
    "crag-license-public.pem",
    "manifest.json",
];
const PAGE_SIZE: usize = 30;
const VERSION_LIST_MAX_PAGES: usize = 3;
const META_TIMEOUT: Duration = Duration::from_millis(8000);

/// `kernelReleaseHttpStatus(code)`.
pub fn kernel_release_http_status(code: &str) -> u16 {
    if code == "github_http_404" {
        return 404;
    }
    const FIXED: [&str; 13] = [
        "kernel_tag_invalid",
        "kernel_asset_missing",
        "cli_node_asset_missing",
        "cc_node_asset_missing",
        "kernel_asset_url",
        "cli_node_asset_url",
        "cc_node_asset_url",
        "kernel_too_large",
        "cli_node_too_large",
        "cc_node_too_large",
        "kernel_redirect_blocked",
        "kernel_too_small",
        "kernel_empty",
    ];
    if FIXED.contains(&code)
        || code.starts_with("kernel_not_")
        || code.starts_with("cli_node_")
        || code.starts_with("cc_node_")
        || code.starts_with("crag_")
    {
        return 400;
    }
    502
}

/// `parseCragPayloadTag(tag)` → (base version, legacy).
pub fn parse_crag_payload_tag(tag: &str) -> Option<(String, bool)> {
    let t = crate::host_id::js_trim(tag);
    if !crate::kernel_catalog::is_crag_payload_tag(t) {
        return None;
    }
    let v = &t[t.find("-crag-")? + 6..];
    let legacy = v.ends_with("-legacy");
    Some((v.trim_end_matches("-legacy").to_string(), legacy))
}

/// `parseReleaseTag(v).tag` (`normalizeTag`): `vX.Y.Z` or `''`.
pub fn normalize_tag(v: &str) -> String {
    let s = crate::host_id::js_trim(v);
    let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
    let (ver, arch) = match s.split_once('-') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    let parts: Vec<&str> = ver.split('.').collect();
    let ok = parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let arch_ok = arch.is_none_or(|a| {
        matches!(
            a.to_ascii_lowercase().as_str(),
            "amd64" | "x86_64" | "arm64" | "aarch64"
        )
    });
    if ok && arch_ok {
        format!("v{ver}")
    } else {
        String::new()
    }
}

fn host_path(raw: &str) -> Option<url::Url> {
    url::Url::parse(raw).ok()
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn release_version_segment(s: &str) -> bool {
    s.strip_prefix('v').is_some_and(|r| {
        let p: Vec<&str> = r.split('.').collect();
        p.len() == 3 && p.iter().all(|x| digits(x))
    })
}

/// `isAllowedKernelUrl(raw, { redirect, crag })`.
pub fn is_allowed_kernel_url(raw: &str, redirect: bool, crag: bool) -> bool {
    let Some(u) = host_path(raw) else {
        return false;
    };
    if u.scheme() != "https"
        || !u.username().is_empty()
        || u.password().is_some()
        || u.port().is_some()
    {
        return false;
    }
    let host = u.host_str().unwrap_or("");
    let path = u.path();
    if host == "api.github.com" {
        let Some(rest) = path.strip_prefix(&format!("/repos/{GITHUB_REPO}/releases/")) else {
            return false;
        };
        return rest == "latest"
            || rest
                .strip_prefix("tags/")
                .is_some_and(release_version_segment)
            || rest.strip_prefix("assets/").is_some_and(digits);
    }
    if host == "github.com" {
        let Some(rest) = path.strip_prefix(&format!("/{GITHUB_REPO}/releases/download/")) else {
            return false;
        };
        let Some((tag, name)) = rest.split_once('/') else {
            return false;
        };
        if crag && crate::kernel_catalog::is_crag_payload_tag(tag) && is_crag_archive(name) {
            return true;
        }
        return release_version_segment(tag)
            && [
                KERNEL_RELEASE_ASSET,
                CLI_NODE_RELEASE_ASSET,
                CC_NODE_RELEASE_ASSET,
                KERNEL_CRAG_RELEASE_ASSET,
                CRAG_AMD64_ASSET,
                CRAG_ARM64_ASSET,
            ]
            .contains(&name);
    }
    redirect
        && (host == "release-assets.githubusercontent.com"
            || host == "objects.githubusercontent.com")
}

fn num(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let t = crate::host_id::js_trim(s);
            if t.is_empty() {
                0.0
            } else {
                t.parse().unwrap_or(f64::NAN)
            }
        }
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        _ => f64::NAN,
    }
}

/// `selectReleaseAsset` result: `Ok((tag, asset name, size, url))` / `Err((code, error))`.
pub type AssetSelection = Result<(String, String, f64, String), (String, String)>;

/// `selectReleaseAsset(payload, spec)`.
pub fn select_release_asset(
    payload: &Value,
    name: &str,
    max_bytes: f64,
    missing: &str,
    too_large: &str,
) -> AssetSelection {
    let raw_tag = payload
        .get("tag_name")
        .filter(|v| crate::js::truthy(Some(v)))
        .or_else(|| payload.get("tag"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let tag = normalize_tag(raw_tag);
    if tag.is_empty() {
        return Err((
            "github_empty".into(),
            "GitHub Release 没有可用版本号".into(),
        ));
    }
    let assets = payload
        .get("assets")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(asset) = assets
        .iter()
        .find(|a| a.get("name").and_then(Value::as_str) == Some(name))
    else {
        if name == CRAG_ARM64_ASSET {
            return Err((
                missing.into(),
                format!("所选版本缺少 {name}，请选择提供 Linux ARM64 原生包的 CRAG 版本"),
            ));
        }
        return Err((missing.into(), format!("GitHub Release 里没有 {name}")));
    };
    let size = num(asset.get("size"));
    if size.is_finite() && size > max_bytes {
        return Err((
            too_large.into(),
            format!("{name} 超过 {}MB", (max_bytes / (1024.0 * 1024.0)).round()),
        ));
    }
    let api = asset.get("url").and_then(Value::as_str).unwrap_or("");
    let browser = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let crag = is_crag_archive(name);
    let payload_tag = payload
        .get("payload_tag")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected = if crag && crate::kernel_catalog::is_crag_payload_tag(payload_tag) {
        format!("https://github.com/{GITHUB_REPO}/releases/download/{payload_tag}/{name}")
    } else {
        String::new()
    };
    let candidates = if crag { [browser, api] } else { [api, browser] };
    let url = if !expected.is_empty() && !browser.is_empty() {
        (browser == expected).then(|| browser.to_string())
    } else {
        candidates
            .iter()
            .find(|c| is_allowed_kernel_url(c, false, crag))
            .map(|c| c.to_string())
    };
    let Some(url) = url else {
        let code = match name {
            CLI_NODE_RELEASE_ASSET => "cli_node_asset_url",
            CC_NODE_RELEASE_ASSET => "cc_node_asset_url",
            _ => "kernel_asset_url",
        };
        return Err((code.into(), format!("{name} 下载地址不是 GitHub Release")));
    };
    Ok((
        tag,
        name.to_string(),
        if size.is_finite() && size > 0.0 {
            size
        } else {
            0.0
        },
        url,
    ))
}

fn has_unique(row: &Value, specs: &[AssetSelection]) -> bool {
    let assets = row.get("assets").and_then(Value::as_array);
    specs.iter().all(|s| match s {
        Ok((_, name, _, _)) => assets.is_some_and(|a| {
            a.iter()
                .filter(|x| x.get("name").and_then(Value::as_str) == Some(name.as_str()))
                .count()
                == 1
        }),
        Err(_) => false,
    })
}

fn valid_gemini_assets(row: &Value, tag: &str) -> bool {
    let assets = row
        .get("assets")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    GEMINI_REQUIRED_ASSETS.iter().all(|name| {
        let m: Vec<&Value> = assets
            .iter()
            .filter(|a| a.get("name").and_then(Value::as_str) == Some(*name))
            .collect();
        if m.len() != 1 {
            return false;
        }
        let size = num(m[0].get("size"));
        if size.is_finite() && size > MAX_CRAG_V2_DOWNLOAD_BYTES {
            return false;
        }
        let expected = format!("https://github.com/{GITHUB_REPO}/releases/download/{tag}/{name}");
        let browser = m[0]
            .get("browser_download_url")
            .and_then(Value::as_str)
            .unwrap_or("");
        let api = m[0].get("url").and_then(Value::as_str).unwrap_or("");
        if !browser.is_empty() {
            browser == expected
        } else {
            is_allowed_kernel_url(api, false, false)
        }
    })
}

fn is_release_tag(v: &str) -> bool {
    crate::kernel_catalog::is_release_tag(v)
}

/// `githubApiHeaders(accept)` (token from `GITHUB_TOKEN` / `VM2API_GITHUB_TOKEN`).
pub fn github_api_headers(accept: &str, token: Option<&str>) -> Vec<(String, String)> {
    let mut h = vec![
        ("Accept".to_string(), accept.to_string()),
        ("User-Agent".into(), "vm2api-release-check".into()),
        ("X-GitHub-Api-Version".into(), "2022-11-28".into()),
    ];
    if let Some(t) = token.filter(|t| !t.is_empty()) {
        h.push(("Authorization".into(), format!("Bearer {t}")));
    }
    h
}

/// The release host (`api.github.com` in production, a fake in tests).
pub struct ReleaseHost<'a> {
    pub fetch: &'a dyn Fetch,
    /// `https://api.github.com` (tests: the fake's origin).
    pub api_origin: String,
    pub token: Option<String>,
}

impl ReleaseHost<'_> {
    /// `fetchReleaseJson(url, fetchImpl, maxBytes)`.
    async fn release_json(&self, url: &str, max: usize) -> Result<Value, String> {
        let res = self
            .fetch
            .fetch(FetchRequest {
                method: "GET".into(),
                url: url.into(),
                headers: github_api_headers("application/vnd.github+json", self.token.as_deref()),
                body: None,
                cache_no_store: false,
                timeout: META_TIMEOUT,
                max_body: max + 1,
            })
            .await
            .map_err(|_| "github_unreachable".to_string())?;
        if res.status != 200 {
            return Err(format!("github_http_{}", res.status));
        }
        if res.body.len() > max {
            return Err("kernel_too_large".into());
        }
        std::str::from_utf8(&res.body)
            .ok()
            .and_then(crate::js::parse)
            .ok_or_else(|| "github_bad_json".to_string())
    }

    /// `listKernelReleaseVersions({ includeLegacy })` → `{ 'cli-node', crag, craggemini }`.
    pub async fn list_versions(&self, include_legacy: bool) -> Result<Value, String> {
        let mut cli: Vec<String> = Vec::new();
        let mut crag: Vec<String> = Vec::new();
        let mut gem: Vec<String> = Vec::new();
        let push = |v: &mut Vec<String>, s: &str| {
            if !v.iter().any(|x| x == s) {
                v.push(s.to_string());
            }
        };
        for page in 1..=VERSION_LIST_MAX_PAGES {
            let url = format!(
                "{}/repos/{GITHUB_REPO}/releases?per_page={PAGE_SIZE}&page={page}",
                self.api_origin
            );
            let rows = self.release_json(&url, 4 * 1024 * 1024).await?;
            let Some(rows) = rows.as_array() else {
                return Err("github_bad_json".into());
            };
            for row in rows {
                if row.get("draft") != Some(&Value::Bool(false))
                    || !row.get("assets").is_some_and(Value::is_array)
                {
                    continue;
                }
                let tag = row.get("tag_name").and_then(Value::as_str).unwrap_or("");
                if let Some((base, legacy)) = parse_crag_payload_tag(tag) {
                    if legacy && !include_legacy {
                        continue;
                    }
                    let mut rel: Map<String, Value> = row.as_object().cloned().unwrap_or_default();
                    rel.insert("tag_name".into(), json!(format!("v{base}")));
                    rel.insert("payload_tag".into(), json!(tag));
                    let rel = Value::Object(rel);
                    let spec = select_release_asset(
                        &rel,
                        crate::artifacts::crag_asset(),
                        MAX_CRAG_V2_DOWNLOAD_BYTES,
                        "crag_v2_asset_missing",
                        "crag_v2_too_large",
                    );
                    if has_unique(&rel, &[spec]) {
                        push(&mut crag, tag);
                    }
                } else if !crate::kernel_catalog::gemini_payload_version(tag).is_empty() {
                    if valid_gemini_assets(row, tag) {
                        push(&mut gem, tag);
                    }
                } else if row.get("prerelease") == Some(&Value::Bool(false)) && is_release_tag(tag)
                {
                    let k = select_release_asset(
                        row,
                        KERNEL_RELEASE_ASSET,
                        MAX_KERNEL_DOWNLOAD_BYTES,
                        "kernel_asset_missing",
                        "kernel_too_large",
                    );
                    let c = select_release_asset(
                        row,
                        CLI_NODE_RELEASE_ASSET,
                        MAX_CLI_NODE_DOWNLOAD_BYTES,
                        "cli_node_asset_missing",
                        "cli_node_too_large",
                    );
                    if has_unique(row, &[k, c]) {
                        push(&mut cli, tag);
                    }
                }
            }
            if rows.len() < PAGE_SIZE {
                break;
            }
        }
        Ok(json!({ "cli-node": cli, "crag": crag, "craggemini": gem }))
    }
}
