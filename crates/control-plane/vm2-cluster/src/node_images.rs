//! Slot images on nodes (`cluster/placement.mjs:136-357`, docker-remote.mjs image calls):
//! one build job per node + kernel (+ runtime), the warm-up of every catalog kernel when a
//! node's link turns ready, and the removal of stale tags once every kernel is current.
//!
//! Job log lines, Engine requests and their order are Node's (golden `images.json`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::watch;
use vm2_slot::docker_engine::{DockerConnector, Engine, encode_uri_component};
use vm2_slot::env::SlotEnv;

use crate::docker_ssh::SshDockerConnector;
use crate::docker_stream::{NdjsonProgress, docker_message, exchange};
use crate::error::{ClusterError, ClusterResult};
use crate::gate::list_images;
use crate::slot_image::{
    DigestCache, SlotImageSpec, SlotPayloadSource, slot_image_action, slot_image_spec,
    spawn_build_context,
};
use crate::ssh::text::js_slice_tail;

pub const IMAGE_LOG_MAX: usize = 64 * 1024;
const BUILD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const PULL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

pub type NodeEngine = Engine<SshDockerConnector>;

fn engine_err(e: vm2_slot::docker_engine::EngineError) -> ClusterError {
    ClusterError::new(e.status, e.code, e.message)
}

/// `imagePresent(connect, ref)`.
pub async fn image_present<C: DockerConnector>(
    docker: &Engine<C>,
    reference: &str,
) -> ClusterResult<bool> {
    let path = format!("/images/{}/json", encode_uri_component(reference));
    let res = docker
        .request("GET", &path, None, Duration::from_millis(15_000))
        .await
        .map_err(engine_err)?;
    match res.status {
        404 => Ok(false),
        200 => Ok(true),
        _ => Err(ClusterError::new(
            502,
            "docker_api_error",
            vm2_slot::docker_engine::docker_message(&res),
        )),
    }
}

/// `pullImage(connect, image, { onLog })`.
pub async fn pull_image<C: DockerConnector>(
    docker: &Engine<C>,
    image: &str,
    on_log: &mut (dyn FnMut(String) + Send),
) -> ClusterResult<()> {
    let path = format!("/images/create?fromImage={}", encode_uri_component(image));
    let mut progress = NdjsonProgress::new(false, on_log);
    let res = exchange(
        docker.connector(),
        "POST",
        &path,
        None,
        PULL_TIMEOUT,
        &mut |c| progress.push(c),
    )
    .await?;
    if res.status != 200 {
        return Err(ClusterError::new(
            502,
            "docker_pull_failed",
            docker_message(res.status, &res.body),
        ));
    }
    if let Some(e) = progress.stream_error {
        return Err(ClusterError::new(
            502,
            "docker_pull_failed",
            format!("拉取镜像失败：{e}"),
        ));
    }
    Ok(())
}

/// `ensureImage(connect, ref, { onLog })` → `present` / `pulled`.
pub async fn ensure_image<C: DockerConnector>(
    docker: &Engine<C>,
    reference: &str,
    on_log: &mut (dyn FnMut(String) + Send),
) -> ClusterResult<&'static str> {
    if image_present(docker, reference).await? {
        return Ok("present");
    }
    pull_image(docker, reference, on_log).await?;
    if !image_present(docker, reference).await? {
        return Err(ClusterError::new(
            502,
            "docker_pull_failed",
            format!("节点拉取后仍没有镜像 {reference}"),
        ));
    }
    Ok("pulled")
}

/// `buildImage(connect, { tag, context, onLog })`.
pub async fn build_image<C: DockerConnector>(
    docker: &Engine<C>,
    tag: &str,
    context: tokio::sync::mpsc::Receiver<ClusterResult<Vec<u8>>>,
    on_log: &mut (dyn FnMut(String) + Send),
) -> ClusterResult<()> {
    let path = format!("/build?t={}&rm=1&forcerm=1", encode_uri_component(tag));
    let mut progress = NdjsonProgress::new(true, on_log);
    let res = exchange(
        docker.connector(),
        "POST",
        &path,
        Some(("application/x-tar", context)),
        BUILD_TIMEOUT,
        &mut |c| progress.push(c),
    )
    .await?;
    if res.status != 200 {
        return Err(ClusterError::new(
            502,
            "docker_build_failed",
            docker_message(res.status, &res.body),
        ));
    }
    if let Some(e) = progress.stream_error {
        return Err(ClusterError::new(
            502,
            "docker_build_failed",
            format!("构建失败：{e}"),
        ));
    }
    Ok(())
}

