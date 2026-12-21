//! Online GitHub release & changelog checker, Docker Compose one-click host self-upgrade
//! (`GitHubReleaseSource`), and live Redis L2 cache metrics provider
//! (`GatewayCacheMetricsProvider`) for `/api/panel/database/metrics`.
//!
//! - `GitHubReleaseSource` implements `vm2_panel::handlers::release::ReleaseSource`, matching
//!   `legacy/node/src/lib/admin/release.mjs` (`fetchLatestRelease` with 5-minute TTL cache and 8s
//!   timeout, plus `hostUpgradeDeployment`, `readHostUpgradeStatus`, and `startHostUpgrade`).
//! - `GatewayCacheMetricsProvider` implements `vm2_panel::swr::CacheMetricsProvider`, merging
//!   `gateway_store.cache.metrics_snapshot(true)` + live `ping_redis()` with `PanelCache` SWR
//!   counters so `GET /api/panel/database/metrics` reports authoritative Redis L2 status/counters.

use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use vm2_panel::handlers::release::{
    GITHUB_REPO, LatestRelease, ReleaseSource, UpgradeStart, is_release_tag, normalize_tag,
    normalize_version,
};
use vm2_panel::swr::CacheMetricsProvider;

const DEFAULT_CACHE_MS: u64 = 5 * 60 * 1000;
const GITHUB_TIMEOUT_MS: u64 = 8_000;
const DOCKER_INSPECT_TIMEOUT_MS: u64 = 8_000;
const DOCKER_RM_TIMEOUT_MS: u64 = 8_000;
const DOCKER_RUN_TIMEOUT_MS: u64 = 120_000;
const MAX_DOCKER_OUTPUT_BYTES: usize = 1024 * 1024;
const DOCKER_SOCK: &str = concat!("/var", "/run", "/docker.sock");
const HELPER_IMAGE: &str = "docker:27-cli";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn normalize_arch(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "amd64" | "x86_64" | "x64" => "amd64",
        "arm64" | "aarch64" => "arm64",
        _ => "",
    }
}

fn is_valid_compose_project(project: &str) -> bool {
    let mut bytes = project.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn which_executable(cmd: &str, path_env: Option<&str>) -> Option<PathBuf> {
    if cmd.contains(std::path::MAIN_SEPARATOR) || cmd.contains('/') {
        let p = PathBuf::from(cmd);
        return is_executable_file(&p).then_some(p);
    }
    let env_owned;
    let raw_path = match path_env {
        Some(p) => p,
        None => {
            env_owned = std::env::var("PATH").unwrap_or_default();
            &env_owned
        }
    };
    let mut dirs: Vec<PathBuf> = std::env::split_paths(raw_path)
        .filter(|d| !d.as_os_str().is_empty())
        .collect();
    for fallback in ["/usr/local/bin", "/usr/bin", "/bin"] {
        dirs.push(PathBuf::from(fallback));
    }
    let mut seen = HashSet::new();
    for dir in dirs {
        if !seen.insert(dir.clone()) {
            continue;
        }
        let candidate = dir.join(cmd);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn system_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is a valid writable byte buffer of length 256.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
        if rc == 0 {
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..len]) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_owned();
                }
            }
        }
    }
    std::env::var("HOSTNAME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
}

async fn exec_docker(
    docker_bin: &Path,
    args: &[String],
    timeout: Duration,
) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(docker_bin);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| "docker command timed out".to_owned())?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("docker exited with {}", output.status)
        } else {
            stderr
        });
    }
    if output.stdout.len() > MAX_DOCKER_OUTPUT_BYTES {
        return Err("docker output exceeded 1 MiB buffer".to_owned());
    }
    String::from_utf8(output.stdout).map_err(|e| e.to_string())
}

async fn inspect_container(docker_bin: &Path, name: &str) -> Result<Value, String> {
    let args = vec![
        "inspect".to_owned(),
        "--format".to_owned(),
        "{{json .}}".to_owned(),
        name.to_owned(),
    ];
    let stdout = exec_docker(
        docker_bin,
        &args,
        Duration::from_millis(DOCKER_INSPECT_TIMEOUT_MS),
    )
    .await?;
    serde_json::from_str::<Value>(&stdout).map_err(|e| e.to_string())
}

