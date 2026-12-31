use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use vm2_slot::docker_engine::{
    DockerConnector, Engine, EngineError, UnixConnector, encode_uri_component,
};
use vm2_slot::json_bridge::to_serde;
use vm2_slot::util::{Clock, SystemClock, iso_from_ms, random_hex};

use crate::docker_ssh::SshDockerConnector;
use crate::error::{ClusterError, ClusterResult};
use crate::js::to_js;
use crate::local_status::{container_memory_used, join_all};
use crate::manager::ClusterManager;
use crate::node_containers::{
    CreateSpec, build_create_spec, container_logs, docker_info, docker_json,
};
use crate::node_images::ensure_image;
use crate::ssh::session::BoxIo;
use crate::ssh::text::js_trim;

mod kvm;

pub const LOCAL: &str = "local";
pub const LABEL_KIND: &str = "vm2api.machine";
const HELPER: &str = "helper";
pub const LABEL_ID: &str = "vm2api.machine.id";

const MIB: f64 = 1024.0 * 1024.0;
const LIST_TIMEOUT: Duration = Duration::from_secs(15);
const INSPECT_TIMEOUT: Duration = Duration::from_secs(8);
const USAGE_TIMEOUT: Duration = Duration::from_secs(6);
/// Keep below the node SSH bridge limit (6), which is shared with slots.
const PARALLEL: usize = 4;
const JOBS_KEPT: usize = 50;
const SETTLE: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 2000 });

fn engine_err(e: EngineError) -> ClusterError {
    ClusterError::new(e.status, e.code, e.message)
}

fn bad(code: &str, message: impl Into<String>) -> ClusterError {
    ClusterError::new(400, code, message)
}

#[derive(Clone)]
pub enum HostConnector {
    Local(UnixConnector),
    Node(SshDockerConnector),
}

impl DockerConnector for HostConnector {
    type Io = BoxIo;

    async fn connect(&self) -> Result<BoxIo, EngineError> {
        match self {
            Self::Local(c) => Ok(Box::new(c.connect().await?)),
            Self::Node(c) => c.connect().await,
        }
    }
}

pub type HostEngine = Engine<HostConnector>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HostTotals {
    pub cpus: f64,
    pub mem_bytes: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Size {
    pub cpus: Option<f64>,
    pub memory_mb: Option<f64>,
}

const DOCKER_MIN_CPUS: f64 = 0.1;
const DOCKER_MIN_MEMORY_MB: f64 = 64.0;

fn bounded(
    body: &Value,
    key: &str,
    what: &str,
    (min, max): (f64, f64),
    whole: bool,
) -> ClusterResult<Option<f64>> {
    let raw = match body.get(key) {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v,
    };
    let err = |m: String| bad("invalid_size", m);
    let n = raw
        .as_f64()
        .filter(|n| n.is_finite() && *n > 0.0 && !(whole && n.fract() != 0.0))
        .ok_or_else(|| {
            let kind = if whole {
                "正整数"
            } else {
                "大于 0 的数"
            };
            err(format!("{what}必须是{kind}"))
        })?;
    if n < min {
        return Err(err(format!("{what}太小，最少 {min}")));
    }
    if n > max {
        return Err(err(format!("{what}超过这台宿主机能给的上限（{max}）")));
    }
    Ok(Some(n))
}

pub fn docker_size(body: &Value, host: &HostTotals) -> ClusterResult<Size> {
    let max_mb = (host.mem_bytes / MIB).floor();
    Ok(Size {
        cpus: bounded(body, "cpus", "CPU ", (DOCKER_MIN_CPUS, host.cpus), false)?,
        memory_mb: bounded(
            body,
            "memory_mb",
            "内存（MB）",
            (DOCKER_MIN_MEMORY_MB, max_mb),
            true,
        )?,
    })
}

fn size_of(doc: &Value, kvm: bool) -> (Option<f64>, Option<f64>) {
    let limit = |key: &str| -> Option<f64> {
        let n = doc.get("HostConfig")?.get(key)?.as_f64();
        n.filter(|n| *n > 0.0)
    };
    let memory = limit("Memory");
    (
        limit("NanoCpus").map(|n| n / 1e9),
        if kvm {
            memory.map(kvm::guest_memory)
        } else {
            memory
        },
    )
}

fn check_current(body: &Value, now: &[(&str, Option<f64>)]) -> ClusterResult<()> {
    for (key, now) in now {
        let shown = match body.get("current").and_then(|c| c.get(*key)) {
            Some(Value::Null) => None,
            Some(Value::Number(n)) => n.as_f64(),
            _ => {
                return Err(bad(
                    "invalid_size",
                    format!("缺少 current.{key}：改之前看到的大小，没设上限填 null"),
                ));
            }
        };
        let same = match (shown, now) {
            (None, None) => true,
            (Some(a), Some(b)) => (a - b).abs() < 5e-10,
            _ => false,
        };
        if !same {
            return Err(ClusterError::new(
                409,
                "size_changed",
                "这台机器的大小已经变了，请刷新后再改",
            ));
        }
    }
    Ok(())
}

/// MemorySwap is memory + swap; set equal to Memory (no swap) because Docker rejects updating only one.
fn limits(size: &Size) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(c) = size.cpus {
        out.insert("NanoCpus".into(), json!((c * 1e9).round() as i64));
    }
    if let Some(m) = size.memory_mb {
        let bytes = (m * MIB) as i64;
        out.insert("Memory".into(), json!(bytes));
        out.insert("MemorySwap".into(), json!(bytes));
    }
    out
}

