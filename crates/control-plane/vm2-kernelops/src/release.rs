//! Kernel release downloads (admin/release-kernel.mjs, admin/kernel-catalog.mjs):
//! `openKernelReleaseAsset` (:232, GitHub-only redirects, ≤3 hops), `readCappedBody` (:195),
//! `fetchReleaseJson` (:274), `kernelReleasePages` (:289), `fetchCragPayloadRelease` (:359),
//! `fetchKernelReleaseMetadata` (:378), `downloadReleaseKernel` (:411), and the cache writer
//! `pullKernelRelease` (kernel-catalog.mjs:1246) with `PackageTar` (:790), `limitBytes` (:741),
//! `downloadFile` (:764), `makeReadonly` / `removeStaged` (:965-983), the cache index
//! (`cachedReleases` / `writeReleaseIndex` / `prunePackages` :985-1100), `pinnedAuthority`
//! (:1189), `pullFailureMessage` (:50) and the cache lock (:533-551).
//!
//! Transport: vm2-crag's [`Fetch`] (production: the undici-compatible client; tests: a fake
//! release host). Redirects are followed here, as `redirect: 'manual'` in Node.

use crate::install::InstallRegistry;
use crate::wrap::inspect_linux_amd64_elf;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use vm2_crag::fetch::{Fetch, FetchError, FetchRequest, FetchResponse};
use vm2_crag::release_kernel::{
    CC_NODE_RELEASE_ASSET, CLI_NODE_RELEASE_ASSET, CRAG_AMD64_ASSET, CRAG_ARM64_ASSET,
    CRAG_V2_RELEASE_ASSET, GITHUB_REPO, KERNEL_CRAG_RELEASE_ASSET, KERNEL_RELEASE_ASSET,
    MAX_CLI_NODE_DOWNLOAD_BYTES, MAX_CRAG_V2_DOWNLOAD_BYTES, MAX_KERNEL_DOWNLOAD_BYTES,
    github_api_headers, is_allowed_kernel_url, is_crag_archive, normalize_tag,
    parse_crag_payload_tag, select_release_asset,
};

const META_TIMEOUT: Duration = Duration::from_millis(8000);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_millis(60_000);
const CRAG_DOWNLOAD_TIMEOUT: Duration = Duration::from_millis(10 * 60_000);
const MAX_REDIRECTS: usize = 3;
const CRAG_RELEASES_PAGE_SIZE: usize = 30;
const CRAG_RELEASES_MAX_PAGES: usize = 10;
const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;
const MAX_EXPANDED: u64 = 768 * 1024 * 1024;
const MAX_MEMBERS: usize = 64;
const MAX_CACHED_RELEASES: usize = 6;

/// A coded failure (`coded(code, message)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coded {
    pub code: String,
    pub message: String,
}

fn coded(code: &str, message: impl Into<String>) -> Coded {
    Coded {
        code: code.into(),
        message: message.into(),
    }
}

type R<T> = Result<T, Coded>;

/// Where the release host lives (`https://api.github.com` / `https://github.com` in production;
/// tests point both at a fake and rewrite asset URLs).
#[derive(Clone)]
pub struct ReleaseSource {
    pub fetch: Arc<dyn Fetch>,
    /// `https://api.github.com`.
    pub api_origin: String,
    /// `GITHUB_TOKEN` / `VM2API_GITHUB_TOKEN`.
    pub token: Option<String>,
    /// Map a vetted public URL to the URL actually requested (identity in production).
    pub transport_url: Arc<dyn Fn(&str) -> String + Send + Sync>,
}

impl ReleaseSource {
    pub fn github(fetch: Arc<dyn Fetch>, token: Option<String>) -> Self {
        Self {
            fetch,
            api_origin: "https://api.github.com".into(),
            token,
            transport_url: Arc::new(|u| u.to_string()),
        }
    }

    fn releases_url(&self) -> String {
        format!("https://api.github.com/repos/{GITHUB_REPO}/releases")
    }

    async fn get(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
        timeout: Duration,
        max: usize,
    ) -> Result<FetchResponse, FetchError> {
        self.fetch
            .fetch(FetchRequest {
                method: "GET".into(),
                url: (self.transport_url)(url),
                headers,
                body: None,
                cache_no_store: false,
                timeout,
                max_body: max,
            })
            .await
    }

    /// `fetchReleaseJson(url, fetchImpl, maxBytes)`.
    async fn release_json(&self, url: &str, max: usize) -> R<Value> {
        let res = self
            .get(
                url,
                github_api_headers("application/vnd.github+json", self.token.as_deref()),
                META_TIMEOUT,
                max + 1,
            )
            .await
            .map_err(|e| fetch_failure(&e))?;
        if res.status != 200 {
            return Err(coded(
                &format!("github_http_{}", res.status),
                format!("GitHub Release 查询失败 ({})", res.status),
            ));
        }
        let declared = res
            .header("content-length")
            .and_then(|v| v.trim().parse::<f64>().ok());
        if declared.is_some_and(|d| d > max as f64) || res.body.len() > max {
            return Err(coded(
                "kernel_too_large",
                format!("metadata 超过 {}MB", (max as f64 / 1048576.0).round()),
            ));
        }
        std::str::from_utf8(&res.body)
            .ok()
            .and_then(vm2_crag::js::parse)
            .ok_or_else(|| coded("github_bad_json", "GitHub Release 响应不是 JSON"))
    }

    /// `openKernelReleaseAsset(startUrl, fetchImpl, label)` + `readCappedBody(res, max, label)`.
    pub async fn fetch_asset(&self, start: &str, label: &str, max: u64) -> R<Vec<u8>> {
        let crag = is_crag_archive(label);
        let public = vec![
            ("Accept".to_string(), "application/octet-stream".to_string()),
            ("User-Agent".to_string(), "vm2api-release-check".to_string()),
        ];
        let mut headers = public.clone();
        let mut current = start.to_string();
        for hop in 0..=MAX_REDIRECTS {
            if !is_allowed_kernel_url(&current, hop > 0, crag) {
                return Err(coded(
                    "kernel_redirect_blocked",
                    "GitHub 跳转到了不允许的地址",
                ));
            }
            if hop == 0
                && url::Url::parse(&current).is_ok_and(|u| u.host_str() == Some("api.github.com"))
            {
                headers = github_api_headers("application/octet-stream", self.token.as_deref());
            }
            let timeout = if crag {
                CRAG_DOWNLOAD_TIMEOUT
            } else {
                DOWNLOAD_TIMEOUT
            };
            let res = self
                .get(&current, headers.clone(), timeout, max as usize + 1)
                .await;
            let res = match res {
                Err(FetchError::Redirect(_, loc)) => {
                    let Some(loc) = loc.filter(|l| !l.is_empty()) else {
                        return Err(coded("kernel_download_failed", "GitHub 下载缺少跳转地址"));
                    };
                    let base = url::Url::parse(&current).map_err(|_| {
                        coded("kernel_redirect_blocked", "GitHub 跳转到了不允许的地址")
                    })?;
                    current = base
                        .join(&loc)
                        .map_err(|_| {
                            coded("kernel_redirect_blocked", "GitHub 跳转到了不允许的地址")
                        })?
                        .to_string();
                    headers = public.clone();
                    continue;
                }
                Err(FetchError::TooLarge) => return Err(too_large(label, max)),
                Err(e) => return Err(fetch_failure(&e)),
                Ok(r) => r,
            };
            if !(200..300).contains(&res.status) {
                let code = match label {
                    CLI_NODE_RELEASE_ASSET => "cli_node_download_failed",
                    CC_NODE_RELEASE_ASSET => "cc_node_download_failed",
                    KERNEL_CRAG_RELEASE_ASSET => "crag_download_failed",
                    _ => "kernel_download_failed",
                };
                return Err(coded(
                    code,
                    format!("GitHub {label} 下载失败 ({})", res.status),
                ));
            }
            let declared = res
                .header("content-length")
                .and_then(|v| v.trim().parse::<f64>().ok());
            if declared.is_some_and(|d| d > max as f64) || res.body.len() as u64 > max {
                return Err(too_large(label, max));
            }
            return Ok(res.body);
        }
        Err(coded("kernel_redirect_blocked", "GitHub 下载跳转过多"))
    }