/// `removeImageTag(connect, ref)`: untag without force; `false` on 404 / 409 (still used).
pub async fn remove_image_tag(docker: &NodeEngine, reference: &str) -> ClusterResult<bool> {
    let path = format!("/images/{}", encode_uri_component(reference));
    let res = docker
        .request("DELETE", &path, None, Duration::from_millis(60_000))
        .await
        .map_err(engine_err)?;
    match res.status {
        200 => Ok(true),
        404 | 409 => Ok(false),
        _ => Err(ClusterError::new(
            502,
            "docker_api_error",
            vm2_slot::docker_engine::docker_message(&res),
        )),
    }
}

/// `pruneStaleSlotImages(nodeId, current)`: untag the node's slot images that are not
/// `current`, only in the repos of `current`; KVM images and other repos are never touched.
pub async fn prune_stale_slot_images(
    docker: &NodeEngine,
    current: &[String],
) -> ClusterResult<Vec<String>> {
    let repo_of = |r: &str| match r.rfind(':') {
        Some(i) => r[..i].to_string(),
        None => String::new(),
    };
    let repos: Vec<String> = current.iter().map(|r| repo_of(r)).collect();
    let mut removed = Vec::new();
    for image in list_images(docker, Duration::from_millis(30_000)).await? {
        let tags: Vec<String> = image
            .get("RepoTags")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        for tag in tags {
            if !repos.contains(&repo_of(&tag)) || current.contains(&tag) {
                continue;
            }
            if remove_image_tag(docker, &tag).await? {
                removed.push(tag);
            }
        }
    }
    Ok(removed)
}

// ---- build jobs ---------------------------------------------------------------------------------

/// The job object the panel polls (`{ status, ref, kernel, log, started_at, finished_at }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageJob {
    pub status: String,
    pub reference: String,
    pub kernel: String,
    pub log: String,
    pub started_at: String,
    pub finished_at: Option<String>,
}

impl ImageJob {
    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status, "ref": self.reference, "kernel": self.kernel, "log": self.log,
            "started_at": self.started_at, "finished_at": self.finished_at,
        })
    }

    /// `append(text)`: newline-terminated, last 64 KiB (UTF-16 units) kept.
    fn append(&mut self, text: &str) {
        let nl = if text.ends_with('\n') { "" } else { "\n" };
        self.log = js_slice_tail(&format!("{}{text}{nl}", self.log), IMAGE_LOG_MAX);
    }
}

/// What a build needs from the rest of vm2d.
pub trait ImageHost: Send + Sync {
    /// The node's Docker (`sshDocker(clusterManager().client(nodeId))`).
    fn docker(&self, node_id: &str) -> ClusterResult<NodeEngine>;
    fn now_ms(&self) -> i64;
}

/// `imageJobKey(nodeId, kernel, runtime)`.
pub fn image_job_key(node_id: &str, kernel: &str, runtime: &str) -> String {
    if runtime == "kvm" {
        format!("{node_id}:{kernel}:kvm")
    } else {
        format!("{node_id}:{kernel}")
    }
}

/// `runtimeKind({ runtime_type })` for a build request.
pub fn image_runtime_kind(runtime: Option<&str>) -> &'static str {
    match runtime.map(|r| r.trim().to_ascii_lowercase()) {
        Some(r) if r == "kvm" => "kvm",
        _ => "docker",
    }
}

struct Entry {
    job: Arc<Mutex<ImageJob>>,
    done: watch::Receiver<bool>,
}

/// `imageJobs` + `startSlotImageBuild` / `awaitSlotImageBuild` / `slotImageJob` /
/// `nodeImageBuildRunning`.
pub struct SlotImageJobs {
    pub source: Arc<dyn SlotPayloadSource>,
    pub host: Arc<dyn ImageHost>,
    pub env: SlotEnv,
    pub digests: DigestCache,
    jobs: Mutex<HashMap<String, Entry>>,
}

/// A handle on one job: the current view and its completion.
#[derive(Clone)]
pub struct JobHandle {
    job: Arc<Mutex<ImageJob>>,
    done: watch::Receiver<bool>,
}