const SYSTEM_IMAGES: [&str; 12] = [
    "debian",
    "ubuntu",
    "alpine",
    "busybox",
    "centos",
    "rockylinux",
    "almalinux",
    "fedora",
    "archlinux",
    "amazonlinux",
    "oraclelinux",
    "leap",
];

fn image_name(image: &str) -> &str {
    let last = image.rsplit('/').next().unwrap_or(image);
    last.split([':', '@']).next().unwrap_or(last)
}

fn docker_spec(id: &str, body: &Value, size: &Size) -> ClusterResult<CreateSpec> {
    let mut spec = build_create_spec(body)?;
    let base = image_name(&spec.image).to_ascii_lowercase();
    if spec.name.is_none() {
        spec.name = Some(format!("{base}-{}", &id[..4]));
    }
    spec.body["Labels"] = json!({ LABEL_KIND: "docker", LABEL_ID: id });
    if spec.body.get("Cmd").is_none() && SYSTEM_IMAGES.contains(&base.as_str()) {
        spec.body["Cmd"] = json!(["tail", "-f", "/dev/null"]);
        // tail as PID 1 ignores SIGTERM; Init avoids waiting for the kill timeout on stop.
        spec.body["HostConfig"]["Init"] = json!(true);
    }
    for (k, v) in limits(size) {
        spec.body["HostConfig"][k] = v;
    }
    Ok(spec)
}

fn labels(doc: &Value) -> Option<&Map<String, Value>> {
    doc.pointer("/Config/Labels")
        .or_else(|| doc.get("Labels"))
        .and_then(Value::as_object)
}

fn label<'a>(doc: &'a Value, key: &str) -> Option<&'a str> {
    labels(doc)?.get(key)?.as_str()
}

fn is_machine(doc: &Value) -> bool {
    matches!(label(doc, LABEL_KIND), Some("docker" | "kvm"))
}

fn port_list(inspect: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let bindings = inspect
        .pointer("/HostConfig/PortBindings")
        .and_then(Value::as_object);
    for (container, hosts) in bindings.into_iter().flatten() {
        for h in hosts.as_array().into_iter().flatten() {
            let s = |k: &str| h.get(k).and_then(Value::as_str).unwrap_or("");
            let ip = match s("HostIp") {
                "" | "0.0.0.0" | "::" => String::new(),
                ip => format!("{ip}:"),
            };
            let port = s("HostPort");
            out.push((
                port.parse::<u32>().unwrap_or(0),
                format!("{ip}{port}:{container}"),
            ));
        }
    }
    out.sort();
    out.into_iter().map(|(_, text)| text).collect()
}