    /// `fetchCragPayloadRelease(version, fetchImpl, { legacy })`.
    async fn crag_payload_release(&self, version: &str, legacy: bool, asset: &str) -> R<Value> {
        let mut incomplete: Option<Value> = None;
        for page in 1..=CRAG_RELEASES_MAX_PAGES {
            let url = format!(
                "{}?per_page={CRAG_RELEASES_PAGE_SIZE}&page={page}",
                self.releases_url()
            );
            let rows = self.release_json(&url, 4 * 1024 * 1024).await?;
            let Some(rows) = rows.as_array() else {
                return Err(coded("github_bad_json", "GitHub Release 列表格式无效"));
            };
            for row in rows {
                let tag_name = row.get("tag_name").and_then(Value::as_str).unwrap_or("");
                let Some((base, is_legacy)) = parse_crag_payload_tag(tag_name) else {
                    continue;
                };
                if is_legacy != legacy || row.get("draft") != Some(&Value::Bool(false)) {
                    continue;
                }
                let tag = format!("v{base}");
                if !version.is_empty() && version != tag {
                    continue;
                }
                let mut rel = row.as_object().cloned().unwrap_or_default();
                rel.insert("tag_name".into(), json!(tag));
                rel.insert("payload_tag".into(), json!(tag_name));
                let rel = Value::Object(rel);
                if unique_crag_asset(&rel, asset) {
                    return Ok(rel);
                }
                if incomplete.is_none() {
                    incomplete = Some(rel);
                }
            }
            if rows.len() < CRAG_RELEASES_PAGE_SIZE {
                break;
            }
        }
        if let Some(i) = incomplete {
            return Ok(i);
        }
        let suffix = if legacy { "-legacy" } else { "" };
        let v = if version.is_empty() {
            suffix.to_string()
        } else {
            format!(" ({version}{suffix})")
        };
        Err(coded(
            "github_http_404",
            format!("vm2api 没有发布对应的 CRAG 载荷{v}"),
        ))
    }

    /// `fetchKernelReleaseMetadata({ tag, kernel, cragReleaseTag })`.
    pub async fn metadata(&self, tag: &str, kernel: &str, crag_release_tag: &str) -> R<Value> {
        self.metadata_for_asset(
            tag,
            kernel,
            crag_release_tag,
            vm2_crag::artifacts::crag_asset(),
        )
        .await
    }