struct HostUpgradeDeployment {
    root: String,
    project: String,
    files: Vec<String>,
    container: String,
    id: String,
    helper: String,
    docker_bin: PathBuf,
}

impl HostUpgradeDeployment {
    fn helper_args(&self, target: &str, host_arch: &str, upgrade_script: String) -> Vec<String> {
        let mut run_args: Vec<String> = vec![
            "run".to_owned(),
            // The slot runtime may set DOCKER_DEFAULT_PLATFORM=linux/amd64 even
            // on ARM hosts. Use the same host arch as panel-upgrade.sh.
            "--platform".to_owned(),
            format!("linux/{host_arch}"),
            "--detach".to_owned(),
            "--name".to_owned(),
            self.helper.clone(),
            "--label".to_owned(),
            format!("vm2api.upgrade.target={target}"),
            "-v".to_owned(),
            format!("{}:{}", self.root, self.root),
            "-v".to_owned(),
            format!("{DOCKER_SOCK}:{DOCKER_SOCK}"),
            "-w".to_owned(),
            self.root.clone(),
            HELPER_IMAGE.to_owned(),
            "sh".to_owned(),
            "-c".to_owned(),
            upgrade_script,
            "panel-upgrade".to_owned(),
            self.root.clone(),
            self.project.clone(),
            self.container.clone(),
            self.id.clone(),
            target.to_owned(),
            host_arch.to_owned(),
        ];
        run_args.extend(self.files.iter().cloned());
        run_args
    }
}

#[derive(Default)]
struct ReleaseCache {
    at_ms: u64,
    value: Option<Value>,
    error: Option<String>,
}

/// Online GitHub Releases checker (`legacy/node/src/lib/admin/release.mjs` `fetchLatestRelease`)
/// with 5-minute TTL cache and Docker Compose host one-click self-upgrade (`hostUpgradeDeployment`,
/// `readHostUpgradeStatus`, `startHostUpgrade`).
pub struct GitHubReleaseSource {
    client: Client,
    api_url: String,
    github_token: Option<String>,
    project_root: PathBuf,
    container_name: Option<String>,
    docker_bin_override: Option<String>,
    docker_sock: PathBuf,
    containerized_override: Option<bool>,
    hostname_override: Option<String>,
    path_env: Option<String>,
    host_arch: String,
    cache: Mutex<ReleaseCache>,
}