fn machine_view(row: &Value, inspect: Option<&Value>, disk: Option<f64>) -> Value {
    let text = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
    let name = row
        .pointer("/Names/0")
        .and_then(Value::as_str)
        .map(|n| n.trim_start_matches('/'));
    let created = row
        .get("Created")
        .and_then(Value::as_f64)
        .map(|s| iso_from_ms((s * 1000.0) as i64));
    let at = |p: &str| inspect.and_then(|d| d.pointer(p));
    let running = row.get("State").and_then(Value::as_str) == Some("running");
    let kvm = label(row, LABEL_KIND) == Some("kvm");
    let (cpus, memory) = inspect.map_or((None, None), |d| size_of(d, kvm));
    let mut ports = inspect.map(port_list);
    if let Some(p) = ports.as_mut().filter(|_| kvm) {
        p.retain(|p| !p.ends_with(":22/tcp"));
    }
    json!({
        "id": text("Id"),
        "machine_id": label(row, LABEL_ID),
        "kind": label(row, LABEL_KIND),
        "name": name,
        "image": text("Image"),
        "state": text("State"),
        "inspected": inspect.is_some(),
        "exit_code": if running { None } else { at("/State/ExitCode") },
        "created_at": created,
        "started_at": if running { at("/State/StartedAt") } else { None },
        "cpus": cpus,
        "memory": memory,
        "ports": ports,
        "restart": at("/HostConfig/RestartPolicy/Name"),
        "command": if kvm { None } else { at("/Config/Cmd") },
        "os": label(row, kvm::LABEL_OS),
        "disk_gb": disk,
        "ssh_port": inspect.filter(|_| kvm).and_then(kvm::ssh_port),
    })
}

fn cpu_cores(stats: &Value) -> Option<f64> {
    let n = |p: &str| stats.pointer(p).and_then(Value::as_f64);
    let cpu = n("/cpu_stats/cpu_usage/total_usage")? - n("/precpu_stats/cpu_usage/total_usage")?;
    let system = n("/cpu_stats/system_cpu_usage")? - n("/precpu_stats/system_cpu_usage")?;
    let online = n("/cpu_stats/online_cpus")?;
    (system > 0.0 && cpu >= 0.0).then(|| cpu / system * online)
}

#[derive(Clone, Debug)]
struct Job {
    id: String,
    host: String,
    machine: Option<String>,
    machine_id: String,
    kind: String,
    name: String,
    action: &'static str,
    step: String,
    running: bool,
    error: Option<String>,
    notice: Option<String>,
    started_at: i64,
}

impl Job {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id, "machine": self.machine, "kind": self.kind, "name": self.name,
            "action": self.action, "step": self.step,
            "status": match (self.running, &self.error) {
                (true, _) => "running",
                (false, Some(_)) => "failed",
                (false, None) => "done",
            },
            "error": self.error, "notice": self.notice, "started_at": iso_from_ms(self.started_at),
        })
    }
}

type SharedJob = Arc<Mutex<Job>>;

#[derive(Clone)]
struct Step(SharedJob);

impl Step {
    fn set(&self, text: impl Into<String>) {
        self.0.lock().step = text.into();
    }

    fn made(&self, container: &str) {
        self.0.lock().machine = Some(container.to_string());
    }

    fn notice(&self, text: impl AsRef<str>) {
        let mut job = self.0.lock();
        job.notice.get_or_insert_default().push_str(text.as_ref());
    }
}

pub struct Machines {
    pub local: UnixConnector,
    pub mgr: Arc<ClusterManager>,
    pub public_host: Option<String>,
    jobs: Mutex<Vec<SharedJob>>,
    build: kvm::BuildLock,
    kvm_hosts: Mutex<HashMap<String, (Instant, kvm::KvmHost)>>,
}