    async fn metadata_for_asset(
        &self,
        tag: &str,
        kernel: &str,
        crag_release_tag: &str,
        asset: &str,
    ) -> R<Value> {
        let requested = vm2_crag::host_id::js_trim(tag).to_string();
        let configured = if kernel == "crag" {
            vm2_crag::host_id::js_trim(crag_release_tag).to_string()
        } else {
            String::new()
        };
        let trimmed = if requested.is_empty() {
            configured
        } else {
            requested
        };
        let releases = self.releases_url();
        if kernel == "crag" && vm2_crag::kernel_catalog::is_crag_payload_tag(&trimmed) {
            let row = self
                .release_json(&format!("{releases}/tags/{trimmed}"), 4 * 1024 * 1024)
                .await?;
            let parsed = parse_crag_payload_tag(&trimmed);
            if row.get("tag_name").and_then(Value::as_str) != Some(trimmed.as_str())
                || row.get("draft") != Some(&Value::Bool(false))
                || parsed.is_none()
            {
                return Err(coded(
                    "github_http_404",
                    format!("vm2api 没有发布对应的 CRAG 载荷 ({trimmed})"),
                ));
            }
            let (base, _) = parsed.unwrap_or_default();
            let mut o = row.as_object().cloned().unwrap_or_default();
            o.insert("tag_name".into(), json!(format!("v{base}")));
            o.insert("payload_tag".into(), json!(trimmed));
            return Ok(Value::Object(o));
        }
        if kernel == "crag" {
            if let Some(v) = legacy_version(&trimmed) {
                return self
                    .crag_payload_release(&format!("v{v}"), true, asset)
                    .await;
            }
        }
        let normalized = if trimmed.is_empty() {
            String::new()
        } else {
            normalize_tag(&trimmed)
        };
        if !trimmed.is_empty()
            && (normalized.is_empty() || !vm2_crag::kernel_catalog::is_release_tag(&normalized))
        {
            return Err(coded(
                "kernel_tag_invalid",
                if kernel == "crag" {
                    "请选择有效的 CRAG 版本或完整载荷标签"
                } else {
                    "Release tag 必须是 vX.Y.Z"
                },
            ));
        }
        if kernel == "crag" {
            return self.crag_payload_release(&normalized, false, asset).await;
        }
        let url = if normalized.is_empty() {
            format!("{releases}/latest")
        } else {
            format!("{releases}/tags/{normalized}")
        };
        let payload = self.release_json(&url, 1024 * 1024).await?;
        let t = payload
            .get("tag_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !vm2_crag::kernel_catalog::is_release_tag(t)
            || (!normalized.is_empty() && t != normalized)
        {
            return Err(coded("kernel_tag_invalid", "GitHub Release 版本号不匹配"));
        }
        Ok(payload)
    }

    /// `downloadReleaseKernel({ tag })` → Node's result object; the bytes are returned beside it.
    pub async fn download_release_kernel(&self, tag: &str) -> (Value, Option<Downloaded>) {
        let trimmed = vm2_crag::host_id::js_trim(tag).to_string();
        let releases = self.releases_url();
        let mut meta_url = format!("{releases}/latest");
        if !trimmed.is_empty() {
            let n = normalize_tag(&trimmed);
            if n.is_empty() || !vm2_crag::kernel_catalog::is_release_tag(&n) {
                return (
                    json!({ "ok": false, "code": "kernel_tag_invalid", "error": "Release tag 必须是 vX.Y.Z" }),
                    None,
                );
            }
            meta_url = format!("{releases}/tags/{n}");
        }
        let res = self
            .get(
                &meta_url,
                github_api_headers("application/vnd.github+json", self.token.as_deref()),
                META_TIMEOUT,
                64 * 1024 * 1024,
            )
            .await;
        let payload = match res {
            Err(e) => {
                let msg: String = e.to_string().chars().take(200).collect();
                return (
                    json!({ "ok": false, "code": "github_unreachable", "error": msg }),
                    None,
                );
            }
            Ok(r) if r.status != 200 => {
                return (
                    json!({ "ok": false, "code": format!("github_http_{}", r.status), "error": format!("GitHub Release 查询失败 ({})", r.status) }),
                    None,
                );
            }
            Ok(r) => match std::str::from_utf8(&r.body)
                .ok()
                .and_then(vm2_crag::js::parse)
            {
                Some(p) => p,
                None => {
                    return (
                        json!({ "ok": false, "code": "github_bad_json", "error": "GitHub Release 响应不是 JSON" }),
                        None,
                    );
                }
            },
        };
        let sel = |name: &str, max: f64, missing: &str, big: &str| {
            select_release_asset(&payload, name, max, missing, big)
        };
        let kernel = sel(
            KERNEL_RELEASE_ASSET,
            MAX_KERNEL_DOWNLOAD_BYTES,
            "kernel_asset_missing",
            "kernel_too_large",
        );
        let cli = sel(
            CLI_NODE_RELEASE_ASSET,
            MAX_CLI_NODE_DOWNLOAD_BYTES,
            "cli_node_asset_missing",
            "cli_node_too_large",
        );
        let cc = sel(
            CC_NODE_RELEASE_ASSET,
            MAX_CLI_NODE_DOWNLOAD_BYTES,
            "cc_node_asset_missing",
            "cc_node_too_large",
        );
        let crag = sel(
            KERNEL_CRAG_RELEASE_ASSET,
            MAX_KERNEL_DOWNLOAD_BYTES,
            "crag_asset_missing",
            "crag_too_large",
        );
        let fail =
            |(code, error): (String, String)| json!({ "ok": false, "code": code, "error": error });
        let (ktag, _, _, kurl) = match kernel {
            Ok(k) => k,
            Err(e) => return (fail(e), None),
        };
        let (_, cli_asset, _, cli_url) = match cli {
            Ok(c) => c,
            Err(e) => return (fail(e), None),
        };
        let cc = match cc {
            Ok(c) => Some(c),
            Err((code, _)) if code == "cc_node_asset_missing" => None,
            Err(e) => return (fail(e), None),
        };
        let crag = match crag {
            Ok(c) => Some(c),
            Err((code, _)) if code == "crag_asset_missing" => None,
            Err(e) => return (fail(e), None),
        };
        let dl = |e: Coded| {
            let msg: String = e.message.chars().take(200).collect();
            json!({ "ok": false, "code": e.code, "error": msg })
        };
        let kernel_bytes = match self
            .fetch_asset(
                &kurl,
                KERNEL_RELEASE_ASSET,
                MAX_KERNEL_DOWNLOAD_BYTES as u64,
            )
            .await
        {
            Ok(b) => b,
            Err(e) => return (dl(e), None),
        };
        let cli_bytes = match self
            .fetch_asset(
                &cli_url,
                CLI_NODE_RELEASE_ASSET,
                MAX_CLI_NODE_DOWNLOAD_BYTES as u64,
            )
            .await
        {
            Ok(b) => b,
            Err(e) => return (dl(e), None),
        };
        let mut cc_bytes = None;
        if let Some((_, _, _, u)) = &cc {
            match self
                .fetch_asset(u, CC_NODE_RELEASE_ASSET, MAX_CLI_NODE_DOWNLOAD_BYTES as u64)
                .await
            {
                Ok(b) => cc_bytes = Some(b),
                Err(e) => return (dl(e), None),
            }
        }
        let mut crag_bytes = None;
        if let Some((_, _, _, u)) = &crag {
            match self
                .fetch_asset(
                    u,
                    KERNEL_CRAG_RELEASE_ASSET,
                    MAX_KERNEL_DOWNLOAD_BYTES as u64,
                )
                .await
            {
                Ok(b) => crag_bytes = Some(b),
                Err(e) => return (dl(e), None),
            }
        }
        let kc = inspect_linux_amd64_elf(&kernel_bytes);
        if kc["ok"] != Value::Bool(true) {
            return (kc, None);
        }
        let cc_check = inspect_linux_amd64_elf(&cli_bytes);
        if cc_check["ok"] != Value::Bool(true) {
            return (
                json!({ "ok": false, "code": "cli_node_not_elf", "error": cc_check["error"] }),
                None,
            );
        }
        if let Some(b) = &crag_bytes {
            let c = inspect_linux_amd64_elf(b);
            if c["ok"] != Value::Bool(true) {
                return (
                    json!({ "ok": false, "code": c["code"], "error": c["error"] }),
                    None,
                );
            }
        }
        if let Some(b) = &cc_bytes {
            let c = inspect_linux_amd64_elf(b);
            if c["ok"] != Value::Bool(true) {
                return (
                    json!({ "ok": false, "code": "cc_node_not_elf", "error": c["error"] }),
                    None,
                );
            }
        }
        let version = ktag.trim_start_matches('v').to_string();
        let summary = json!({
            "ok": true,
            "tag": ktag,
            "version": version,
            "asset": KERNEL_RELEASE_ASSET,
            "size": kernel_bytes.len(),
            "cliNode": { "asset": cli_asset, "size": cli_bytes.len() },
            "ccNode": cc_bytes.as_ref().map(|b| json!({ "asset": CC_NODE_RELEASE_ASSET, "size": b.len() })),
            "crag": crag_bytes.as_ref().map(|b| json!({ "asset": KERNEL_CRAG_RELEASE_ASSET, "size": b.len() })),
        });
        (
            summary,
            Some(Downloaded {
                tag: ktag,
                kernel: kernel_bytes,
                cli_node: cli_bytes,
                cc_node: cc_bytes,
                crag: crag_bytes,
            }),
        )
    }
}

/// The bytes of a `downloadReleaseKernel` success.
#[derive(Clone, Debug)]
pub struct Downloaded {
    pub tag: String,
    pub kernel: Vec<u8>,
    pub cli_node: Vec<u8>,
    pub cc_node: Option<Vec<u8>>,
    pub crag: Option<Vec<u8>>,
}

fn too_large(label: &str, max: u64) -> Coded {
    let code = match label {
        CLI_NODE_RELEASE_ASSET => "cli_node_too_large",
        CC_NODE_RELEASE_ASSET => "cc_node_too_large",
        KERNEL_CRAG_RELEASE_ASSET => "crag_too_large",
        _ => "kernel_too_large",
    };
    coded(
        code,
        format!("{label} 超过 {}MB", (max as f64 / 1048576.0).round()),
    )
}

/// Node maps a thrown fetch error to its `code` or `github_unreachable`; timeouts are
/// `TimeoutError` (`kernel_pull_timeout` at the pull boundary).
fn fetch_failure(e: &FetchError) -> Coded {
    match e {
        FetchError::Timeout => coded("__timeout", "The operation was aborted due to timeout"),
        FetchError::TooLarge => coded("kernel_too_large", "内核下载大小超限"),
        other => coded("github_unreachable", other.to_string()),
    }
}

fn legacy_version(t: &str) -> Option<String> {
    let s = t.strip_prefix('v').unwrap_or(t);
    let v = s.strip_suffix("-legacy")?;
    let parts: Vec<&str> = v.split('.').collect();
    (parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())))
    .then(|| v.to_string())
}