impl GitHubReleaseSource {
    pub fn from_env(env: &vm2_core::EnvMap, project_root: PathBuf) -> Arc<Self> {
        let api_url = env
            .get("VM2API_RELEASE_API_URL")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest")
            });
        let github_token = env
            .get("GITHUB_TOKEN")
            .or_else(|| env.get("VM2API_GITHUB_TOKEN"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let container_name = env
            .get("VM2API_CONTAINER_NAME")
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let docker_bin_override = env
            .get("VM2API_DOCKER_BIN")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let docker_sock = env
            .get("VM2API_DOCKER_SOCK")
            .or_else(|| env.get("VM2D_DOCKER_SOCKET"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DOCKER_SOCK));
        let containerized_override = env
            .get("VM2API_UPGRADE_CONTAINERIZED")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| match s.to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" => Some(true),
                "0" | "false" | "no" => Some(false),
                _ => None,
            });
        let hostname_override = env
            .get("VM2API_UPGRADE_HOSTNAME")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let path_env = env.get("PATH").map(str::to_owned);
        let host_arch = env
            .get("VM2API_UPGRADE_ARCH")
            .map(normalize_arch)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| normalize_arch(std::env::consts::ARCH))
            .to_owned();
        let client = Client::builder()
            .timeout(Duration::from_millis(GITHUB_TIMEOUT_MS))
            .build()
            .unwrap_or_else(|_| Client::new());
        Arc::new(Self {
            client,
            api_url,
            github_token,
            project_root,
            container_name,
            docker_bin_override,
            docker_sock,
            containerized_override,
            hostname_override,
            path_env,
            host_arch,
            cache: Mutex::new(ReleaseCache::default()),
        })
    }

    fn is_containerized(&self) -> bool {
        if let Some(v) = self.containerized_override {
            return v;
        }
        Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists()
    }

    fn resolve_docker_bin(&self) -> Option<PathBuf> {
        let cmd = self.docker_bin_override.as_deref().unwrap_or("docker");
        which_executable(cmd, self.path_env.as_deref())
    }

    fn resolve_hostname(&self) -> String {
        self.hostname_override
            .clone()
            .unwrap_or_else(system_hostname)
    }

    /// `hostUpgradeDeployment` (`legacy/node/src/lib/admin/release.mjs:405-450`).
    async fn host_upgrade_deployment(&self) -> Option<HostUpgradeDeployment> {
        if !self.is_containerized() || !self.docker_sock.exists() {
            return None;
        }
        let docker_bin = self.resolve_docker_bin()?;
        let hostname = self.resolve_hostname();
        let mut names: Vec<String> = Vec::with_capacity(2);
        if !hostname.is_empty() {
            names.push(hostname.clone());
        }
        if let Some(ref cname) = self.container_name {
            if !cname.is_empty() && !names.iter().any(|existing| existing == cname) {
                names.push(cname.clone());
            }
        }
        for name in names {
            let Ok(container) = inspect_container(&docker_bin, &name).await else {
                continue;
            };
            let running = container.pointer("/State/Running") == Some(&Value::Bool(true));
            let Some(id) = container
                .get("Id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let cfg_hostname = container
                .pointer("/Config/Hostname")
                .and_then(Value::as_str)
                .unwrap_or("");
            let labels = container
                .pointer("/Config/Labels")
                .and_then(Value::as_object);
            let service = labels
                .and_then(|l| l.get("com.docker.compose.service"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let project = labels
                .and_then(|l| l.get("com.docker.compose.project"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let root = labels
                .and_then(|l| l.get("com.docker.compose.project.working_dir"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let files: Vec<String> = labels
                .and_then(|l| l.get("com.docker.compose.project.config_files"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .split(',')
                .map(str::trim)
                .filter(|f| !f.is_empty())
                .map(str::to_owned)
                .collect();
            let root_prefix = format!("{root}/");
            if !running
                || cfg_hostname != hostname
                || service != "vm2api"
                || !is_valid_compose_project(project)
                || !Path::new(root).is_absolute()
                || files.is_empty()
                || files.iter().any(|f| !f.starts_with(&root_prefix))
            {
                continue;
            }
            let raw_name = container
                .get("Name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(name.as_str());
            let clean_name = raw_name.strip_prefix('/').unwrap_or(raw_name).to_owned();
            return Some(HostUpgradeDeployment {
                root: root.to_owned(),
                project: project.to_owned(),
                files,
                container: clean_name,
                id: id.to_owned(),
                helper: format!("vm2api-upgrade-{project}"),
                docker_bin,
            });
        }
        None
    }

    /// `readHostUpgradeStatus` (`legacy/node/src/lib/admin/release.mjs:452-472`).
    async fn read_upgrade_status_for(&self, deployment: &HostUpgradeDeployment) -> Option<Value> {
        let container = inspect_container(&deployment.docker_bin, &deployment.helper)
            .await
            .ok()?;
        let target = container
            .get("Config")
            .and_then(|c| c.get("Labels"))
            .and_then(|l| l.get("vm2api.upgrade.target"))
            .and_then(Value::as_str)?;
        if !is_release_tag(target) {
            return None;
        }
        let state_obj = container.get("State").and_then(Value::as_object);
        let status = state_obj
            .and_then(|s| s.get("Status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let exited = status == "exited";
        let exit_code_val = state_obj
            .and_then(|s| s.get("ExitCode"))
            .cloned()
            .unwrap_or(Value::Null);
        let state = if exited {
            if exit_code_val.as_i64() == Some(0) {
                "succeeded"
            } else {
                "failed"
            }
        } else {
            "running"
        };
        let exit_code = if exited { exit_code_val } else { Value::Null };
        Some(json!({
            "state": state,
            "target": target,
            "exit_code": exit_code,
            "log_command": format!("docker logs {}", deployment.helper),
        }))
    }

    /// `publicRelease(payload)` (`legacy/node/src/lib/admin/release.mjs:249-262`).
    fn public_release(payload: &Value) -> Option<Value> {
        let obj = payload.as_object()?;
        let tag_raw = obj
            .get("tag_name")
            .or_else(|| obj.get("tag"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let version = normalize_version(tag_raw);
        if version.is_empty() {
            return None;
        }
        let tag = normalize_tag(&version);
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("vm2api {version}"));
        let html_url = obj
            .get("html_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("https://github.com/{GITHUB_REPO}/releases/tag/{tag}"));
        let published_at = obj
            .get("published_at")
            .or_else(|| obj.get("created_at"))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null);
        let notes = obj
            .get("body")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        Some(json!({
            "version": version,
            "tag": tag,
            "name": name,
            "html_url": html_url,
            "published_at": published_at,
            "notes": notes,
        }))
    }
}

#[async_trait]
impl ReleaseSource for GitHubReleaseSource {
    async fn latest(&self, cache_ms: Option<u64>) -> LatestRelease {
        let ttl = cache_ms.unwrap_or(DEFAULT_CACHE_MS);
        let ts = now_ms();
        {
            let guard = self.cache.lock().await;
            if guard.value.is_some()
                && guard.error.is_none()
                && ttl > 0
                && ts.saturating_sub(guard.at_ms) < ttl
            {
                return LatestRelease {
                    release: guard.value.clone(),
                    error: None,
                };
            }
        }

        let mut req = self
            .client
            .get(&self.api_url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "vm2api-release-check")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(ref token) = self.github_token {
            req = req.header("Authorization", format!("Bearer {token}"));
        }

        let outcome = match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                if !status.is_success() {
                    Err(format!("github_http_{}", status.as_u16()))
                } else {
                    match resp.json::<Value>().await {
                        Ok(payload) => match Self::public_release(&payload) {
                            Some(release) => Ok(release),
                            None => Err("github_empty".to_owned()),
                        },
                        Err(e) => Err(e.to_string()),
                    }
                }
            }
            Err(e) => Err(e.to_string()),
        };

        let mut guard = self.cache.lock().await;
        match outcome {
            Ok(release) => {
                guard.at_ms = now_ms();
                guard.value = Some(release.clone());
                guard.error = None;
                LatestRelease {
                    release: Some(release),
                    error: None,
                }
            }
            Err(err) => {
                guard.at_ms = 0;
                guard.error = Some(err.clone());
                LatestRelease {
                    release: guard.value.clone(),
                    error: Some(err),
                }
            }
        }
    }

    async fn upgrade_status(&self) -> Option<Value> {
        let deployment = self.host_upgrade_deployment().await?;
        self.read_upgrade_status_for(&deployment).await
    }

    async fn start_upgrade(&self, target: &str, _command: &str) -> UpgradeStart {
        if self.host_arch.is_empty() {
            tracing::warn!("[release] unsupported host architecture for panel self-upgrade");
            return UpgradeStart::Failed;
        }
        let Some(deployment) = self.host_upgrade_deployment().await else {
            return UpgradeStart::NoDeployment;
        };
        let previous = self.read_upgrade_status_for(&deployment).await;
        if let Some(prev) = previous.as_ref() {
            if prev.get("state").and_then(Value::as_str) == Some("running") {
                return UpgradeStart::InProgress(prev.clone());
            }
        }
        let script_path = self.project_root.join("scripts").join("panel-upgrade.sh");
        let upgrade_script = match std::fs::read_to_string(&script_path) {
            Ok(script) if !script.trim().is_empty() => script,
            Ok(_) => {
                tracing::warn!(
                    path = %script_path.display(),
                    "[release] panel-upgrade.sh is empty"
                );
                return UpgradeStart::Failed;
            }
            Err(err) => {
                tracing::warn!(
                    path = %script_path.display(),
                    error = %err,
                    "[release] failed to read panel-upgrade.sh"
                );
                return UpgradeStart::Failed;
            }
        };
        if previous.is_some() {
            let rm_args = vec!["rm".to_owned(), deployment.helper.clone()];
            if let Err(err) = exec_docker(
                &deployment.docker_bin,
                &rm_args,
                Duration::from_millis(DOCKER_RM_TIMEOUT_MS),
            )
            .await
            {
                tracing::warn!(
                    helper = %deployment.helper,
                    error = %err,
                    "[release] failed to remove exited upgrade helper"
                );
                return UpgradeStart::Failed;
            }
        }
        let run_args = deployment.helper_args(target, &self.host_arch, upgrade_script);
        if let Err(err) = exec_docker(
            &deployment.docker_bin,
            &run_args,
            Duration::from_millis(DOCKER_RUN_TIMEOUT_MS),
        )
        .await
        {
            tracing::warn!(
                helper = %deployment.helper,
                target = %target,
                error = %err,
                "[release] failed to launch Docker upgrade helper"
            );
            return UpgradeStart::Failed;
        }
        UpgradeStart::Started {
            helper: deployment.helper,
        }
    }
}

/// Live cache metrics provider reading `GatewayCache` (single or dual Redis L2) and merging
/// `PanelCache` SWR metrics for `GET /api/panel/database/metrics`.
pub struct GatewayCacheMetricsProvider {
    pub cache: Arc<gateway_store::GatewayCache>,
    pub pg_notify_active: bool,
}

#[async_trait]
impl CacheMetricsProvider for GatewayCacheMetricsProvider {
    async fn metrics(&self, panel_metrics: &Value) -> Value {
        let ping = self.cache.ping_redis().await;
        let mut out = match self.cache.metrics_snapshot(self.pg_notify_active) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        if let Some((ok, ms)) = ping {
            out.insert("redis_ping_ok".into(), Value::Bool(ok));
            out.insert(
                "redis_ping_ms".into(),
                ms.map(Value::from).unwrap_or(Value::Null),
            );
        }
        if let Some(pm) = panel_metrics.as_object() {
            for k in ["singleflight_coalesced", "swr_stale_hits", "swr_refreshes"] {
                if let Some(v) = pm.get(k) {
                    out.insert(k.into(), v.clone());
                }
            }
            if let Some(panel_l1) = pm.get("l1") {
                out.insert("panel_l1".into(), panel_l1.clone());
            }
        }
        Value::Object(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_helper_uses_host_platform_and_preserves_script_arguments() {
        let deployment = HostUpgradeDeployment {
            root: "/app".into(),
            project: "example".into(),
            files: vec!["compose.yml".into(), "override.yml".into()],
            container: "service".into(),
            id: "previous".into(),
            helper: "vm2api-upgrade-example".into(),
            docker_bin: "docker".into(),
        };
        for (raw, arch) in [("aarch64", "arm64"), ("x86_64", "amd64")] {
            let args = deployment.helper_args("v2.0.1", normalize_arch(raw), "echo ok".into());
            let image = args.iter().position(|arg| arg == HELPER_IMAGE).unwrap();
            let platforms: Vec<_> = args[..image]
                .windows(2)
                .filter(|pair| pair[0] == "--platform")
                .map(|pair| &pair[1])
                .collect();
            assert_eq!(platforms, [&format!("linux/{arch}")]);
            assert_eq!(
                &args[image + 1..],
                [
                    "sh",
                    "-c",
                    "echo ok",
                    "panel-upgrade",
                    "/app",
                    "example",
                    "service",
                    "previous",
                    "v2.0.1",
                    arch,
                    "compose.yml",
                    "override.yml"
                ]
            );
        }
    }
}