impl Machines {
    pub fn new(
        local: UnixConnector,
        mgr: Arc<ClusterManager>,
        public_host: Option<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            local,
            mgr,
            public_host,
            jobs: Mutex::new(Vec::new()),
            build: kvm::BuildLock::default(),
            kvm_hosts: Mutex::default(),
        })
    }

    async fn engine(&self, host: &str) -> ClusterResult<HostEngine> {
        let connector = if host == LOCAL {
            HostConnector::Local(self.local.clone())
        } else {
            HostConnector::Node(self.mgr.docker(host).await?.connector().clone())
        };
        Ok(Engine::new(connector, ""))
    }

    async fn address(&self, host: &str) -> Option<String> {
        if host == LOCAL {
            return self.public_host.clone();
        }
        let node = self.mgr.repo.get(host).await.ok().flatten()?;
        Some(node.host()).filter(|h| !h.is_empty())
    }

    /// Verifies LABEL_KIND and returns the container doc; callers must use its full Id, never the raw reference.
    async fn machine(&self, docker: &HostEngine, reference: &str) -> ClusterResult<Value> {
        let doc = docker
            .inspect_container(reference)
            .await
            .map_err(engine_err)?
            .ok_or_else(not_found)?;
        let doc = to_serde(&doc);
        if !is_machine(&doc) {
            return Err(ClusterError::new(
                403,
                "not_a_machine",
                "这个容器不是在「机器」页创建的，不能在这里操作",
            ));
        }
        Ok(doc)
    }

    pub async fn list(&self, host: &str) -> ClusterResult<Value> {
        let docker = self.engine(host).await?;
        let rows = machine_rows(&docker).await?;
        let creating: Vec<String> = self
            .jobs
            .lock()
            .iter()
            .map(|j| j.lock().clone())
            .filter(|j| j.running && j.action == "create")
            .map(|j| j.id)
            .collect();
        let known: Vec<&str> = rows.iter().filter_map(|r| label(r, LABEL_ID)).collect();
        let known: Vec<&str> = known
            .into_iter()
            .chain(creating.iter().map(String::as_str))
            .collect();
        let strays = kvm::stray_disks(&docker, &known).await;
        let rows: Vec<Value> = rows
            .iter()
            .filter(|r| !label(r, LABEL_ID).is_some_and(|id| creating.iter().any(|c| c == id)))
            .cloned()
            .collect();
        let read = each(&rows, INSPECT_TIMEOUT, |row| {
            let docker = &docker;
            async move {
                let doc = inspect_row(docker, row).await?;
                let disk = match label(row, LABEL_KIND) {
                    Some("kvm") => kvm::disk_gb(docker, full_id(&doc).ok()?).await,
                    _ => None,
                };
                Some((doc, disk))
            }
        })
        .await;
        let machines: Vec<Value> = rows
            .iter()
            .zip(&read)
            .map(|(row, read)| match read {
                Some((doc, disk)) => machine_view(row, Some(doc), *disk),
                None => machine_view(row, None, None),
            })
            .chain(strays.iter().map(|row| machine_view(row, None, None)))
            .collect();
        let jobs: Vec<Value> = self
            .jobs
            .lock()
            .iter()
            .map(|j| j.lock().clone())
            .filter(|j| j.host == host)
            .map(|j| j.to_json())
            .collect();
        Ok(json!({ "address": self.address(host).await, "machines": machines, "jobs": jobs }))
    }

    pub async fn usage(&self, host: &str) -> ClusterResult<Value> {
        let docker = self.engine(host).await?;
        let rows: Vec<Value> = machine_rows(&docker)
            .await?
            .into_iter()
            .filter(|r| r.get("State").and_then(Value::as_str) == Some("running"))
            .collect();
        let read = each(&rows, USAGE_TIMEOUT, |row| usage_of(&docker, row)).await;
        let ids = rows.iter().filter_map(|r| r.get("Id")?.as_str());
        Ok(Value::Object(
            ids.zip(read)
                .map(|(id, v)| (id.to_string(), v.unwrap_or(Value::Null)))
                .collect(),
        ))
    }

    pub async fn logs(&self, host: &str, id: &str, tail: i64) -> ClusterResult<Value> {
        let docker = self.engine(host).await?;
        let doc = self.machine(&docker, id).await?;
        container_logs(&docker, full_id(&doc)?, tail, None).await
    }

    pub async fn create(self: &Arc<Self>, host: &str, body: &Value) -> ClusterResult<Value> {
        match body.get("kind").and_then(Value::as_str) {
            Some("docker") => {}
            Some("kvm") => return self.create_kvm(host, body).await,
            _ => return Err(bad("invalid_kind", "机器类型不支持")),
        }
        let docker = self.engine(host).await?;
        let size = docker_size(body, &host_totals(&docker).await?)?;
        let id = new_id()?;
        let spec = docker_spec(&id, body, &size)?;
        let name = spec.name.clone().unwrap_or_default();
        let (me, h, jid) = (self.clone(), host.to_string(), id.clone());
        self.start_job(
            host,
            id.clone(),
            None,
            id,
            "docker",
            &name,
            "create",
            move |step| async move {
                let made = create_docker(&docker, &spec, &step).await;
                if let Err(e) = made {
                    return Err(me.undo(&h, "docker", &jid, e).await);
                }
                Ok(())
            },
        )
    }

    async fn undo(&self, host: &str, kind: &str, id: &str, e: ClusterError) -> ClusterError {
        let swept = async {
            let docker = self.engine(host).await?;
            sweep(&docker, id).await?;
            if kind == "kvm" {
                kvm::remove_disk(&docker, &format!("{}{id}", kvm::VOLUME_PREFIX), id).await?;
            }
            Ok::<_, ClusterError>(())
        };
        match swept.await {
            Ok(()) => e,
            Err(left) => ClusterError::new(
                e.status,
                &e.code,
                format!(
                    "{}（有残留没清理掉：{}。列表里能看到的可以手动删除）",
                    e.message, left.message
                ),
            ),
        }
    }

    pub async fn power(
        self: &Arc<Self>,
        host: &str,
        id: &str,
        action: &'static str,
    ) -> ClusterResult<Value> {
        let docker = self.engine(host).await?;
        let doc = self.machine(&docker, id).await?;
        let is_kvm = label(&doc, LABEL_KIND) == Some("kvm");
        if is_kvm {
            kvm::complete(&doc)?;
        }
        self.machine_job(host, &doc, action, move |cid, step| async move {
            step.set(match action {
                "start" => "正在开机",
                "stop" => "正在关机",
                _ => "正在重启",
            });
            if is_kvm && action != "start" {
                // Use graceful KVM stop+start; Docker's restart does not give QEMU enough shutdown time.
                kvm::stop(&docker, &cid, &step).await?;
                return match action {
                    "stop" => Ok(()),
                    _ => kvm::start(&docker, &cid).await,
                };
            }
            docker
                .container_action(&cid, action, None)
                .await
                .map_err(start_error)
        })
    }

    pub async fn resize(
        self: &Arc<Self>,
        host: &str,
        id: &str,
        body: &Value,
    ) -> ClusterResult<Value> {
        let docker = self.engine(host).await?;
        let doc = self.machine(&docker, id).await?;
        if label(&doc, LABEL_KIND) == Some("kvm") {
            return self.resize_kvm(host, docker, &doc, body).await;
        }
        let size = docker_size(body, &host_totals(&docker).await?)?;
        if size.cpus.is_none() || size.memory_mb.is_none() {
            // Docker container update cannot remove a limit once set.
            return Err(bad("invalid_size", "改大小时 CPU 和内存都要填"));
        }
        let seen = body.clone();
        let check = move |doc: &Value| {
            let (cpus, memory) = size_of(doc, false);
            check_current(&seen, &[("cpus", cpus), ("memory", memory)])
        };
        check(&doc)?;
        let me = self.clone();
        self.machine_job(host, &doc, "resize", move |cid, step| async move {
            step.set("正在改大小");
            // Re-verify under the job lock in case another resize finished since the initial read.
            check(&me.machine(&docker, &cid).await?)?;
            update_limits(&docker, &cid, limits(&size), &step).await
        })
    }

    pub async fn remove(self: &Arc<Self>, host: &str, id: &str) -> ClusterResult<Value> {
        let docker = self.engine(host).await?;
        if id.starts_with(kvm::VOLUME_PREFIX) {
            return self.remove_stray(host, docker, id).await;
        }
        let doc = self.machine(&docker, id).await?;
        if label(&doc, LABEL_KIND) == Some("kvm") {
            return self.remove_kvm(host, docker, &doc).await;
        }
        self.machine_job(host, &doc, "delete", move |cid, step| async move {
            step.set("正在删除");
            docker
                .remove_container(&cid, true, true)
                .await
                .map_err(engine_err)
        })
    }

    pub fn dismiss(&self, host: &str, job: &str) -> ClusterResult<()> {
        let mut jobs = self.jobs.lock();
        let before = jobs.len();
        jobs.retain(|j| {
            let j = j.lock();
            j.running || j.host != host || j.id != job
        });
        if jobs.len() == before {
            return Err(ClusterError::new(404, "job_not_found", "没有这条记录"));
        }
        Ok(())
    }

    fn machine_job<F, Fut>(
        self: &Arc<Self>,
        host: &str,
        doc: &Value,
        action: &'static str,
        run: F,
    ) -> ClusterResult<Value>
    where
        F: FnOnce(String, Step) -> Fut,
        Fut: Future<Output = ClusterResult<()>> + Send + 'static,
    {
        let cid = full_id(doc)?.to_string();
        let name = doc.get("Name").and_then(Value::as_str).unwrap_or("");
        let id = new_id()?;
        let kind = label(doc, LABEL_KIND).unwrap_or("").to_string();
        let machine_id = label(doc, LABEL_ID).unwrap_or(&cid).to_string();
        let target = cid.clone();
        self.start_job(
            host,
            id,
            Some(cid),
            machine_id,
            &kind,
            name.trim_start_matches('/'),
            action,
            move |step| run(target, step),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_job<F, Fut>(
        self: &Arc<Self>,
        host: &str,
        id: String,
        machine: Option<String>,
        machine_id: String,
        kind: &str,
        name: &str,
        action: &'static str,
        run: F,
    ) -> ClusterResult<Value>
    where
        F: FnOnce(Step) -> Fut,
        Fut: Future<Output = ClusterResult<()>> + Send + 'static,
    {
        let job = Arc::new(Mutex::new(Job {
            id,
            host: host.to_string(),
            machine,
            machine_id: machine_id.clone(),
            kind: kind.to_string(),
            name: name.to_string(),
            action,
            step: "准备中".into(),
            running: true,
            error: None,
            notice: None,
            started_at: SystemClock.now_ms(),
        }));
        {
            let mut jobs = self.jobs.lock();
            let same = |j: &SharedJob| {
                let j = j.lock();
                j.host == host && j.machine_id == machine_id
            };
            if jobs.iter().any(|j| same(j) && j.lock().running) {
                return Err(ClusterError::new(
                    409,
                    "machine_busy",
                    "这台机器还有操作没完成，稍等再试",
                ));
            }
            jobs.retain(|j| !same(j));
            let finished = jobs.iter().filter(|j| !j.lock().running).count();
            if finished >= JOBS_KEPT {
                if let Some(i) = jobs.iter().position(|j| !j.lock().running) {
                    jobs.remove(i);
                }
            }
            jobs.push(job.clone());
        }
        let view = job.lock().to_json();
        let work = run(Step(job.clone()));
        let me = self.clone();
        tokio::spawn(async move {
            // Nested spawn turns a panic into a failed job instead of leaving it stuck running.
            let result = tokio::spawn(work).await.unwrap_or_else(|e| {
                Err(ClusterError::new(500, "machine_job_failed", e.to_string()))
            });
            match result {
                Ok(()) if job.lock().notice.is_some() => job.lock().running = false,
                Ok(()) => me.jobs.lock().retain(|j| !Arc::ptr_eq(j, &job)),
                Err(e) => {
                    let mut j = job.lock();
                    tracing::warn!(target: "machines", host = %j.host, action = j.action, name = %j.name, "{}: {}", e.code, e.message);
                    j.running = false;
                    j.error = Some(e.message);
                }
            }
        });
        Ok(view)
    }
}

fn new_id() -> ClusterResult<String> {
    random_hex(6).map_err(|e| ClusterError::new(500, "random_failed", e.to_string()))
}

fn not_found() -> ClusterError {
    ClusterError::new(404, "machine_not_found", "机器不存在或已被删除")
}

fn full_id(doc: &Value) -> ClusterResult<&str> {
    doc.get("Id")
        .and_then(Value::as_str)
        .ok_or_else(|| ClusterError::new(502, "docker_api_error", "Docker 没有返回容器 ID"))
}

async fn containers_with(docker: &HostEngine, filter: &str) -> ClusterResult<Vec<Value>> {
    let filters = encode_uri_component(&json!({ "label": [filter] }).to_string());
    let rows = docker_json(
        docker,
        &format!("/containers/json?all=1&filters={filters}"),
        LIST_TIMEOUT,
    )
    .await?;
    Ok(rows
        .as_ref()
        .map(to_serde)
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default())
}

async fn inspect_row(docker: &HostEngine, row: &Value) -> Option<Value> {
    let doc = docker.inspect_container(row.get("Id")?.as_str()?).await;
    doc.ok()?.as_ref().map(to_serde)
}

async fn update_limits(
    docker: &HostEngine,
    id: &str,
    limits: Map<String, Value>,
    step: &Step,
) -> ClusterResult<()> {
    let warnings = docker
        .update_container(id, &to_js(&Value::Object(limits)), Duration::from_secs(30))
        .await
        .map_err(engine_err)?;
    if !warnings.is_empty() {
        step.notice(format!(
            "大小已经改了，但 Docker 提醒：{}",
            warnings.join("；")
        ));
    }
    Ok(())
}

async fn machine_rows(docker: &HostEngine) -> ClusterResult<Vec<Value>> {
    let mut rows = containers_with(docker, LABEL_KIND).await?;
    rows.retain(is_machine);
    Ok(rows)
}

async fn each<'a, T, F, Fut>(rows: &'a [Value], timeout: Duration, read: F) -> Vec<Option<T>>
where
    F: Fn(&'a Value) -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let gate = tokio::sync::Semaphore::new(PARALLEL);
    join_all(rows.iter().map(|row| {
        let work = read(row);
        let gate = &gate;
        async move {
            let _permit = gate.acquire().await.ok()?;
            tokio::time::timeout(timeout, work).await.ok()?
        }
    }))
    .await
}