fn unique_crag_asset(rel: &Value, asset: &str) -> bool {
    let spec = select_release_asset(
        rel,
        asset,
        MAX_CRAG_V2_DOWNLOAD_BYTES,
        "crag_v2_asset_missing",
        "crag_v2_too_large",
    );
    let Ok((_, name, _, _)) = spec else {
        return false;
    };
    rel.get("assets")
        .and_then(Value::as_array)
        .is_some_and(|a| {
            a.iter()
                .filter(|x| x.get("name").and_then(Value::as_str) == Some(name.as_str()))
                .count()
                == 1
        })
}

// ---------------------------------------------------------------------------- CRAG tar

const CRAG_TAR_BASE_FILES: [&str; 8] = [
    "manifest.json",
    "crag-v2",
    "crag-v2.payload.enc",
    "crag-license-public.pem",
    "kernel.json.example",
    "unpack-note.md",
    "LICENSES.txt",
    "LICENSE.txt",
];
const CRAG_TAR_CLAUDE_FILES: [&str; 3] = ["claude", "LICENSE.md", "THIRD_PARTY_NOTICES.txt"];

/// `CRAG_CLAUDE_DIR_RE`: `^claude-code-(\d+\.\d+\.\d+(?:-[A-Za-z0-9.]+)?)$`.
fn claude_dir(name: &str) -> bool {
    let Some(v) = name.strip_prefix("claude-code-") else {
        return false;
    };
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && pre.is_none_or(|p| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
        })
}

fn tar_invalid(message: &str) -> Coded {
    coded("crag_v2_archive_invalid", message)
}

/// `PackageTar`: the bounded ustar reader (no links, extensions, devices, duplicates, unknown
/// members, setuid bits; ≤64 members, ≤768 MiB expanded).
pub fn extract_crag_tar(tar: &[u8], root: &Path) -> R<()> {
    extract_crag_tar_for_asset(tar, root, CRAG_V2_RELEASE_ASSET)
}

fn extract_crag_tar_for_asset(tar: &[u8], root: &Path, asset: &str) -> R<()> {
    let mut off = 0usize;
    let mut zeros = 0usize;
    let mut names: Vec<String> = Vec::new();
    let mut total: u64 = 0;
    let mut layout: Option<&'static str> = None;
    let mut claude: Option<String> = None;
    let number = |h: &[u8], start: usize, len: usize| -> R<u64> {
        let raw = String::from_utf8_lossy(&h[start..start + len]).to_string();
        let raw = raw.split('\0').next().unwrap_or("").trim().to_string();
        if raw.is_empty() || !raw.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
            return Err(tar_invalid("CRAG tar 数值无效"));
        }
        let v = u64::from_str_radix(&raw, 8).map_err(|_| tar_invalid("CRAG tar 数值超限"))?;
        if v > (1u64 << 53) - 1 {
            return Err(tar_invalid("CRAG tar 数值超限"));
        }
        Ok(v)
    };
    let field = |h: &[u8], start: usize, len: usize| -> String {
        let s = String::from_utf8_lossy(&h[start..start + len]).to_string();
        s.split('\0').next().unwrap_or("").to_string()
    };
    loop {
        if off + 512 > tar.len() {
            if off == tar.len() && zeros >= 2 {
                return Ok(());
            }
            return Err(tar_invalid("CRAG tar 下载不完整"));
        }
        let h = &tar[off..off + 512];
        off += 512;
        if h.iter().all(|b| *b == 0) {
            zeros += 1;
            continue;
        }
        if zeros > 0 {
            return Err(tar_invalid("CRAG tar 结束标记无效"));
        }
        let checksum = number(h, 148, 8)?;
        let sum: u64 = h
            .iter()
            .enumerate()
            .map(|(i, b)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    u64::from(*b)
                }
            })
            .sum();
        if sum != checksum {
            return Err(tar_invalid("CRAG tar 校验失败"));
        }
        let magic = field(h, 257, 6);
        if magic != "ustar" && magic != "ustar " && !h[257..263].iter().all(|b| *b == 0) {
            return Err(tar_invalid("CRAG tar 格式无效"));
        }
        let prefix = field(h, 345, 155);
        let mut name = if prefix.is_empty() {
            field(h, 0, 100)
        } else {
            format!("{prefix}/{}", field(h, 0, 100))
        };
        if let Some(r) = name.strip_prefix("./") {
            name = r.to_string();
        }
        let typ = h[156];
        let directory = typ == 53;
        if directory && name.ends_with('/') {
            name.pop();
        }
        if directory && name.is_empty() {
            name = ".".into();
        }
        if (typ != 0 && typ != 48 && !directory) || !field(h, 157, 100).is_empty() {
            return Err(tar_invalid("CRAG tar 不允许链接、扩展或特殊文件"));
        }
        if name != "."
            && (!name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-'))
                || name.is_empty()
                || name.starts_with('/')
                || name
                    .split('/')
                    .any(|p| p.is_empty() || p == "." || p == ".."))
        {
            return Err(tar_invalid("CRAG tar 路径不安全"));
        }
        if name == "." && !directory {
            return Err(tar_invalid("CRAG tar 根路径无效"));
        }
        let wrapper = asset.trim_end_matches(".tar.gz");
        if name != "." {
            let wrapped = name == wrapper || name.starts_with(&format!("{wrapper}/"));
            let l = if wrapped { "wrapped" } else { "bare" };
            if layout.is_some_and(|x| x != l) {
                return Err(tar_invalid("CRAG tar 不能混用不同发行根目录"));
            }
            layout = Some(l);
            if name == wrapper {
                if !directory {
                    return Err(tar_invalid("CRAG 发行根必须是目录"));
                }
                name = ".".into();
            } else if wrapped {
                name = name[wrapper.len() + 1..].to_string();
            }
        }
        let mut allowed = false;
        if directory {
            if name == "." {
                allowed = true;
            } else if claude_dir(&name) {
                if claude.as_ref().is_some_and(|c| *c != name) {
                    return Err(tar_invalid("CRAG tar 不能包含多个官方 Claude 版本目录"));
                }
                claude = Some(name.clone());
                allowed = true;
            }
        } else if CRAG_TAR_BASE_FILES.contains(&name.as_str()) {
            allowed = true;
        } else {
            let parts: Vec<&str> = name.split('/').collect();
            if parts.len() == 2 && claude_dir(parts[0]) && CRAG_TAR_CLAUDE_FILES.contains(&parts[1])
            {
                if claude.as_ref().is_some_and(|c| c != parts[0]) {
                    return Err(tar_invalid("CRAG tar 不能包含多个官方 Claude 版本目录"));
                }
                claude = Some(parts[0].to_string());
                allowed = true;
            }
        }
        if !allowed {
            return Err(tar_invalid("CRAG tar 包含非官方发行成员"));
        }
        if names.contains(&name) || names.len() >= MAX_MEMBERS {
            return Err(tar_invalid("CRAG tar 成员重复或过多"));
        }
        names.push(name.clone());
        let size = number(h, 124, 12)?;
        let mode = number(h, 100, 8)?;
        let is_claude_bin = name
            .split_once('/')
            .is_some_and(|(d, f)| claude_dir(d) && f == "claude");
        let limit = if is_claude_bin {
            MAX_ARCHIVE
        } else if name == "crag-v2.payload.enc" {
            128 * 1024 * 1024
        } else if name == "crag-v2" {
            32 * 1024 * 1024
        } else {
            1024 * 1024
        };
        if (directory && size > 0) || size > limit || mode & 0o7000 != 0 {
            return Err(tar_invalid("CRAG tar 成员大小或权限无效"));
        }
        total += size;
        if total > MAX_EXPANDED {
            return Err(tar_invalid("CRAG tar 解压大小超限"));
        }
        let target = root.join(&name);
        let pad = ((512 - (size % 512)) % 512) as usize;
        let body_end = off + size as usize;
        if directory {
            mkdir_755(&target).map_err(|e| coded("kernel_pull_failed", e.to_string()))?;
        } else {
            if let Some(p) = target.parent() {
                mkdir_755(p).map_err(|e| coded("kernel_pull_failed", e.to_string()))?;
            }
            if body_end > tar.len() {
                return Err(tar_invalid("CRAG tar 下载不完整"));
            }
            let file_mode = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
            let mut f = {
                use std::os::unix::fs::OpenOptionsExt;
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(file_mode)
                    .open(&target)
                    .map_err(|e| coded("kernel_pull_failed", e.to_string()))?
            };
            f.write_all(&tar[off..body_end])
                .map_err(|e| coded("kernel_pull_failed", e.to_string()))?;
        }
        off = body_end;
        if off + pad > tar.len() {
            return Err(tar_invalid("CRAG tar 下载不完整"));
        }
        off += pad;
    }
}