impl JobHandle {
    pub fn view(&self) -> ImageJob {
        self.job.lock().clone()
    }

    /// `awaitSlotImageBuild(job)`: resolves when the job is no longer running.
    pub async fn wait(mut self) -> ImageJob {
        let _ = self.done.wait_for(|d| *d).await;
        self.view()
    }
}

impl SlotImageJobs {
    pub fn new(
        source: Arc<dyn SlotPayloadSource>,
        host: Arc<dyn ImageHost>,
        env: SlotEnv,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            host,
            env,
            digests: DigestCache::default(),
            jobs: Mutex::new(HashMap::new()),
        })
    }

    /// `slotImageSpec(projectRoot, kernel, { runtime })`.
    pub fn spec(&self, kernel: &str, runtime: &str) -> ClusterResult<SlotImageSpec> {
        slot_image_spec(&*self.source, &self.digests, kernel, runtime, &self.env)
    }

    /// `slotImageJob(nodeId, kernel, runtime)`.
    pub fn job(&self, node_id: &str, kernel: &str, runtime: Option<&str>) -> Option<ImageJob> {
        let key = image_job_key(node_id, kernel, image_runtime_kind(runtime));
        self.jobs.lock().get(&key).map(|e| e.job.lock().clone())
    }

    /// `nodeImageBuildRunning(nodeId)` (node edit refuses while one runs).
    pub fn build_running(&self, node_id: &str) -> bool {
        let prefix = format!("{node_id}:");
        self.jobs
            .lock()
            .iter()
            .any(|(k, e)| k.starts_with(&prefix) && e.job.lock().status == "running")
    }

    /// `startSlotImageBuild(nodeId, kernel, { runtime })`: one job per node + kernel; a
    /// second call while it runs returns the running job. Spec errors (unknown kernel,
    /// payload missing) are returned before any job exists, like Node's synchronous throw.
    pub fn start(
        self: &Arc<Self>,
        node_id: &str,
        kernel: &str,
        runtime: &str,
    ) -> ClusterResult<JobHandle> {
        let kind = if runtime == "kvm" { "kvm" } else { "docker" };
        let key = image_job_key(node_id, kernel, kind);
        if let Some(e) = self.jobs.lock().get(&key) {
            if e.job.lock().status == "running" {
                return Ok(JobHandle {
                    job: e.job.clone(),
                    done: e.done.clone(),
                });
            }
        }
        let spec = Arc::new(self.spec(kernel, kind)?);
        let docker = self.host.docker(node_id)?;
        let now = self.host.now_ms();
        let job = Arc::new(Mutex::new(ImageJob {
            status: "running".into(),
            reference: spec.reference.clone(),
            kernel: kernel.into(),
            log: String::new(),
            started_at: vm2_slot::util::iso_from_ms(now),
            finished_at: None,
        }));
        let (tx, rx) = watch::channel(false);
        self.jobs.lock().insert(
            key,
            Entry {
                job: job.clone(),
                done: rx.clone(),
            },
        );
        job.lock()
            .append(&format!("检查节点是否已有 {}", spec.reference));
        let me = self.clone();
        let j = job.clone();
        tokio::spawn(async move {
            let r = run_build(&docker, &spec, &j, now).await;
            {
                let mut g = j.lock();
                match r {
                    Ok(()) => {}
                    Err(e) => {
                        g.status = "failed".into();
                        g.append(&format!("失败：{}", e.message));
                    }
                }
                g.finished_at = Some(vm2_slot::util::iso_from_ms(me.host.now_ms()));
            }
            let _ = tx.send(true);
        });
        Ok(JobHandle { job, done: rx })
    }
}