async fn host_totals(docker: &HostEngine) -> ClusterResult<HostTotals> {
    totals_of(&docker_info(docker).await?)
}

fn totals_of(info: &Value) -> ClusterResult<HostTotals> {
    let n = |k: &str| info.get(k).and_then(Value::as_f64).filter(|n| *n > 0.0);
    match (n("cpus"), n("mem_bytes")) {
        (Some(cpus), Some(mem_bytes)) => Ok(HostTotals { cpus, mem_bytes }),
        _ => Err(ClusterError::new(
            502,
            "docker_api_error",
            "读不到宿主机的 CPU 和内存总量",
        )),
    }
}

async fn usage_of(docker: &HostEngine, row: &Value) -> Option<Value> {
    // Omit one-shot so Docker populates precpu_stats for two-sample CPU delta.
    let id = row.get("Id")?.as_str()?;
    let path = format!(
        "/containers/{}/stats?stream=false",
        encode_uri_component(id)
    );
    let kvm = label(row, LABEL_KIND) == Some("kvm");
    let (stats, guest) = tokio::join!(docker_json(docker, &path, USAGE_TIMEOUT), async {
        match kvm {
            true => kvm::guest(docker, id).await,
            false => (None, None),
        }
    });
    let stats = to_serde(&stats.ok()??);
    let mut usage = json!({ "cpu": cpu_cores(&stats), "memory": container_memory_used(&stats) });
    if kvm {
        usage["ssh"] = json!(guest.0);
        usage["free"] = json!(guest.1);
    }
    Some(usage)
}