fn mkdir_755(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().recursive(true).mode(0o755).create(p)
}

// ---------------------------------------------------------------------------- the pull

/// `pullFailureMessage(kernel, code, rawMessage)`.
pub fn pull_failure_message(kernel: &str, code: &str, raw: &str) -> String {
    let crag = kernel == "crag";
    if code == "kernel_override_active" && !raw.is_empty() {
        return format!(
            "{} 拉取未执行：{raw}，原包未更改",
            if crag { "CRAG" } else { "cli-node" }
        );
    }
    if !crag {
        return format!("cli-node 拉取失败（{code}），原包未更改");
    }
    let known = match code {
        "crag_v2_authority_missing" => Some("缺少可信 CRAG 发行公钥，请先更新到官方镜像或发行版"),
        "crag_v2_authority_mismatch" => Some("CRAG 发行公钥与本机可信公钥不匹配"),
        "crag_v2_identity_mismatch" => Some("CRAG 载荷不属于当前官方发行身份"),
        "github_http_404" => Some("所选 CRAG 发行版本未发布或不可用"),
        "crag_v2_digest_mismatch" | "kernel_size_mismatch" => {
            Some("下载内容与所选 CRAG 发行包不匹配")
        }
        "kernel_pull_timeout" => Some("CRAG 发行包拉取超时"),
        _ => None,
    };
    match known {
        Some(k) => format!("{k}，原包未更改"),
        None => format!("CRAG 拉取失败（{code}）；需官方签名加密发行包，原包未更改"),
    }
}

/// What the pull needs besides the release host.
pub struct PullEnv {
    pub project_root: PathBuf,
    pub package: vm2_crag::package::FsPackageTrust,
    /// `KIN_CRAG_V2_ROOT` (trimmed).
    pub crag_v2_root: String,
    /// `KIN_WRAP_CLI_ROOT` (trimmed).
    pub wrap_cli_root: String,
    /// `KIN_KERNEL_BIN` (trimmed).
    pub kernel_bin: String,
    pub registry: Arc<InstallRegistry>,
    pub now_ms: fn() -> i64,
    pub uuid: Arc<dyn Fn() -> String + Send + Sync>,
}

fn base_for(root: &Path, kernel: &str) -> PathBuf {
    if kernel == "crag" {
        root.join("share/crag/kernels/v2")
    } else {
        root.join("share/wrap-cli-releases")
    }
}

fn sha_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// `releasePayload(projectRoot)` (`deploy/payload.json`; missing → `None`).
fn release_payload(root: &Path) -> R<Option<Value>> {
    let f = root.join("deploy/payload.json");
    match fs::symlink_metadata(&f) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(coded("kernel_metadata_invalid", "内核元数据无效")),
        Ok(st) if !st.is_file() || st.len() > 64 * 1024 => {
            Err(coded("kernel_metadata_invalid", "内核元数据无效"))
        }
        Ok(_) => fs::read_to_string(&f)
            .ok()
            .and_then(|t| vm2_crag::js::parse(&t))
            .map(Some)
            .ok_or_else(|| coded("kernel_metadata_invalid", "内核元数据无效")),
    }
}

/// `makeReadonly(root)`.
fn make_readonly(root: &Path) -> std::io::Result<()> {
    for e in fs::read_dir(root)? {
        let e = e?;
        let p = e.path();
        if e.file_type()?.is_dir() {
            make_readonly(&p)?;
        } else {
            let m = fs::metadata(&p)?.permissions().mode();
            fs::set_permissions(
                &p,
                fs::Permissions::from_mode(if m & 0o111 != 0 { 0o555 } else { 0o444 }),
            )?;
        }
    }
    fs::set_permissions(root, fs::Permissions::from_mode(0o555))
}

/// `removeStaged(root)`.
fn remove_staged(root: &Path) {
    if !root.exists() {
        return;
    }
    let _ = fs::set_permissions(root, fs::Permissions::from_mode(0o755));
    if let Ok(rd) = fs::read_dir(root) {
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                remove_staged(&e.path());
            }
        }
    }
    let _ = fs::remove_dir_all(root);
}

fn package_name_ok(arch: &str, rel: &str) -> bool {
    let Some(rest) = rel.strip_prefix(&format!("packages/{arch}-")) else {
        return false;
    };
    rest.len() == 36
        && rest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase() || b == b'-')
}