async fn run_build(
    docker: &NodeEngine,
    spec: &Arc<SlotImageSpec>,
    job: &Arc<Mutex<ImageJob>>,
    now_ms: i64,
) -> ClusterResult<()> {
    let append = |t: &str| job.lock().append(t);
    let slot_present = image_present(docker, &spec.reference).await?;
    if slot_image_action(slot_present, true) == "skip" {
        append(&format!("节点已有 {}，跳过传输", spec.reference));
        job.lock().status = "done".into();
        return Ok(());
    }
    let base_had = image_present(docker, &spec.base).await?;
    if slot_image_action(false, base_had) == "pull-base" {
        append(&format!("节点拉取云端系统 {}", spec.base));
        let mut log = |t: String| job.lock().append(&t);
        ensure_image(docker, &spec.base, &mut log).await?;
    } else {
        append(&format!("节点已有云端系统 {}，不从母机传输", spec.base));
    }
    append("上传槽位程序层（不含系统镜像）");
    // Progress every 8 MiB of compressed context (the Transform counter after gzip).
    let mut inner = spawn_build_context(spec.clone(), (now_ms / 1000).max(0) as u64);
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let counter_job = job.clone();
    tokio::spawn(async move {
        let mut sent: u64 = 0;
        let mut reported: u64 = 0;
        while let Some(piece) = inner.recv().await {
            if let Ok(p) = &piece {
                sent += p.len() as u64;
                if sent - reported >= 8 << 20 {
                    reported = sent;
                    counter_job.lock().append(&format!(
                        "上传构建上下文 {} MiB",
                        (sent as f64 / (1024.0 * 1024.0)).round()
                    ));
                }
            }
            if tx.send(piece).await.is_err() {
                return;
            }
        }
    });
    let mut log = |t: String| job.lock().append(&t);
    build_image(docker, &spec.reference, rx, &mut log).await?;
    let mut g = job.lock();
    g.status = "done".into();
    g.append("完成");
    Ok(())
}

// ---- warm-up ------------------------------------------------------------------------------------

/// One kernel's outcome (`{ kernel, status, ref, built }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarmResult {
    pub kernel: String,
    pub status: String,
    pub reference: Option<String>,
    pub built: bool,
}

/// What the warm-up reads from the manager and routing.
pub trait WarmHost: Send + Sync {
    /// `!bound || routing.cluster.slot_image_warm === false` → off.
    fn warm_enabled(&self) -> bool;
    /// `nodePlatform(nodeId)`.
    fn platform(&self, node_id: &str) -> String;
    /// `manager.health.get(nodeId)?.docker?.ok`: `None` = no health record yet.
    fn docker_ok(&self, node_id: &str) -> Option<bool>;
    /// `manager.linkReady(nodeId)`.
    fn link_ready(&self, node_id: &str) -> bool;
    /// `start(nodeId, kernel)` then `awaitSlotImageBuild` → the finished job.
    fn build<'a>(
        &'a self,
        node_id: &'a str,
        kernel: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<ImageJob>>;
    /// `prune(nodeId, refs)`.
    fn prune<'a>(
        &'a self,
        node_id: &'a str,
        current: Vec<String>,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Vec<String>>>;
    /// `logger.log` / `logger.warn` lines (tests record them).
    fn log(&self, warn: bool, line: String) {
        if warn {
            tracing::warn!(target: "cluster", "{line}");
        } else {
            tracing::info!(target: "cluster", "{line}");
        }
    }
}

/// `warmNodeSlotImages(nodeId, { kernels })` with Node's single flight per node.
#[derive(Default)]
pub struct Warmer {
    running: Mutex<HashMap<String, Arc<tokio::sync::OnceCell<Vec<WarmResult>>>>>,
}

/// `Object.keys(OS_CATALOG)`.
pub fn catalog_kernels() -> Vec<String> {
    CATALOG_KERNELS.iter().map(|k| k.to_string()).collect()
}

/// `Object.keys(OS_CATALOG)` (vm/os-catalog.mjs; the `debian-13` alias is not enumerable).
pub const CATALOG_KERNELS: [&str; 5] = [
    "ubuntu-24.04",
    "debian-12",
    "crag-debian13",
    "archlinux",
    "fedora-41",
];

impl Warmer {
    pub async fn warm(
        &self,
        host: &dyn WarmHost,
        node_id: &str,
        kernels: &[String],
    ) -> Vec<WarmResult> {
        let running = self.running.lock().get(node_id).cloned();
        if let Some(cell) = running {
            // Join the run in progress (its init is the one that executes).
            return cell
                .get_or_init(|| warm_run(host, node_id, kernels))
                .await
                .clone();
        }
        if !host.warm_enabled() || host.platform(node_id) != "linux" {
            return Vec::new();
        }
        if host.docker_ok(node_id) == Some(false) {
            return Vec::new();
        }
        let cell = Arc::new(tokio::sync::OnceCell::new());
        self.running
            .lock()
            .insert(node_id.to_string(), cell.clone());
        let out = cell
            .get_or_init(|| warm_run(host, node_id, kernels))
            .await
            .clone();
        self.running.lock().remove(node_id);
        out
    }
}