fn start_error(e: EngineError) -> ClusterError {
    if e.message.contains("port is already allocated")
        || e.message.contains("address already in use")
    {
        let port = refused_port(&e.message).unwrap_or_default();
        return ClusterError::new(
            409,
            "port_in_use",
            format!("宿主机端口 {port} 已被占用，换一个再试"),
        );
    }
    engine_err(e)
}

fn refused_port(message: &str) -> Option<String> {
    let (_, rest) = ["Bind for", "bind host port", "listen "]
        .iter()
        .find_map(|m| message.split_once(m))?;
    let address = rest.split_whitespace().find(|w| w.contains(':'))?;
    let port = match (address.split_once("]:"), address.strip_prefix(":::")) {
        (Some((_, port)), _) | (None, Some(port)) => port,
        (None, None) => address.split_once(':')?.1,
    };
    Some(port.chars().take_while(char::is_ascii_digit).collect())
}

async fn create_docker(docker: &HostEngine, spec: &CreateSpec, step: &Step) -> ClusterResult<()> {
    step.set(format!("准备镜像 {}", spec.image));
    ensure_image(docker, &spec.image, &mut |_| {})
        .await
        .map_err(|e| image_error(&spec.image, e))?;
    step.set("创建机器");
    let id = create_named(docker, spec, step).await?;
    first_start(docker, &id, step).await
}