fn release_key(release: &Value) -> String {
    release
        .get("payload_tag")
        .filter(|v| vm2_crag::js::truthy(Some(v)))
        .or_else(|| release.get("tag").filter(|v| vm2_crag::js::truthy(Some(v))))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

impl PullEnv {
    /// `pinnedAuthority(projectRoot, arch)`: a verifier of the downloaded issuer key.
    fn pinned_authority(&self, arch: &str) -> R<KeyCheck> {
        let factory = if self.crag_v2_root.is_empty() {
            base_for(&self.project_root, "crag").join(arch)
        } else {
            PathBuf::from(&self.crag_v2_root)
        };
        let opts = vm2_crag::package::VerifyOpts::new(arch);
        if vm2_crag::package::verify_crag_v2_tree(&factory, &opts, self.package.digests()).is_ok() {
            if let Ok(pem) = fs::read(factory.join("crag-license-public.pem")) {
                let key = spki_der(&pem);
                return Ok(Box::new(move |p: &[u8]| {
                    key.is_some() && spki_der(p) == key
                }));
            }
        }
        let descriptor = release_payload(&self.project_root)?.unwrap_or_default();
        let sha = vm2_crag::package::issuer_pin(&descriptor, arch)
            .filter(|sha| vm2_crag::subscription::is_digest(sha))
            .ok_or_else(|| coded("crag_v2_authority_missing", "缺少可信 CRAG 发行公钥"))?;
        let sha = sha.to_string();
        Ok(Box::new(move |p: &[u8]| sha_hex(p) == sha))
    }

    /// `pullKernelRelease(projectRoot, { kernel, tag, latest })`.
    pub async fn pull(&self, src: &ReleaseSource, kernel: &str, tag: &str, latest: bool) -> Value {
        if kernel != "cli-node" && kernel != "crag" {
            return json!({ "ok": false, "code": "kernel_invalid", "error": "请选择 cli-node 或 CRAG" });
        }
        let mut st = PullState::default();
        let r = self.pull_inner(src, kernel, tag, latest, &mut st).await;
        for d in [st.stage.take(), st.published.take()].into_iter().flatten() {
            remove_staged(&d);
        }
        if let Some(t) = st.pointer_temp.take() {
            let _ = fs::remove_file(t);
        }
        if let Some(l) = st.lock.take() {
            let _ = fs::remove_dir(l);
        }
        match r {
            Ok(v) => v,
            Err(e) => {
                let code = if e.code == "__timeout" {
                    "kernel_pull_timeout".to_string()
                } else if e.code.starts_with(|c: char| c.is_ascii_lowercase())
                    && e.code
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    && e.code.len() > 1
                {
                    e.code.clone()
                } else {
                    "kernel_pull_failed".to_string()
                };
                let error = if code == "kernel_pull_busy" {
                    e.message.clone()
                } else {
                    pull_failure_message(kernel, &code, &e.message)
                };
                json!({ "ok": false, "code": code, "error": error })
            }
        }
    }

    async fn pull_inner(
        &self,
        src: &ReleaseSource,
        kernel: &str,
        tag: &str,
        latest: bool,
        st: &mut PullState,
    ) -> R<Value> {
        let crag_release = if kernel == "crag" && !latest {
            release_payload(&self.project_root)?
                .and_then(|p| {
                    p.get("crag_release")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default()
        } else {
            String::new()
        };
        let target_arch = if kernel == "crag" {
            self.package.env().target_arch()
        } else {
            "amd64".to_string()
        };
        let asset = match target_arch.as_str() {
            "amd64" => CRAG_AMD64_ASSET,
            "arm64" => CRAG_ARM64_ASSET,
            _ => return Err(coded("crag_v2_arch_mismatch", "不支持此 CRAG 架构")),
        };
        let payload = src
            .metadata_for_asset(tag, kernel, &crag_release, asset)
            .await?;
        let specs: Vec<vm2_crag::release_kernel::AssetSelection> = if kernel == "cli-node" {
            vec![
                select_release_asset(
                    &payload,
                    KERNEL_RELEASE_ASSET,
                    MAX_KERNEL_DOWNLOAD_BYTES,
                    "kernel_asset_missing",
                    "kernel_too_large",
                ),
                select_release_asset(
                    &payload,
                    CLI_NODE_RELEASE_ASSET,
                    MAX_CLI_NODE_DOWNLOAD_BYTES,
                    "cli_node_asset_missing",
                    "cli_node_too_large",
                ),
            ]
        } else {
            vec![select_release_asset(
                &payload,
                asset,
                MAX_CRAG_V2_DOWNLOAD_BYTES,
                "crag_v2_asset_missing",
                "crag_v2_too_large",
            )]
        };
        let mut ok_specs = Vec::new();
        for s in specs {
            match s {
                Err((code, error)) => {
                    return Ok(json!({ "ok": false, "code": code, "error": error }));
                }
                Ok(s) => {
                    let n = payload
                        .get("assets")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter(|x| {
                                    x.get("name").and_then(Value::as_str) == Some(s.1.as_str())
                                })
                                .count()
                        })
                        .unwrap_or(0);
                    if n != 1 {
                        return Err(coded("kernel_asset_duplicate", "Release 内核附件重复"));
                    }
                    ok_specs.push(s);
                }
            }
        }
        let override_active = if kernel == "crag" {
            !self.crag_v2_root.is_empty()
        } else {
            !self.wrap_cli_root.is_empty() || self.has_custom_override()
        };
        if override_active {
            return Err(coded(
                "kernel_override_active",
                "已配置显式内核路径，请先移除覆盖配置再拉取",
            ));
        }
        let pinned = if kernel == "crag" {
            Some(self.pinned_authority(&target_arch)?)
        } else {
            None
        };
        let base = base_for(&self.project_root, kernel);
        st.lock = Some(self.acquire_lock(&base, kernel)?);
        let packages = base.join("packages");
        fs::create_dir_all(&packages).map_err(|e| coded("kernel_pull_failed", e.to_string()))?;
        if fs::symlink_metadata(&packages).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(coded("kernel_cache_invalid", "内核缓存不能是链接"));
        }
        let stage = packages.join(format!(
            ".stage-{}",
            (self.uuid)().replace('-', "").get(..6).unwrap_or("000000")
        ));
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&stage)
                .map_err(|e| coded("kernel_pull_failed", e.to_string()))?;
        }
        st.stage = Some(stage.clone());
        let (spec_tag, _, _, _) = ok_specs[0].clone();
        let version = spec_tag.trim_start_matches('v').to_string();
        let mut release = Map::new();
        release.insert(
            "tag".into(),
            payload.get("tag_name").cloned().unwrap_or(Value::Null),
        );
        release.insert("version".into(), json!(version));
        release.insert(
            "asset".into(),
            json!(if kernel == "crag" {
                asset
            } else {
                "kin-kernel,cli-node"
            }),
        );
        if let Some(p) = payload
            .get("payload_tag")
            .filter(|v| vm2_crag::js::truthy(Some(v)))
        {
            release.insert("payload_tag".into(), p.clone());
        }
        let release = Value::Object(release);
        let updated_at = vm2_slot::util::iso_from_ms((self.now_ms)());
        let mut metadata = release.as_object().cloned().unwrap_or_default();
        metadata.insert("updated_at".into(), json!(updated_at));
        let metadata = Value::Object(metadata);
        if kernel == "cli-node" {
            self.download_file(
                src,
                &ok_specs[0],
                &stage.join(crate::wrap::WRAP_KERNEL_BIN),
                MAX_KERNEL_DOWNLOAD_BYTES as u64,
            )
            .await?;
            self.download_file(
                src,
                &ok_specs[1],
                &stage.join("cli-node"),
                MAX_CLI_NODE_DOWNLOAD_BYTES as u64,
            )
            .await?;
            write_new(
                &stage.join("kin-kernel"),
                crate::wrap::wrap_kernel_wrapper_script().as_bytes(),
                0o755,
            )?;
            write_new(
                &stage.join("RELEASE.json"),
                vm2_crag::js::stringify(&metadata).as_bytes(),
                0o666,
            )?;
        } else {
            let payload_tag = release
                .get("payload_tag")
                .and_then(Value::as_str)
                .unwrap_or("");
            let pin = vm2_crag::kernel_catalog::CRAG_PINNED_RELEASES
                .iter()
                .find(|p| target_arch == "amd64" && p.tag == payload_tag);
            let size = ok_specs[0].2;
            if let Some(p) = pin {
                if size != p.size as f64 {
                    return Err(coded("kernel_size_mismatch", "CRAG 发行包大小不匹配"));
                }
            }
            let descriptor = release_payload(&self.project_root)?.unwrap_or_default();
            let files = descriptor["files"]
                .as_array()
                .filter(|_| !payload_tag.is_empty() && descriptor["crag_release"] == payload_tag);
            let manifest_path = format!("share/crag/kernels/v2/{target_arch}/manifest.json");
            let archive_path = format!("dist/{asset}");
            let find_pin = |path: &str| -> R<Option<&Value>> {
                let mut matches = files.into_iter().flatten().filter(|f| f["path"] == path);
                let file = matches.next();
                if matches.next().is_some()
                    || file.is_some_and(|f| {
                        !f["sha256"]
                            .as_str()
                            .is_some_and(vm2_crag::subscription::is_digest)
                    })
                {
                    return Err(coded("crag_v2_digest_mismatch", "CRAG 发行记录重复或无效"));
                }
                Ok(file)
            };
            let archive_pin = find_pin(&archive_path)?;
            let manifest_pin = find_pin(&manifest_path)?;
            if archive_pin.is_some() != manifest_pin.is_some() {
                return Err(coded("crag_v2_digest_missing", "CRAG 发行记录不完整"));
            }
            if let Some(file) = archive_pin {
                if file["asset"] != asset || pin.is_some_and(|p| file["sha256"] != p.sha256) {
                    return Err(coded("crag_v2_digest_mismatch", "CRAG 发行记录不一致"));
                }
                if file["size"].as_f64() != Some(size) {
                    return Err(coded("kernel_size_mismatch", "CRAG 发行包大小不匹配"));
                }
            }
            let standard = descriptor
                .get("crag_authorization")
                .cloned()
                .filter(|v| vm2_crag::js::truthy(Some(v)));
            let remote_digest = payload
                .get("assets")
                .and_then(Value::as_array)
                .and_then(|a| {
                    a.iter()
                        .find(|x| x.get("name").and_then(Value::as_str) == Some(asset))
                })
                .and_then(|a| a.get("digest"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let sha256 = match (pin, archive_pin) {
                (Some(p), _) => Some(p.sha256),
                (_, Some(file)) => file["sha256"].as_str(),
                _ => remote_digest.strip_prefix("sha256:"),
            }
            .filter(|d| vm2_crag::subscription::is_digest(d))
            .unwrap_or_default();
            if (standard.is_some() || target_arch == "arm64" || version.starts_with("6."))
                && sha256.is_empty()
            {
                return Err(coded(
                    "crag_v2_digest_missing",
                    "CRAG 发行未提供可信归档摘要",
                ));
            }
            let archive = src
                .fetch_asset(&ok_specs[0].3, asset, MAX_ARCHIVE)
                .await
                .map_err(|e| {
                    if e.code == "kernel_too_large" {
                        coded("crag_v2_too_large", "内核下载大小超限")
                    } else {
                        e
                    }
                })?;
            if archive.len() as u64 > MAX_ARCHIVE {
                return Err(coded("crag_v2_too_large", "内核下载或解压大小超限"));
            }
            if size > 0.0 && archive.len() as f64 != size {
                return Err(coded("kernel_size_mismatch", "内核下载大小不匹配"));
            }
            if !sha256.is_empty() && sha_hex(&archive) != sha256 {
                return Err(coded("crag_v2_digest_mismatch", "CRAG 发行包摘要不匹配"));
            }
            let mut gz = flate2::read::GzDecoder::new(&archive[..]);
            let mut tar = Vec::new();
            let mut limited = (&mut gz).take(MAX_EXPANDED + 1);
            limited
                .read_to_end(&mut tar)
                .map_err(|_| coded("crag_v2_archive_invalid", "CRAG 签名加密包校验失败"))?;
            if tar.len() as u64 > MAX_EXPANDED {
                return Err(coded("crag_v2_archive_invalid", "内核下载或解压大小超限"));
            }
            extract_crag_tar_for_asset(&tar, &stage, asset)?;
            let verified = vm2_crag::package::verify_crag_v2_tree(
                &stage,
                &vm2_crag::package::VerifyOpts::new(&target_arch),
                self.package.digests(),
            )
            .map_err(|e| coded(&e.code, "CRAG 签名加密包校验失败"))?;
            let manifest = verified.manifest;
            let m = fs::read(stage.join("manifest.json"))
                .map_err(|e| coded("kernel_pull_failed", e.to_string()))?;
            let digest = sha_hex(&m);
            let manifest_asset = format!("crag-v2-{target_arch}-v{version}-manifest.json");
            let mut flat = payload["assets"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|a| a["name"] == manifest_asset);
            let remote = flat.next();
            if flat.next().is_some()
                || remote.is_some_and(|a| a["digest"] != format!("sha256:{digest}"))
                || manifest_pin.is_some_and(|f| f["sha256"] != digest)
                || pin.is_some_and(|p| digest != p.manifest_sha256)
                || ((target_arch == "arm64"
                    || version.starts_with("6.")
                    || manifest.get("software_version").is_some())
                    && manifest["software_version"] != version)
                || (version.starts_with("6.") && manifest["kernel_generation"] != 6)
            {
                return Err(coded(
                    "crag_v2_digest_mismatch",
                    "CRAG 签名包的 manifest 与发行记录不一致",
                ));
            }
            if let (Some(std), None) = (&standard, pin) {
                let g = |v: &Value, path: &[&str]| -> Value {
                    let mut c = v;
                    for p in path {
                        c = match c.get(*p) {
                            Some(x) => x,
                            None => return Value::Null,
                        };
                    }
                    c.clone()
                };
                if g(&manifest, &["family"]) != g(std, &["family"])
                    || g(&manifest, &["authorization", "product"]) != g(std, &["product"])
                    || g(&manifest, &["authorization", "public_key_id"])
                        != g(std, &["issuer_public_key_id"])
                    || g(&manifest, &["payload", "key_id"]) != g(std, &["payload_key_id"])
                {
                    return Err(coded(
                        "crag_v2_identity_mismatch",
                        "CRAG 载荷不属于当前官方发行身份",
                    ));
                }
            }
            let pem = fs::read(stage.join("crag-license-public.pem")).unwrap_or_default();
            if !pinned.as_ref().is_some_and(|f| f(&pem)) {
                return Err(coded(
                    "crag_v2_authority_mismatch",
                    "CRAG 发行公钥与本机可信公钥不匹配",
                ));
            }
        }
        if self.registry.cache_installing(&self.project_root, kernel) {
            return Err(coded("kernel_pull_busy", "正在重装内核，安装包缓存未更改"));
        }
        make_readonly(&stage).map_err(|e| coded("kernel_pull_failed", e.to_string()))?;
        let relative = format!("packages/{target_arch}-{}", (self.uuid)());
        let published = base.join(&relative);
        fs::rename(&stage, &published).map_err(|e| coded("kernel_pull_failed", e.to_string()))?;
        st.stage = None;
        st.published = Some(published);
        let pointer = base.join(format!("current-{target_arch}.json"));
        let tmp = PathBuf::from(format!("{}.{}.tmp", pointer.display(), (self.uuid)()));
        st.pointer_temp = Some(tmp.clone());
        let pointer_doc =
            json!({ "package": relative, "release": release, "updated_at": updated_at });
        write_new(
            &tmp,
            vm2_crag::js::stringify(&pointer_doc).as_bytes(),
            0o644,
        )?;
        let product = vm2_crag::kernel_catalog::public_product(kernel, true, &metadata, None);
        fs::rename(&tmp, &pointer).map_err(|e| coded("kernel_pull_failed", e.to_string()))?;
        st.pointer_temp = None;
        st.published = None;
        prune_packages(&base, kernel, &target_arch, &relative, &pointer_doc);
        Ok(json!({ "ok": true, "kernel": product, "release": release }))
    }

    fn has_custom_override(&self) -> bool {
        !self.kernel_bin.is_empty()
            && vm2_crag::fsx::resolve(Path::new(&self.kernel_bin))
                != vm2_crag::fsx::resolve(&self.project_root.join("bin").join("kin-kernel"))
    }

    /// `acquireKernelCacheLock(projectRoot, kernel)`.
    fn acquire_lock(&self, base: &Path, kernel: &str) -> R<PathBuf> {
        if self.registry.cache_installing(&self.project_root, kernel) {
            return Err(coded("kernel_pull_busy", "正在重装内核，安装包缓存未更改"));
        }
        let lock = base.join(".pull-lock");
        let r = fs::create_dir_all(base).and_then(|_| {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&lock)
        });
        match r {
            Ok(()) => Ok(lock),
            Err(e) => Err(coded(
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    "kernel_pull_busy"
                } else {
                    "kernel_cache_unwritable"
                },
                "内核缓存忙或不可写，请稍后重试",
            )),
        }
    }

    /// `downloadFile(asset, dest, max, fetchImpl)`.
    async fn download_file(
        &self,
        src: &ReleaseSource,
        spec: &(String, String, f64, String),
        dest: &Path,
        max: u64,
    ) -> R<()> {
        let bytes = src.fetch_asset(&spec.3, &spec.1, max).await.map_err(|e| {
            if e.code.ends_with("_too_large") {
                coded("kernel_too_large", "内核下载或解压大小超限")
            } else {
                e
            }
        })?;
        write_new(dest, &bytes, 0o755)?;
        if spec.2 > 0.0 && bytes.len() as f64 != spec.2 {
            return Err(coded("kernel_size_mismatch", "内核下载大小不匹配"));
        }
        if inspect_linux_amd64_elf(&bytes)["ok"] != Value::Bool(true) {
            return Err(coded("kernel_not_elf", "内核不是 Linux amd64 ELF"));
        }
        Ok(())
    }
}

