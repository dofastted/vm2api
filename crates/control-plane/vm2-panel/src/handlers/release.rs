//! Version / changelog / self-update: `GET /api/panel/version`, `GET /api/panel/changelog`,
//! `POST /api/panel/update` (panel-routes.mjs:3408-3416, :3432-3453) and the two retired
//! `/admin/vm/claude-code/*` endpoints (fixed 410, :12193-12204).
//!
//! Ports release.mjs `readLocalVersion` / `parseReleaseTag` / `normalizeVersion` / `normalizeTag` /
//! `isReleaseTag` / `compareSemver` / `parseChangelog` / `loadChangelog` / `changelogSince` /
//! `upgradeCommand` / `migratePgUpgradeCommand` / `keepSqliteUpgradeCommand` /
//! `resolvePgOnlyMinVersion` / `resolveSqliteLastTag` / `publicRelease` / `buildUpdateStatus` and
//! the validation half of `startHostUpgrade` (:30-365, :478-560). The latest-release lookup
//! (GitHub, 5 min cache) and the Docker helper that performs the upgrade are behind
//! [`ReleaseSource`]; vm2d provides it. The database engine is always PostgreSQL in vm2d.

use super::RequestMeta;
use crate::body::read_json_body_or_empty;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get, post};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/version", get(version)),
        (Method::Get, "/api/panel/changelog", get(changelog)),
        (Method::Post, "/api/panel/update", post(update)),
        (
            Method::Get,
            "/admin/vm/claude-code/version",
            get(cli_removed_version),
        ),
        (
            Method::Post,
            "/admin/vm/claude-code/update",
            post(cli_removed_update),
        ),
    ]
}

pub const GITHUB_REPO: &str = "dofastted/vm2api";
pub const INSTALL_SCRIPT_URL: &str =
    "https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh";
pub const PG_ONLY_MIN_VERSION: &str = "2.0.0";
pub const SQLITE_LAST_TAG: &str = "v1.5.160";

/// `fetchLatestRelease()` result (`{ release, error }`); `release` = `publicRelease(payload)`.
#[derive(Clone, Debug, Default)]
pub struct LatestRelease {
    pub release: Option<Value>,
    pub error: Option<String>,
}

/// Result of starting the host upgrade helper.
pub enum UpgradeStart {
    /// Not a recognisable Compose deployment (`host_upgrade_required`).
    NoDeployment,
    /// Host self-update intentionally deferred in favour of `deploy/install.sh` / blue-green scripts.
    Deferred { message: String },
    /// A helper is already running (`upgrade_in_progress`), with its status.
    InProgress(Value),
    /// Started; the helper container name (`log_command: docker logs <helper>`).
    Started { helper: String },
    /// `docker run` failed (`upgrade_start_failed`, 502).
    Failed,
}

/// External effects of the release routes.
#[async_trait]
pub trait ReleaseSource: Send + Sync {
    /// `fetchLatestRelease({ cacheMs })` (`cache_ms = 0` bypasses the 5 min cache).
    async fn latest(&self, cache_ms: Option<u64>) -> LatestRelease;
    /// `readHostUpgradeStatus()`.
    async fn upgrade_status(&self) -> Option<Value>;
    /// Docker helper launch of `startHostUpgrade` for `target` / `command`.
    async fn start_upgrade(&self, target: &str, command: &str) -> UpgradeStart;
}

/// No GitHub access, no Docker (tests / isolated runs): the check fails like an offline Node.
pub struct OfflineRelease;

#[async_trait]
impl ReleaseSource for OfflineRelease {
    async fn latest(&self, _cache_ms: Option<u64>) -> LatestRelease {
        LatestRelease {
            release: None,
            error: Some("fetch_unavailable".into()),
        }
    }
    async fn upgrade_status(&self) -> Option<Value> {
        None
    }
    async fn start_upgrade(&self, _target: &str, _command: &str) -> UpgradeStart {
        UpgradeStart::NoDeployment
    }
}

/// Paths and the release source.
pub struct ReleaseDeps {
    pub project_root: PathBuf,
    /// `MODULE_PROJECT` fallback (the install tree).
    pub module_root: PathBuf,
    /// `VM2API_HOST_ROOT` / `KIN_HOST_ROOT` (or the host path of `project_root`).
    pub host_root: String,
    pub pg_only_min_version: String,
    pub sqlite_last_tag: String,
    pub source: Arc<dyn ReleaseSource>,
    /// `runningVersion`: the version read once at boot.
    pub running_version: String,
    /// Control-plane architecture (`amd64` / `arm64`; `process.arch` in Node).
    pub arch: String,
}