async fn warm_run(host: &dyn WarmHost, node_id: &str, kernels: &[String]) -> Vec<WarmResult> {
    let mut results = Vec::new();
    for kernel in kernels {
        let job = match host.build(node_id, kernel).await {
            Ok(j) => j,
            Err(e) => ImageJob {
                status: "failed".into(),
                reference: String::new(),
                kernel: kernel.clone(),
                log: e.message,
                started_at: String::new(),
                finished_at: None,
            },
        };
        let built = job.status == "done" && !job.log.contains("跳过传输");
        let reference = (!job.reference.is_empty()).then(|| job.reference.clone());
        results.push(WarmResult {
            kernel: kernel.clone(),
            status: job.status.clone(),
            reference: reference.clone(),
            built,
        });
        if job.status != "done" {
            let last = crate::ssh::text::js_trim(&job.log)
                .split('\n')
                .next_back()
                .unwrap_or("")
                .to_string();
            host.log(
                true,
                format!("[cluster] slot image warm {node_id} {kernel} failed: {last}"),
            );
            // Link gone: the remaining kernels would fail the same way; the next ready retries.
            if !host.link_ready(node_id) {
                break;
            }
        } else if built {
            host.log(
                false,
                json!({"event": "slot-image-warm", "node": node_id, "kernel": kernel, "ref": reference})
                    .to_string(),
            );
        }
    }
    // Old tags only go once every warmed kernel has its current image: never leave a node with none.
    if results.len() == kernels.len()
        && results
            .iter()
            .all(|r| r.status == "done" && r.reference.is_some())
    {
        let refs: Vec<String> = results.iter().filter_map(|r| r.reference.clone()).collect();
        match host.prune(node_id, refs).await {
            Ok(removed) => {
                if !removed.is_empty() {
                    host.log(
                        false,
                        json!({"event": "slot-image-prune", "node": node_id, "removed": removed})
                            .to_string(),
                    );
                }
            }
            Err(e) => host.log(
                true,
                format!("[cluster] slot image prune {node_id} failed: {}", e.message),
            ),
        }
    }
    results
}

// ---- manager glue -------------------------------------------------------------------------------

/// [`ImageHost`] over the cluster manager (node Docker on the ready link).
pub struct ManagerImageHost(pub Arc<crate::manager::ClusterManager>);

impl ImageHost for ManagerImageHost {
    fn docker(&self, node_id: &str) -> ClusterResult<NodeEngine> {
        let conn = self.0.conn(node_id)?;
        Ok(crate::docker_ssh::node_engine(&conn, ""))
    }
    fn now_ms(&self) -> i64 {
        use vm2_slot::util::Clock;
        vm2_slot::util::SystemClock.now_ms()
    }
}

/// `warmNodeSlotImages` wired to the manager and the build jobs (the placement binding).
pub struct ManagerWarmHost {
    pub mgr: Arc<crate::manager::ClusterManager>,
    pub jobs: Arc<SlotImageJobs>,
    /// `routing.cluster.slot_image_warm !== false`.
    pub warm_enabled: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl WarmHost for ManagerWarmHost {
    fn warm_enabled(&self) -> bool {
        (self.warm_enabled)()
    }
    fn platform(&self, node_id: &str) -> String {
        self.mgr.cached_platform(node_id)
    }
    fn docker_ok(&self, node_id: &str) -> Option<bool> {
        self.mgr
            .health_of(node_id)
            .map(|h| h.docker.get("ok").and_then(Value::as_bool) == Some(true))
    }
    fn link_ready(&self, node_id: &str) -> bool {
        self.mgr.link_ready(node_id)
    }
    fn build<'a>(
        &'a self,
        node_id: &'a str,
        kernel: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<ImageJob>> {
        Box::pin(async move { Ok(self.jobs.start(node_id, kernel, "docker")?.wait().await) })
    }
    fn prune<'a>(
        &'a self,
        node_id: &'a str,
        current: Vec<String>,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<Vec<String>>> {
        Box::pin(async move {
            let docker = ManagerImageHost(self.mgr.clone()).docker(node_id)?;
            prune_stale_slot_images(&docker, &current).await
        })
    }
}