async fn create_named(
    docker: &HostEngine,
    spec: &CreateSpec,
    step: &Step,
) -> ClusterResult<String> {
    let name = spec.name.as_deref().unwrap_or("");
    let id = docker
        .create_container(name, &to_js(&spec.body))
        .await
        .map_err(|e| match e.status {
            409 => ClusterError::new(
                409,
                "name_in_use",
                format!("名称「{name}」已被这台宿主机上的其他容器使用"),
            ),
            _ => engine_err(e),
        })?;
    step.made(&id);
    Ok(id)
}

async fn first_start(docker: &HostEngine, id: &str, step: &Step) -> ClusterResult<()> {
    step.set("启动机器");
    let notice = match docker.container_action(id, "start", None).await {
        Ok(()) => {
            step.set("确认机器在运行");
            after_start(docker, id).await
        }
        Err(e) if e.is_unreachable() => Some(UNSURE.to_string()),
        Err(e) => return Err(start_error(e)),
    };
    if let Some(notice) = notice {
        step.notice(notice);
    }
    Ok(())
}

fn image_error(image: &str, e: ClusterError) -> ClusterError {
    let missing = [
        "pull access denied",
        "manifest unknown",
        "not found",
        "does not exist",
    ];
    if missing.iter().any(|m| e.message.contains(m)) {
        return ClusterError::new(
            404,
            "image_not_found",
            format!("找不到镜像 {image}，检查名称和标签是否写对"),
        );
    }
    e
}