impl ReleaseDeps {
    /// `projectRoot` + env (`VM2API_PG_ONLY_MIN_VERSION`, `VM2API_SQLITE_LAST_TAG`, host root).
    pub fn new(
        project_root: PathBuf,
        module_root: PathBuf,
        env: &dyn Fn(&str) -> Option<String>,
        source: Arc<dyn ReleaseSource>,
    ) -> Self {
        let running_version = read_local_version(&project_root, &module_root);
        let host_root = env("VM2API_HOST_ROOT")
            .or_else(|| env("KIN_HOST_ROOT"))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| project_root.to_string_lossy().into_owned());
        Self {
            pg_only_min_version: Some(normalize_version(
                &env("VM2API_PG_ONLY_MIN_VERSION").unwrap_or_default(),
            ))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| PG_ONLY_MIN_VERSION.to_owned()),
            sqlite_last_tag: Some(normalize_tag(
                &env("VM2API_SQLITE_LAST_TAG").unwrap_or_default(),
            ))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| SQLITE_LAST_TAG.to_owned()),
            project_root,
            module_root,
            host_root,
            source,
            running_version,
            arch: if cfg!(target_arch = "aarch64") {
                "arm64".into()
            } else {
                "amd64".into()
            },
        }
    }
}

/// `readLocalVersion(root)`.
pub fn read_local_version(root: &Path, module: &Path) -> String {
    for file in [
        root.join("VERSION"),
        module.join("VERSION"),
        root.join("package.json"),
        module.join("package.json"),
    ] {
        let Ok(raw) = std::fs::read_to_string(&file) else {
            continue;
        };
        if file.ends_with("package.json") {
            let ver = serde_json::from_str::<Value>(&raw).ok().and_then(|v| {
                v.get("version")
                    .filter(|x| vm2_store::jscompat_local::truthy(x))
                    .map(vm2_store::jscompat_local::to_js_string)
            });
            if let Some(v) = ver {
                let n = normalize_version(&v);
                return if n.is_empty() { "0.0.0".into() } else { n };
            }
            continue;
        }
        let v = vm2_store::jscompat_local::js_trim(&raw);
        if !v.is_empty() {
            return v.to_owned();
        }
    }
    "0.0.0".into()
}

/// `parseReleaseTag(value)` → (version, tag, arch).
pub fn parse_release_tag(value: &str) -> Option<(String, String, String)> {
    let s = vm2_store::jscompat_local::js_trim(value);
    let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
    let (ver, arch) = match s.split_once('-') {
        Some((v, a)) => (v, Some(a)),
        None => (s, None),
    };
    let parts: Vec<&str> = ver.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let arch = match arch.map(str::to_ascii_lowercase).as_deref() {
        None => String::new(),
        Some("amd64" | "x86_64") => "amd64".into(),
        Some("arm64" | "aarch64") => "arm64".into(),
        Some(_) => return None,
    };
    Some((ver.to_owned(), format!("v{ver}"), arch))
}

pub fn normalize_version(v: &str) -> String {
    parse_release_tag(v).map(|p| p.0).unwrap_or_default()
}

pub fn normalize_tag(v: &str) -> String {
    parse_release_tag(v).map(|p| p.1).unwrap_or_default()
}