/// `pinned(pem)`: whether a downloaded issuer key is the trusted one.
type KeyCheck = Box<dyn Fn(&[u8]) -> bool + Send + Sync>;

#[derive(Default)]
struct PullState {
    stage: Option<PathBuf>,
    published: Option<PathBuf>,
    pointer_temp: Option<PathBuf>,
    lock: Option<PathBuf>,
}

/// `fs.writeFileSync(p, bytes, { flag: 'wx', mode })`.
fn write_new(p: &Path, bytes: &[u8], mode: u32) -> R<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(p)
        .map_err(|e| coded("kernel_pull_failed", e.to_string()))?;
    f.write_all(bytes)
        .map_err(|e| coded("kernel_pull_failed", e.to_string()))
}

/// The DER SPKI of a PEM public key (`createPublicKey(pem).export({ type: 'spki', format: 'der' })`).
fn spki_der(pem: &[u8]) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let text = std::str::from_utf8(pem).ok()?;
    let body: String = text
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    base64::engine::general_purpose::STANDARD
        .decode(body.trim())
        .ok()
}

/// `prunePackages(base, kernel, arch, current, added)`: never fails.
fn prune_packages(base: &Path, kernel: &str, arch: &str, current: &str, added: &Value) {
    let _ = kernel;
    let index = base.join(format!("releases-{arch}.json"));
    let mut rows: Vec<Value> = fs::read_to_string(&index)
        .ok()
        .and_then(|t| vm2_crag::js::parse(&t))
        .and_then(|v| v.get("releases").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    if rows.is_empty() && !index.exists() {
        // Pre-index caches: the pointer as written before this pull is no longer readable here;
        // Node infers rows from package directories it can recognize. New caches start empty.
    }
    let exists = |r: &Value| {
        r.get("package")
            .and_then(Value::as_str)
            .is_some_and(|p| package_name_ok(arch, p) && base.join(p).exists())
    };
    rows.retain(exists);
    rows.sort_by(|a, b| {
        let ua = a.get("updated_at").and_then(Value::as_str).unwrap_or("");
        let ub = b.get("updated_at").and_then(Value::as_str).unwrap_or("");
        ub.cmp(ua)
    });
    let mut seen = std::collections::HashSet::new();
    rows.retain(|r| {
        let k = {
            let key = release_key(r.get("release").unwrap_or(&Value::Null));
            if key.is_empty() {
                r.get("package")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            } else {
                key
            }
        };
        seen.insert(k)
    });
    let added_pkg = added.get("package").and_then(Value::as_str).unwrap_or("");
    rows.retain(|r| r.get("package").and_then(Value::as_str) != Some(added_pkg));
    let added_key = release_key(added.get("release").unwrap_or(&Value::Null));
    let mut keep = vec![added.clone()];
    for r in rows {
        if added_key.is_empty()
            || release_key(r.get("release").unwrap_or(&Value::Null)) != added_key
        {
            keep.push(r);
        }
    }
    while keep.len() > MAX_CACHED_RELEASES {
        let Some(victim) = keep
            .iter()
            .rposition(|r| r.get("package").and_then(Value::as_str) != Some(current))
        else {
            break;
        };
        keep.remove(victim);
    }
    let file = index.clone();
    let tmp = PathBuf::from(format!("{}.{}.tmp", file.display(), std::process::id()));
    let doc = json!({ "releases": keep });
    if write_new(&tmp, vm2_crag::js::stringify(&doc).as_bytes(), 0o644).is_ok() {
        if fs::rename(&tmp, &file).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    } else {
        let _ = fs::remove_file(&tmp);
    }
    let mut kept: Vec<String> = vec![current.to_string()];
    kept.extend(
        keep.iter()
            .filter_map(|r| r.get("package").and_then(Value::as_str).map(str::to_string)),
    );
    if let Ok(rd) = fs::read_dir(base.join("packages")) {
        for e in rd.flatten() {
            let rel = format!("packages/{}", e.file_name().to_string_lossy());
            if !e.file_type().is_ok_and(|t| t.is_dir()) || !package_name_ok(arch, &rel) {
                continue;
            }
            if !kept.contains(&rel) {
                remove_staged(&base.join(&rel));
            }
        }
    }
}