const UNSURE: &str = "机器建好了，但没能确认它在正常运行。请看一下它的状态和日志。";

async fn after_start(docker: &HostEngine, id: &str) -> Option<String> {
    tokio::time::sleep(SETTLE).await;
    let doc = docker.inspect_container(id).await.ok().flatten();
    let doc = doc.as_ref().map(to_serde).unwrap_or_default();
    let state = doc.get("State").cloned().unwrap_or_default();
    let is = |k: &str| state.get(k).and_then(Value::as_bool);
    let restarted = doc.get("RestartCount").and_then(Value::as_i64) > Some(0);
    let last = async {
        let last = last_lines(docker, id, 5, None).await.join(" ");
        match last.trim_start_matches("@fail ") {
            "" => String::new(),
            last => format!("：{last}"),
        }
    };
    // Running stays true while Docker waits to restart a crashing container.
    match (is("Running"), is("Restarting")) {
        (None, _) => return Some(UNSURE.to_string()),
        (Some(true), None | Some(false)) if !restarted => return None,
        (Some(true), None | Some(false)) => {
            return Some(format!("机器建好了，但启动后在反复重启{}", last.await));
        }
        _ => {}
    }
    let code = state.get("ExitCode").and_then(Value::as_i64);
    if code == Some(0) && label(&doc, LABEL_KIND) != Some("kvm") {
        return Some(
            "机器建好了，但启动后退出了：这个镜像没有常驻程序。可以删掉重建，在「更多设置」里填启动命令。"
                .to_string(),
        );
    }
    Some(format!(
        "机器建好了，但启动后退出了（退出码 {}）{}",
        code.map_or("未知".to_string(), |c| c.to_string()),
        last.await
    ))
}

async fn last_lines(docker: &HostEngine, id: &str, tail: i64, tty: Option<bool>) -> Vec<String> {
    let logs = container_logs(docker, id, tail, tty)
        .await
        .unwrap_or_default();
    let text: String = logs
        .get("lines")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|l| l.get("text").and_then(Value::as_str))
        .collect();
    text.lines()
        .filter_map(|l| l.split_once(' ').map(|(_, t)| js_trim(t).to_string()))
        .filter(|t| !t.is_empty())
        .collect()
}

/// Removes containers created by `id`, verifying both machine labels regardless of daemon filter results.
async fn sweep(docker: &HostEngine, id: &str) -> ClusterResult<()> {
    let mut foreign = Vec::new();
    for row in containers_with(docker, &format!("{LABEL_ID}={id}")).await? {
        let cid = full_id(&row)?;
        if label(&row, LABEL_KIND).is_none() || label(&row, LABEL_ID) != Some(id) {
            foreign.push(cid.get(..12).unwrap_or(cid).to_string());
            continue;
        }
        docker
            .remove_container(cid, true, true)
            .await
            .map_err(engine_err)?;
    }
    if foreign.is_empty() {
        return Ok(());
    }
    Err(ClusterError::new(
        403,
        "not_a_machine",
        format!("容器 {} 的标签不全，没有删除", foreign.join("、")),
    ))
}

#[cfg(test)]
mod tests;