/// `isReleaseTag(value)`: `/^v\d+\.\d+\.\d+$/`.
pub fn is_release_tag(v: &str) -> bool {
    let t = vm2_store::jscompat_local::js_trim(v);
    t.strip_prefix('v').is_some_and(|r| {
        let p: Vec<&str> = r.split('.').collect();
        p.len() == 3
            && p.iter()
                .all(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn semver(v: &str) -> [i64; 3] {
    let n = normalize_version(v);
    let mut out = [0i64; 3];
    for (i, p) in n.split('.').take(3).enumerate() {
        out[i] = p.parse().unwrap_or(0);
    }
    out
}

/// `compareSemver(a, b)`.
pub fn compare_semver(a: &str, b: &str) -> i32 {
    let (pa, pb) = (semver(a), semver(b));
    for i in 0..3 {
        if pa[i] > pb[i] {
            return 1;
        }
        if pa[i] < pb[i] {
            return -1;
        }
    }
    0
}

fn bullets_of(body: &str) -> Vec<Value> {
    body.split('\n')
        .map(vm2_store::jscompat_local::js_trim)
        .filter(|l| l.starts_with("- "))
        .map(|l| json!(vm2_store::jscompat_local::js_trim(&l[2..])))
        .collect()
}

/// `firstParagraph(body)`.
fn first_paragraph(body: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\n\s*\n").unwrap_or_else(|_| unreachable!()));
    let block = re
        .split(body)
        .next()
        .map(vm2_store::jscompat_local::js_trim)
        .unwrap_or("");
    if block.is_empty() || block.starts_with("- ") {
        return String::new();
    }
    let kept: Vec<&str> = block
        .split('\n')
        .filter(|l| !vm2_store::jscompat_local::js_trim(l).starts_with("- "))
        .collect();
    vm2_store::jscompat_local::js_trim(&kept.join("\n")).to_owned()
}

/// `parseChangelog(markdown)`.
pub fn parse_changelog(markdown: &str) -> Vec<Value> {
    static HEAD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let head = HEAD.get_or_init(|| {
        regex::Regex::new(r"^v?(\d+\.\d+\.\d+)\s*[—–-]\s*(\d{4}-\d{2}-\d{2})?")
            .unwrap_or_else(|_| unreachable!())
    });
    let text = markdown.replace("\r\n", "\n");
    // `text.split(/^## /m).slice(1)`.
    let mut parts: Vec<&str> = Vec::new();
    let mut starts: Vec<usize> = Vec::new();
    if text.starts_with("## ") {
        starts.push(0);
    }
    for (i, _) in text.match_indices("\n## ") {
        starts.push(i + 1);
    }
    for (k, &s) in starts.iter().enumerate() {
        let end = starts.get(k + 1).copied().unwrap_or(text.len());
        parts.push(&text[s + 3..end]);
    }
    let mut out = Vec::new();
    for part in parts {
        let (heading, body) = match part.find('\n') {
            Some(nl) => (&part[..nl], &part[nl + 1..]),
            None => (part, ""),
        };
        let heading = vm2_store::jscompat_local::js_trim(heading);
        let body = vm2_store::jscompat_local::js_trim(body);
        let wrap = body.to_ascii_lowercase().contains("wrap-cli/sync");
        if heading.eq_ignore_ascii_case("unreleased") {
            out.push(json!({
                "version": "unreleased", "tag": null, "date": null, "heading": heading,
                "title": first_paragraph(body), "body": body, "bullets": bullets_of(body),
                "needs_wrap_cli_sync": wrap,
            }));
            continue;
        }
        let Some(m) = head.captures(heading) else {
            continue;
        };
        let ver = m.get(1).map(|x| x.as_str()).unwrap_or("");
        out.push(json!({
            "version": ver,
            "tag": format!("v{ver}"),
            "date": m.get(2).map(|x| x.as_str()),
            "heading": heading,
            "title": first_paragraph(body),
            "body": body,
            "bullets": bullets_of(body),
            "needs_wrap_cli_sync": wrap,
        }));
    }
    out
}

/// `loadChangelog(root)`.
pub fn load_changelog(root: &Path, module: &Path) -> Vec<Value> {
    for f in [root.join("CHANGELOG.md"), module.join("CHANGELOG.md")] {
        if let Ok(t) = std::fs::read_to_string(&f) {
            return parse_changelog(&t);
        }
    }
    Vec::new()
}

fn upgrade_command(target: &str) -> String {
    let tag = normalize_tag(target);
    let flag = if tag.is_empty() {
        String::new()
    } else {
        format!(" --version {tag}")
    };
    format!("curl -sSL {INSTALL_SCRIPT_URL} | sudo bash -s -- upgrade{flag}")
}

fn migrate_pg_command(target: &str) -> String {
    let tag = normalize_tag(target);
    let flag = if tag.is_empty() {
        String::new()
    } else {
        format!(" --version {tag}")
    };
    format!("curl -sSL {INSTALL_SCRIPT_URL} | sudo bash -s -- upgrade --migrate-pg{flag}")
}

/// `buildUpdateStatus({ projectRoot, currentVersion, upgrade, cacheMs })` with `dbEngine = 'postgres'`.
pub async fn build_update_status(
    r: &ReleaseDeps,
    upgrade: Option<Value>,
    cache_ms: Option<u64>,
) -> Value {
    let current = r.running_version.clone();
    let entries = load_changelog(&r.project_root, &r.module_root);
    let remote = r.source.latest(cache_ms).await;
    let rel = remote.release.clone().unwrap_or(Value::Null);
    let latest = if remote.error.is_some() {
        None
    } else {
        rel.get("version")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let newer: Vec<Value> = entries
        .into_iter()
        .filter(|e| {
            let v = e.get("version").and_then(Value::as_str).unwrap_or("");
            !v.is_empty()
                && v != "unreleased"
                && compare_semver(v, &normalize_version(&current)) > 0
        })
        .collect();
    let update_available = latest.as_ref().map(|l| compare_semver(l, &current) > 0);
    let needs_wrap = newer
        .iter()
        .any(|e| e.get("needs_wrap_cli_sync") == Some(&Value::Bool(true)));
    let target = if update_available == Some(true) {
        latest.clone().unwrap_or_default()
    } else {
        String::new()
    };
    let notes = rel
        .get("notes")
        .filter(|v| vm2_store::jscompat_local::truthy(v))
        .cloned()
        .or_else(|| {
            newer
                .first()
                .and_then(|e| e.get("title"))
                .filter(|v| vm2_store::jscompat_local::truthy(v))
                .cloned()
        })
        .unwrap_or(json!(""));
    let mut out = Map::new();
    let mut put = |k: &str, v: Value| {
        out.insert(k.into(), v);
    };
    put("current", json!(current));
    put("current_tag", json!(normalize_tag(&current)));
    put("latest", json!(latest));
    put(
        "latest_tag",
        latest
            .as_deref()
            .map(normalize_tag)
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    put("update_available", json!(update_available));
    put(
        "check_status",
        json!(if latest.is_some() { "ok" } else { "failed" }),
    );
    put(
        "html_url",
        rel.get("html_url")
            .cloned()
            .filter(vm2_store::jscompat_local::truthy)
            .unwrap_or_else(|| json!(format!("https://github.com/{GITHUB_REPO}/releases"))),
    );
    put(
        "published_at",
        rel.get("published_at")
            .cloned()
            .filter(vm2_store::jscompat_local::truthy)
            .unwrap_or(Value::Null),
    );
    put(
        "name",
        rel.get("name")
            .cloned()
            .filter(vm2_store::jscompat_local::truthy)
            .unwrap_or(Value::Null),
    );
    put("notes", notes);
    put("changelog", Value::Array(newer));
    put("needs_wrap_cli_sync", json!(needs_wrap));
    put("db_engine", json!("postgres"));
    put("pg_migration_required", json!(false));
    put("pg_only_min_version", json!(r.pg_only_min_version));
    put("sqlite_last_tag", json!(r.sqlite_last_tag));
    put("upgrade_command", json!(upgrade_command(&target)));
    put("migrate_pg_command", json!(migrate_pg_command(&target)));
    put(
        "keep_sqlite_command",
        json!(format!(
            "curl -sSL {INSTALL_SCRIPT_URL} | sudo bash -s -- upgrade --keep-sqlite"
        )),
    );
    put(
        "check_command",
        json!(format!("sudo bash {}/deploy/install.sh check", r.host_root)),
    );
    put("repo", json!(GITHUB_REPO));
    put("source_error", json!(remote.error));
    if let Some(u) = upgrade {
        put("upgrade", u);
    }
    Value::Object(out)
}

fn release_deps(state: &PanelState) -> Option<Arc<ReleaseDeps>> {
    state.release.clone()
}

fn no_release() -> Response {
    json(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({ "ok": false, "error": { "code": "release_unavailable", "message": "release info unavailable" } }),
    )
}

async fn version(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(r) = release_deps(&state) else {
        return no_release();
    };
    let q = crate::usage::Query::from_meta(&meta);
    let refresh = matches!(
        q.get("refresh").unwrap_or("").to_lowercase().as_str(),
        "1" | "true"
    );
    let upgrade = r.source.upgrade_status().await;
    let status = build_update_status(&r, upgrade, refresh.then_some(0)).await;
    json(StatusCode::OK, &ok(status))
}

async fn changelog(State(state): State<PanelState>) -> Response {
    let Some(r) = release_deps(&state) else {
        return no_release();
    };
    let entries = load_changelog(&r.project_root, &r.module_root);
    json(
        StatusCode::OK,
        &ok(
            json!({ "current": r.running_version, "current_tag": format!("v{}", r.running_version), "entries": entries }),
        ),
    )
}

/// `startHostUpgrade({ confirm, version })` (arch is the control plane's; PostgreSQL only).
async fn update(State(state): State<PanelState>, body: Body) -> Response {
    let Some(r) = release_deps(&state) else {
        return no_release();
    };
    let b = read_json_body_or_empty(body, 8192).await;
    let confirm = b.get("confirm") == Some(&Value::Bool(true));
    let raw_version = b
        .get("version")
        .filter(|v| !v.is_null())
        .map(vm2_store::jscompat_local::to_js_string);
    let given = raw_version
        .as_deref()
        .map(vm2_store::jscompat_local::js_trim)
        .filter(|s| !s.is_empty());
    let fail = |status: StatusCode, code: &str, message: &str, data: Option<Value>| {
        // `json(res, result.status, { ok: false, error, data: result.data || null })`.
        json(
            status,
            &json!({ "ok": false, "error": { "message": message, "code": code }, "data": data }),
        )
    };
    let requested = match given {
        Some(v) => match parse_release_tag(v) {
            Some(p) => Some(p),
            None => return fail(StatusCode::BAD_REQUEST, "invalid_version", "无效版本", None),
        },
        None => None,
    };
    let host_arch = r.arch.as_str();
    if let Some((_, _, a)) = &requested {
        if !a.is_empty() && a != host_arch {
            return fail(
                StatusCode::BAD_REQUEST,
                "arch_mismatch",
                &format!("版本后缀 -{a} 与控制面架构 {host_arch} 不符"),
                None,
            );
        }
    }
    let status = build_update_status(&r, None, None).await;
    if requested.is_none() && !status["source_error"].is_null() {
        return fail(
            StatusCode::BAD_GATEWAY,
            "release_check_failed",
            "无法检查最新版本，请稍后重试",
            None,
        );
    }
    let target = match &requested {
        Some((_, tag, _)) => tag.clone(),
        None => status["latest_tag"].as_str().unwrap_or("").to_owned(),
    };
    if !is_release_tag(&target) {
        return fail(StatusCode::BAD_REQUEST, "invalid_version", "无效版本", None);
    }
    let command = upgrade_command(&target);
    let with = |extra: &[(&str, Value)]| {
        let mut d = status.clone();
        if let Some(o) = d.as_object_mut() {
            o.insert("started".into(), json!(false));
            o.insert("target".into(), json!(target));
            o.insert("command".into(), json!(command));
            for (k, v) in extra {
                o.insert((*k).into(), v.clone());
            }
        }
        d
    };
    if !confirm {
        return json(StatusCode::OK, &ok(with(&[])));
    }
    if status["update_available"] != json!(true) && given.is_none() {
        return json(
            StatusCode::OK,
            &ok(with(&[("message", json!("already_latest"))])),
        );
    }
    match r.source.start_upgrade(&target, &command).await {
        UpgradeStart::NoDeployment => json(
            StatusCode::CONFLICT,
            &json!({
                "ok": false,
                "error": {
                    "message": "当前控制面不是可识别的 Docker Compose 服务，请到宿主机更新并重启实际提供接口的后端",
                    "code": "host_upgrade_required",
                    "command": command,
                    "target": target,
                },
                "data": with(&[]),
            }),
        ),
        UpgradeStart::Deferred { message } => json(
            StatusCode::CONFLICT,
            &json!({
                "ok": false,
                "error": {
                    "message": message,
                    "code": "host_upgrade_required",
                    "command": command,
                    "target": target,
                },
                "data": with(&[]),
            }),
        ),
        UpgradeStart::InProgress(prev) => json(
            StatusCode::CONFLICT,
            &json!({
                "ok": false,
                "error": { "message": "控制面更新正在进行", "code": "upgrade_in_progress" },
                "data": with(&[("upgrade", prev)]),
            }),
        ),
        UpgradeStart::Started { helper } => {
            let mut d = with(&[
                ("message", json!("upgrade_started")),
                (
                    "upgrade",
                    json!({ "state": "running", "target": target, "exit_code": null, "log_command": format!("docker logs {helper}") }),
                ),
            ]);
            d["started"] = json!(true);
            json(StatusCode::ACCEPTED, &ok(d))
        }
        UpgradeStart::Failed => json(
            StatusCode::BAD_GATEWAY,
            &json!({
                "ok": false,
                "error": { "message": "无法启动控制面更新任务，请检查 Docker 和更新日志", "code": "upgrade_start_failed" },
                "data": with(&[]),
            }),
        ),
    }
}

async fn cli_removed_version() -> Response {
    json(
        StatusCode::GONE,
        &json!({ "error": { "code": "claude_cli_removed", "message": "Claude CLI runtime was replaced by the Go slot worker" } }),
    )
}

async fn cli_removed_update() -> Response {
    json(
        StatusCode::GONE,
        &json!({ "error": { "code": "claude_cli_removed", "message": "Build and roll out the Go slot worker instead" } }),
    )
}
