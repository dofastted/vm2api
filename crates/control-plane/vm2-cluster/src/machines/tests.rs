//! Machines against a fake daemon on a Unix socket: what is refused, what a failure leaves behind,
//! and that one stuck machine does not take the others with it.

use super::kvm::*;
use super::*;
use crate::manager::{ManagerConfig, ManagerHooks};
use crate::repo::MemoryRepo;
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

struct NoHooks;
impl ManagerHooks for NoHooks {
    fn vms_on_node(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
}

/// `(method, path, body)` → `(status, body)`; `None` = never answer, status 0 = hang up.
type Answer = dyn Fn(&str, &str, &Value) -> Option<(u16, Value)> + Send + Sync;

struct Daemon {
    machines: Arc<Machines>,
    calls: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
    dir: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Daemon {
    /// The requests that change something.
    fn writes(&self) -> Vec<String> {
        let calls = self.calls.lock();
        calls
            .iter()
            .filter(|c| !c.starts_with("GET "))
            .cloned()
            .collect()
    }

    async fn idle(&self) {
        for _ in 0..200 {
            if !self.machines.jobs.lock().iter().any(|j| j.lock().running) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("job still running");
    }
}

fn daemon(
    answer: impl Fn(&str, &str, &Value) -> Option<(u16, Value)> + Send + Sync + 'static,
) -> Daemon {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/v2m-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("docker.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (log, answer): (_, Arc<Answer>) = (calls.clone(), Arc::new(answer));
    let task = tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let (log, answer) = (log.clone(), answer.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let head = loop {
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i;
                    }
                    if s.read_buf(&mut buf).await.unwrap_or(0) == 0 {
                        return;
                    }
                };
                let text = String::from_utf8_lossy(&buf[..head]).to_ascii_lowercase();
                let len: usize = text
                    .split("content-length: ")
                    .nth(1)
                    .and_then(|t| t.split("\r\n").next())
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
                while buf.len() < head + 4 + len {
                    if s.read_buf(&mut buf).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                let first = String::from_utf8_lossy(&buf[..head]).into_owned();
                let mut parts = first.split_whitespace();
                let (method, path) = (parts.next().unwrap(), parts.next().unwrap());
                let body = serde_json::from_slice(&buf[head + 4..]).unwrap_or(Value::Null);
                log.lock().push(format!("{method} {path}"));
                let Some((status, out)) = answer(method, path, &body) else {
                    // A daemon that accepted the request and never answers.
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    return;
                };
                if status == 0 {
                    return;
                }
                let out = if out.is_null() {
                    String::new()
                } else {
                    out.to_string()
                };
                let res = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}",
                    out.len()
                );
                let _ = s.write_all(res.as_bytes()).await;
            });
        }
    });
    let mgr = ClusterManager::new(
        Arc::new(MemoryRepo::default()),
        ManagerConfig {
            socket_dir: dir.clone(),
            public_ip: String::new(),
        },
        Arc::new(NoHooks),
    );
    Daemon {
        machines: Machines::new(UnixConnector::new(socket), mgr, None),
        calls,
        task,
        dir,
    }
}

const HOST: HostTotals = HostTotals {
    cpus: 4.0,
    mem_bytes: 8.0 * 1024.0 * MIB,
};

#[test]
fn sizes_are_checked_against_the_host() {
    let ok = docker_size(&json!({ "cpus": 0.5, "memory_mb": 512 }), &HOST).unwrap();
    assert_eq!((ok.cpus, ok.memory_mb), (Some(0.5), Some(512.0)));
    let none = docker_size(&json!({}), &HOST).unwrap();
    assert_eq!((none.cpus, none.memory_mb), (None, None));
    // Each case breaks exactly one rule.
    for body in [
        json!({ "cpus": 0, "memory_mb": 512 }),
        json!({ "cpus": -1, "memory_mb": 512 }),
        json!({ "cpus": 0.05, "memory_mb": 512 }),
        json!({ "cpus": 4.5, "memory_mb": 512 }),
        json!({ "cpus": "2", "memory_mb": 512 }),
        json!({ "cpus": 1, "memory_mb": 0 }),
        json!({ "cpus": 1, "memory_mb": -512 }),
        json!({ "cpus": 1, "memory_mb": 32 }),
        json!({ "cpus": 1, "memory_mb": 512.5 }),
        json!({ "cpus": 1, "memory_mb": 8193 }),
    ] {
        let e = docker_size(&body, &HOST).expect_err(&body.to_string());
        assert_eq!((e.status, e.code.as_str()), (400, "invalid_size"), "{body}");
    }
}

#[tokio::test]
async fn containers_without_the_machine_label_are_out_of_reach() {
    // The labels other parts of the product put on their containers do not make a machine.
    let d = daemon(|method, path, _| {
        assert_eq!(method, "GET", "nothing may be written: {method} {path}");
        Some((
            200,
            json!({ "Id": "db", "Name": "/vm2api-postgres", "Config": { "Labels": {
                "vm2api.cluster": "1", "kin.vm": "1", "vm2api.machine.id": "x" } } }),
        ))
    });
    let m = &d.machines;
    let size = json!({ "cpus": 1, "memory_mb": 512 });
    let refused = [
        m.power(LOCAL, "db", "start").await,
        m.power(LOCAL, "db", "stop").await,
        m.power(LOCAL, "db", "restart").await,
        m.resize(LOCAL, "db", &size).await,
        m.remove(LOCAL, "db").await,
        m.logs(LOCAL, "db", 10).await,
    ];
    for r in refused {
        let e = r.unwrap_err();
        assert_eq!((e.status, e.code.as_str()), (403, "not_a_machine"));
    }
    assert_eq!(d.writes(), Vec::<String>::new());
    assert!(!d.calls.lock().iter().any(|c| c.contains("/logs")));
}

#[tokio::test]
async fn one_stuck_machine_does_not_hide_the_others() {
    let d = daemon(|_, path, _| {
        if path.starts_with("/containers/json") {
            let row = |id: &str, state: &str| {
                json!({ "Id": id, "Names": [format!("/{id}")], "State": state, "Image": "debian",
                    "Labels": { LABEL_KIND: "docker", LABEL_ID: id } })
            };
            return Some((
                200,
                json!([
                    row("bad", "running"),
                    row("good", "running"),
                    row("off", "exited"),
                    row("err", "running")
                ]),
            ));
        }
        if path.contains("/bad/") {
            return None;
        }
        if path.contains("/err/") {
            return Some((500, json!({ "message": "boom" })));
        }
        if path.contains("/stats") {
            return Some((
                200,
                json!({
                    "cpu_stats": { "cpu_usage": { "total_usage": 300 }, "system_cpu_usage": 2000, "online_cpus": 4 },
                    "precpu_stats": { "cpu_usage": { "total_usage": 100 }, "system_cpu_usage": 1000 },
                    "memory_stats": { "usage": 900, "stats": { "inactive_file": 100 } },
                }),
            ));
        }
        Some((
            200,
            json!({ "Id": "good", "HostConfig": { "NanoCpus": 500_000_000, "Memory": 1024 } }),
        ))
    });
    let (list, usage) = tokio::join!(d.machines.list(LOCAL), d.machines.usage(LOCAL));
    let list = list.unwrap();
    let names: Vec<&str> = list["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["bad", "good", "off", "err"]);
    assert_eq!(list["machines"][0]["cpus"], Value::Null);
    assert_eq!(list["machines"][1]["cpus"], json!(0.5));
    // "Not read" is told apart from "no limit".
    let inspected: Vec<&Value> = (0..4).map(|i| &list["machines"][i]["inspected"]).collect();
    assert_eq!(inspected, [false, true, true, false]);
    // Unknown is `null`, never 0; a stopped machine is not read at all.
    assert_eq!(
        usage.unwrap(),
        json!({ "bad": null, "err": null, "good": { "cpu": 0.8, "memory": 800.0 } })
    );
}

/// A daemon where a create gets as far as the container `half`, which carries the labels it was
/// created with. `start` answers its start, `inspect` every read of its state.
fn creating(start: Option<(u16, Value)>, inspect: (u16, Value)) -> Daemon {
    let labels = Mutex::new(Value::Null);
    daemon(move |method, path, body| {
        Some(match (method, path) {
            ("GET", "/version") => (200, json!({})),
            ("GET", "/info") => (200, json!({ "NCPU": 4, "MemTotal": 8_589_934_592u64 })),
            ("GET", p) if p.starts_with("/images/") => (200, json!({})),
            ("GET", p) if p.starts_with("/containers/json") => (
                200,
                json!([{ "Id": "half", "Names": ["/half"], "Labels": labels.lock().clone() }]),
            ),
            ("POST", p) if p.starts_with("/containers/create") => {
                *labels.lock() = body["Labels"].clone();
                (201, json!({ "Id": "half" }))
            }
            ("POST", "/containers/half/start") => return start.clone(),
            ("GET", "/containers/half/json") => {
                let (status, mut doc) = inspect.clone();
                doc["Id"] = json!("half");
                doc["Config"] = json!({ "Labels": labels.lock().clone(), "Tty": true });
                (status, doc)
            }
            ("GET", p) if p.starts_with("/containers/half/logs") => {
                (200, json!("2026-01-01T00:00:00Z boom"))
            }
            ("DELETE", _) => (204, Value::Null),
            _ => (404, json!({ "message": "?" })),
        })
    })
}

fn debian() -> Value {
    json!({ "kind": "docker", "image": "debian:12", "cpus": 1, "memory_mb": 512, "ports": ["80:80"] })
}

#[tokio::test]
async fn a_failed_create_leaves_nothing_behind() {
    let taken = json!({ "message": "Bind for 0.0.0.0:80 failed: port is already allocated" });
    let d = creating(Some((500, taken)), (200, json!({})));
    let job = d.machines.create(LOCAL, &debian()).await.unwrap();
    d.idle().await;
    let id = job["id"].as_str().unwrap();
    assert!(
        d.writes()
            .iter()
            .any(|c| c == "DELETE /containers/half?force=1&v=1")
    );
    // Only what carries this create's own id is swept.
    let filter =
        encode_uri_component(&json!({ "label": [format!("{LABEL_ID}={id}")] }).to_string());
    assert!(d.calls.lock().iter().any(|c| c.contains(&filter)));
    let left = d.machines.jobs.lock()[0].lock().to_json();
    assert_eq!(left["status"], "failed");
    assert_eq!(left["error"], "宿主机端口 80 已被占用，换一个再试");
    d.machines.dismiss(LOCAL, id).unwrap();
    assert!(d.machines.jobs.lock().is_empty());
}

#[tokio::test]
async fn a_sweep_deletes_only_containers_with_both_labels() {
    let d = daemon(|method, path, _| {
        Some(match (method, path) {
            ("GET", _) => (
                200,
                json!([
                    { "Id": "ours", "Labels": { LABEL_KIND: "docker", LABEL_ID: "me" } },
                    { "Id": "helper", "Labels": { LABEL_KIND: "helper", LABEL_ID: "me" } },
                    { "Id": "unmarked", "Labels": { LABEL_ID: "me" } },
                    { "Id": "other", "Labels": { LABEL_KIND: "docker", LABEL_ID: "someone-else" } },
                ]),
            ),
            _ => (204, Value::Null),
        })
    });
    let docker = d.machines.engine(LOCAL).await.unwrap();
    let swept = sweep(&docker, "me").await;
    let gone = ["ours", "helper"].map(|c| format!("DELETE /containers/{c}?force=1&v=1"));
    assert_eq!(d.writes(), gone);
    assert_eq!(swept.unwrap_err().code, "not_a_machine");
}

#[tokio::test]
async fn a_machine_docker_started_is_never_deleted() {
    const OK: u16 = 204;
    let state = |running: bool, restarting: bool, code: i64, restarts: i64| {
        let state = json!({ "Running": running, "Restarting": restarting, "ExitCode": code });
        (200, json!({ "State": state, "RestartCount": restarts }))
    };
    // (the answer to the start, 0 = none; what the look after it reads; what the operator is told)
    let cases = [
        (OK, state(true, false, 0, 0), None),
        // Between two crashes it runs for a moment, and the exit code is not the last one's.
        (OK, state(true, false, 0, 3), Some("反复重启：boom")),
        (
            OK,
            state(false, false, 3, 0),
            Some("退出了（退出码 3）：boom"),
        ),
        (
            OK,
            state(true, true, 1, 3),
            Some("退出了（退出码 1）：boom"),
        ),
        (OK, state(false, false, 0, 0), Some("没有常驻程序")),
        (OK, (500, json!({ "message": "?" })), Some("没能确认")),
        (0, state(true, false, 0, 0), Some("没能确认")),
    ];
    for (started, look, told) in cases {
        let case = format!("start {started}, then {look:?}");
        let d = creating(Some((started, Value::Null)), look);
        d.machines.create(LOCAL, &debian()).await.unwrap();
        d.idle().await;
        let writes = d.writes();
        assert!(!writes.iter().any(|c| c.starts_with("DELETE")), "{case}");
        let job = d.machines.jobs.lock().first().map(|j| j.lock().to_json());
        assert_eq!(job.is_some(), told.is_some(), "{case}: {job:?}");
        if let (Some(job), Some(told)) = (job, told) {
            assert_eq!(job["status"], "done", "{case}");
            assert_eq!(job["machine"], "half", "{case}");
            let notice = job["notice"].as_str().unwrap();
            assert!(notice.contains(told), "{case}: {notice}");
        }
    }
}

#[tokio::test]
async fn a_machine_being_created_cannot_be_operated_on() {
    // The start never answers: the create stays in progress.
    let d = creating(None, (200, json!({ "State": { "Running": true } })));
    d.machines.create(LOCAL, &debian()).await.unwrap();
    for _ in 0..200 {
        if d.writes().iter().any(|c| c.ends_with("/start")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let before = d.writes();
    let m = &d.machines;
    let size = json!({ "cpus": 1, "memory_mb": 512, "current": { "cpus": null, "memory": null } });
    for r in [
        m.power(LOCAL, "half", "stop").await,
        m.power(LOCAL, "half", "restart").await,
        m.resize(LOCAL, "half", &size).await,
        m.remove(LOCAL, "half").await,
    ] {
        let e = r.expect_err("must be refused while the create runs");
        assert_eq!((e.status, e.code.as_str()), (409, "machine_busy"));
    }
    assert_eq!(d.writes(), before);
}

/// A daemon with one machine, `vm`. `limits` = what each read of it finds; the last one stays.
fn sized(limits: Vec<Value>) -> Daemon {
    let reads = std::sync::atomic::AtomicUsize::new(0);
    daemon(move |method, path, _| {
        let labels = json!({ LABEL_KIND: "docker", LABEL_ID: "me" });
        Some(match (method, path) {
            ("GET", "/version") => (200, json!({})),
            ("GET", "/info") => (200, json!({ "NCPU": 4, "MemTotal": 8_589_934_592u64 })),
            ("GET", p) if p.starts_with("/containers/json") => (
                200,
                json!([{ "Id": "vm", "Names": ["/vm"], "State": "running", "Labels": labels }]),
            ),
            ("GET", "/containers/vm/json") => {
                let n = reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let now = &limits[n.min(limits.len() - 1)];
                (
                    200,
                    json!({ "Id": "vm", "Name": "/vm", "Config": { "Labels": labels },
                        "HostConfig": now }),
                )
            }
            ("POST", "/containers/vm/update") => {
                (200, json!({ "Warnings": ["no swap limit support"] }))
            }
            _ => (404, json!({ "message": "?" })),
        })
    })
}

#[tokio::test]
async fn a_resize_from_what_the_list_shows_works_and_tells_dockers_warnings() {
    for limits in [
        json!({ "NanoCpus": 700_000_000, "Memory": 4_294_967_296u64 }),
        json!({ "NanoCpus": 0, "Memory": 0 }),
    ] {
        let d = sized(vec![limits]);
        let shown = d.machines.list(LOCAL).await.unwrap()["machines"][0].clone();
        let size = json!({ "cpus": 1, "memory_mb": 512,
            "current": { "cpus": shown["cpus"], "memory": shown["memory"] } });
        d.machines.resize(LOCAL, "vm", &size).await.unwrap();
        d.idle().await;
        assert_eq!(d.writes(), ["POST /containers/vm/update"]);
        let job = d.machines.jobs.lock().first().map(|j| j.lock().to_json());
        let job = job.expect("the warning stays on the page");
        assert_eq!(
            (&job["status"], &job["error"]),
            (&json!("done"), &Value::Null)
        );
        let notice = job["notice"].as_str().unwrap();
        assert!(notice.contains("no swap limit support"), "{notice}");
    }
}

#[tokio::test]
async fn a_resize_from_an_outdated_page_changes_nothing() {
    const GIB: u64 = 1 << 30;
    let d = sized(vec![
        json!({ "NanoCpus": 1_000_000_000, "Memory": 4 * GIB }),
    ]);
    let changed = (409, "size_changed");
    let missing = (400, "invalid_size");
    for (current, want) in [
        (json!({ "cpus": 1, "memory": GIB }), changed),
        (json!({ "cpus": 2, "memory": 4 * GIB }), changed),
        (json!({ "cpus": 1, "memory": null }), changed),
        (json!({ "cpus": 1 }), missing),
        (json!({ "cpus": "1", "memory": 4 * GIB }), missing),
        (Value::Null, missing),
    ] {
        let size = json!({ "cpus": 2, "memory_mb": 1024, "current": current });
        let e = d.machines.resize(LOCAL, "vm", &size).await.unwrap_err();
        assert_eq!((e.status, e.code.as_str()), want, "{current}");
    }
    assert_eq!(d.writes(), Vec::<String>::new());
}

#[tokio::test]
async fn a_resize_is_checked_again_once_nothing_else_can_change_the_machine() {
    const GIB: u64 = 1 << 30;
    let limits = |memory: u64| json!({ "NanoCpus": 1_000_000_000, "Memory": memory });
    // Another resize finished between the first read and this one's turn.
    let d = sized(vec![limits(GIB), limits(4 * GIB)]);
    let size = json!({ "cpus": 2, "memory_mb": 1024, "current": { "cpus": 1, "memory": GIB } });
    d.machines.resize(LOCAL, "vm", &size).await.unwrap();
    d.idle().await;
    assert_eq!(d.writes(), Vec::<String>::new());
    let job = d.machines.jobs.lock()[0].lock().to_json();
    assert_eq!(job["status"], "failed");
    assert_eq!(job["error"], "这台机器的大小已经变了，请刷新后再改");
}

#[test]
fn a_docker_machine_is_a_plain_container_with_limits() {
    let size = docker_size(&json!({ "cpus": 1.5, "memory_mb": 512 }), &HOST).unwrap();
    let spec = docker_spec("abcdef012345", &json!({ "image": "debian:12" }), &size).unwrap();
    assert_eq!(spec.name.as_deref(), Some("debian-abcd"));
    assert_eq!(
        spec.body,
        json!({
            "Image": "debian:12", "ExposedPorts": {}, "Cmd": ["tail", "-f", "/dev/null"],
            "Labels": { LABEL_KIND: "docker", LABEL_ID: "abcdef012345" },
            "HostConfig": {
                "PortBindings": {}, "RestartPolicy": { "Name": "unless-stopped" }, "Init": true,
                "NanoCpus": 1_500_000_000i64, "Memory": 536_870_912i64, "MemorySwap": 536_870_912i64,
            },
        })
    );
    // The operator's command wins, and an image with its own service is left alone.
    let own = json!({ "image": "ubuntu", "cmd": ["sleep", "9"] });
    assert_eq!(
        docker_spec("abcdef", &own, &size).unwrap().body["Cmd"],
        json!(["sleep", "9"])
    );
    let nginx = docker_spec("abcdef", &json!({ "image": "ubuntu/nginx" }), &size).unwrap();
    assert_eq!(nginx.body.get("Cmd"), None);
}

// ---- KVM ----------------------------------------------------------------------------------------

const KVM_HOST: KvmHost = KvmHost {
    totals: HOST,
    disk_bytes: 100.0 * 1024.0 * MIB,
};

/// A syntactically valid public key of `kind`.
fn public_key(kind: &str) -> String {
    use base64::Engine as _;
    let mut raw = (kind.len() as u32).to_be_bytes().to_vec();
    raw.extend_from_slice(kind.as_bytes());
    raw.extend_from_slice(&[0, 0, 0, 32]);
    raw.extend_from_slice(&[7; 32]);
    let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
    format!("ssh-ed25519 {b64} me@laptop")
}

#[test]
fn kvm_sizes_are_whole_fit_the_host_and_never_shrink_the_disk() {
    let size = |cpus: Value, mem: Value, disk: Value| json!({ "cpus": cpus, "memory_mb": mem, "disk_gb": disk });
    let ok = kvm_size(
        &size(json!(2), json!(2048), json!(20)),
        &KVM_HOST,
        Some(20.0),
    )
    .unwrap();
    assert_eq!((ok.cpus, ok.memory_mb, ok.disk_gb), (2.0, 2048.0, 20.0));
    // Each case breaks exactly one rule.
    for (body, disk_now) in [
        (size(json!(1.5), json!(2048), json!(20)), None),
        (size(json!(5), json!(2048), json!(20)), None),
        (size(json!(2), json!(256), json!(20)), None),
        // Fits the host, but not together with QEMU itself.
        (size(json!(2), json!(8192), json!(20)), None),
        (size(json!(2), json!(2048), json!(2)), None),
        (size(json!(2), json!(2048), json!(101)), None),
        (size(json!(2), json!(2048), Value::Null), None),
        (size(json!(2), json!(2048), json!(19)), Some(20.0)),
    ] {
        let e = kvm_size(&body, &KVM_HOST, disk_now).expect_err(&body.to_string());
        assert_eq!((e.status, e.code.as_str()), (400, "invalid_size"), "{body}");
    }
}

#[tokio::test]
async fn kvm_is_refused_unless_a_container_can_open_the_device() {
    // (architecture, answer to the probe's start, its exit code)
    let missing = json!({ "message": "error gathering device information while adding custom device \"/dev/kvm\": no such file or directory" });
    let cases = [
        ("aarch64", 204, Value::Null, 0),
        ("x86_64", 500, missing, 0),
        ("x86_64", 204, Value::Null, 1),
    ];
    for (arch, started, answer, exit) in cases {
        let d = daemon(move |method, path, body| {
            // Only the probe may be created: nothing that carries the machine label.
            assert_eq!(body.pointer("/Labels/vm2api.machine"), None, "{path}");
            Some(match (method, path) {
                ("GET", "/version") => (200, json!({})),
                ("GET", "/info") => (
                    200,
                    json!({ "NCPU": 4, "MemTotal": 8_589_934_592u64, "Architecture": arch }),
                ),
                ("GET", p) if p.starts_with("/images/") => (200, json!({})),
                ("POST", p) if p.starts_with("/containers/create") => {
                    (201, json!({ "Id": "probe" }))
                }
                ("POST", "/containers/probe/start") => (started, answer.clone()),
                ("GET", "/containers/probe/json") => (
                    200,
                    json!({ "Id": "probe", "State": { "Running": false, "ExitCode": exit } }),
                ),
                ("GET", p) if p.starts_with("/containers/probe/logs") => (200, Value::Null),
                ("DELETE", _) => (204, Value::Null),
                _ => (404, json!({ "message": "?" })),
            })
        });
        let body = json!({ "kind": "kvm", "os": "debian-12", "cpus": 1, "memory_mb": 1024, "disk_gb": 20,
            "ssh_key": public_key("ssh-ed25519") });
        let e = d.machines.create(LOCAL, &body).await.unwrap_err();
        assert_eq!((e.status, e.code.as_str()), (409, "kvm_unavailable"));
        assert!(d.machines.jobs.lock().is_empty());
        let writes = d.writes();
        let count = |m: &str| writes.iter().filter(|c| c.starts_with(m)).count();
        assert_eq!(
            count("POST /containers/create"),
            count("DELETE /containers/probe")
        );
        assert_eq!(
            count("POST /containers/create"),
            usize::from(arch == "x86_64")
        );
    }
}

/// As if the host had just been asked whether it can run KVM.
fn can_run_kvm(d: &Daemon) {
    let known = (Instant::now(), KVM_HOST);
    d.machines.kvm_hosts.lock().insert(LOCAL.into(), known);
}

#[tokio::test]
async fn a_kvm_machine_docker_started_is_never_deleted() {
    let d = daemon(|method, path, body| {
        Some(match (method, path) {
            ("GET", "/version") => (200, json!({})),
            ("GET", p) if p.starts_with("/images/") => (200, json!({})),
            ("GET", p) if p.starts_with("/containers/json") => (200, json!([])),
            ("POST", p) if p.starts_with("/containers/create") => {
                let kind = body["Labels"][LABEL_KIND].as_str().unwrap();
                (201, json!({ "Id": kind }))
            }
            ("POST", "/containers/helper/start" | "/containers/kvm/start") => (204, Value::Null),
            ("GET", "/containers/helper/json") => (
                200,
                json!({ "Id": "helper", "State": { "Running": false, "ExitCode": 0 } }),
            ),
            ("GET", "/containers/kvm/json") => (
                200,
                json!({ "Id": "kvm", "State": { "Running": false, "ExitCode": 1 } }),
            ),
            ("GET", p) if p.contains("/logs") => (200, Value::Null),
            ("DELETE", _) => (204, Value::Null),
            _ => (404, json!({ "message": "?" })),
        })
    });
    can_run_kvm(&d);
    let body = json!({ "kind": "kvm", "os": "debian-12", "cpus": 1, "memory_mb": 1024, "disk_gb": 20,
        "ssh_key": public_key("ssh-ed25519") });
    d.machines.create(LOCAL, &body).await.unwrap();
    d.idle().await;
    let mut writes = d.writes();
    writes.retain(|c| c.starts_with("DELETE"));
    // Only what prepared the disk.
    assert_eq!(writes, ["DELETE /containers/helper?force=1&v=1"]);
    let job = d.machines.jobs.lock()[0].lock().to_json();
    assert_eq!(job["status"], "done", "{job}");
    assert!(
        job["notice"].as_str().unwrap().contains("退出码 1"),
        "{job}"
    );
}

/// A daemon with one KVM machine, `vm`: 1 core, 20 GB. `memory` = the container's limit each read
/// of it finds; the last one stays.
fn kvm_sized(state: &'static str, memory: Vec<u64>) -> Daemon {
    let reads = std::sync::atomic::AtomicUsize::new(0);
    let d = daemon(move |method, path, _| {
        let labels = json!({ LABEL_KIND: "kvm", LABEL_ID: "me" });
        Some(match (method, path) {
            ("GET", "/version") => (200, json!({})),
            ("GET", p) if p.starts_with("/containers/json") => (
                200,
                json!([{ "Id": "vm", "Names": ["/vm"], "State": state, "Labels": labels }]),
            ),
            ("GET", "/containers/vm/json") => {
                let n = reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let now = memory[n.min(memory.len() - 1)];
                (
                    200,
                    json!({ "Id": "vm", "Name": "/vm", "Config": { "Labels": labels },
                        "State": { "Status": state, "Running": state == "running" },
                        "HostConfig": { "NanoCpus": 1_000_000_000, "Memory": now } }),
                )
            }
            // The note with the disk's size comes after a tar header of 512 bytes.
            ("GET", p) if p.starts_with("/containers/vm/archive") => {
                (200, json!(format!("{}20", "-".repeat(511))))
            }
            ("POST", "/containers/vm/update") => (200, json!({})),
            _ => (404, json!({ "message": "?" })),
        })
    });
    can_run_kvm(&d);
    d
}

/// A guest with 1 GB: what its container has with QEMU's own share.
const ONE_GB: u64 = 1_342_177_280;

#[tokio::test]
async fn a_kvm_resize_is_checked_again_before_the_guest_is_shut_down() {
    let d = kvm_sized("running", vec![ONE_GB, 4 * ONE_GB]);
    let size = json!({ "cpus": 2, "memory_mb": 1024, "disk_gb": 20,
        "current": { "cpus": 1, "memory": 1_u64 << 30, "disk_gb": 20 } });
    d.machines.resize(LOCAL, "vm", &size).await.unwrap();
    d.idle().await;
    assert_eq!(d.writes(), Vec::<String>::new());
    let job = d.machines.jobs.lock()[0].lock().to_json();
    assert_eq!(job["error"], "这台机器的大小已经变了，请刷新后再改");
}

#[tokio::test]
async fn a_kvm_resize_starts_from_the_size_the_machine_has() {
    let d = kvm_sized("exited", vec![ONE_GB]);
    let shown = d.machines.list(LOCAL).await.unwrap()["machines"][0].clone();
    let current =
        |disk: Value| json!({ "cpus": shown["cpus"], "memory": shown["memory"], "disk_gb": disk });
    let size =
        |current: Value| json!({ "cpus": 2, "memory_mb": 1024, "disk_gb": 20, "current": current });
    for (disk, status) in [(json!(10), 409), (Value::Null, 409)] {
        let e = d.machines.resize(LOCAL, "vm", &size(current(disk))).await;
        assert_eq!(e.unwrap_err().status, status);
    }
    let e = d.machines.resize(LOCAL, "vm", &size(Value::Null)).await;
    assert_eq!(e.unwrap_err().status, 400);
    assert_eq!(d.writes(), Vec::<String>::new());
    let shown = current(shown["disk_gb"].clone());
    d.machines.resize(LOCAL, "vm", &size(shown)).await.unwrap();
    d.idle().await;
    assert_eq!(d.writes(), ["POST /containers/vm/update"]);
}

/// A daemon with one running KVM machine, `vm`: 1 core, 1 GB, 20 GB. `exit` = the code it ends with
/// when it is stopped; `helper` = what each read of a helper on its disk finds, the last one stays.
fn kvm_running(exit: i64, helper: Vec<(u16, Value)>) -> Daemon {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    let (up, reads) = (AtomicBool::new(true), AtomicUsize::new(0));
    let d = daemon(move |method, path, _| {
        Some(match (method, path) {
            ("GET", "/version") => (200, json!({})),
            ("GET", "/containers/vm/json") => {
                let up = up.load(Relaxed);
                let (status, code) = if up { ("running", 0) } else { ("exited", exit) };
                (
                    200,
                    json!({ "Id": "vm", "Name": "/vm",
                        "Config": { "Labels": { LABEL_KIND: "kvm", LABEL_ID: "me" } },
                        "State": { "Status": status, "Running": up, "ExitCode": code },
                        "HostConfig": { "NanoCpus": 1_000_000_000, "Memory": ONE_GB } }),
                )
            }
            ("GET", p) if p.starts_with("/containers/vm/archive") => {
                (200, json!(format!("{}20", "-".repeat(511))))
            }
            ("POST", p) if p.starts_with("/containers/vm/stop") => {
                up.store(false, Relaxed);
                (204, Value::Null)
            }
            ("POST", "/containers/vm/start") => {
                up.store(true, Relaxed);
                (204, Value::Null)
            }
            ("POST", "/containers/vm/update") => (200, json!({})),
            ("POST", p) if p.starts_with("/containers/create") => (201, json!({ "Id": "helper" })),
            ("GET", "/containers/helper/json") => {
                let n = reads.fetch_add(1, Relaxed);
                helper[n.min(helper.len() - 1)].clone()
            }
            ("POST", "/containers/helper/start") | ("DELETE", _) => (204, Value::Null),
            ("GET", p) if p.contains("/logs") => (200, Value::Null),
            _ => (404, json!({ "message": "?" })),
        })
    });
    can_run_kvm(&d);
    d
}

/// A resize of that machine to 2 cores and `disk` GB.
fn two_cores(disk: u32) -> Value {
    json!({ "cpus": 2, "memory_mb": 1024, "disk_gb": disk,
        "current": { "cpus": 1, "memory": 1_u64 << 30, "disk_gb": 20 } })
}

#[tokio::test]
async fn a_guest_that_was_cut_off_is_told_apart_from_one_that_shut_down() {
    for (exit, cut) in [(0, false), (137, true)] {
        for action in ["stop", "restart", "resize"] {
            let d = kvm_running(exit, Vec::new());
            let job = match action {
                "resize" => d.machines.resize(LOCAL, "vm", &two_cores(20)).await,
                _ => d.machines.power(LOCAL, "vm", action).await,
            };
            job.unwrap();
            d.idle().await;
            let job = d.machines.jobs.lock().first().map(|j| j.lock().to_json());
            assert_eq!(job.is_some(), cut, "{action}, exit code {exit}: {job:?}");
            if let Some(job) = job {
                assert_eq!(job["status"], "done", "{action}");
                let notice = job["notice"].as_str().unwrap();
                assert!(notice.contains("已强制断电"), "{action}: {notice}");
            }
        }
    }
}

#[tokio::test]
async fn a_guest_is_not_started_on_a_disk_nobody_knows_the_state_of() {
    let ended = |code: i64| {
        let state = json!({ "Status": "exited", "Running": false, "ExitCode": code });
        (200, json!({ "Id": "helper", "State": state }))
    };
    let unread = (500, json!({ "message": "?" }));
    let gone = (404, json!({ "message": "No such container: helper" }));
    // (what the reads of the helper find, whether the guest is started again, the error)
    let cases = [
        (vec![unread, ended(0)], true, None),
        (vec![ended(1)], true, Some("没有说明原因")),
        (vec![ended(137)], false, Some("没有自动开机")),
        (vec![gone], false, Some("没有自动开机")),
    ];
    for (helper, started, error) in cases {
        let case = format!("{helper:?}");
        let d = kvm_running(0, helper);
        let size = two_cores(30);
        d.machines.resize(LOCAL, "vm", &size).await.unwrap();
        d.idle().await;
        let writes = d.writes();
        let start = writes.iter().any(|c| c == "POST /containers/vm/start");
        assert_eq!(start, started, "{case}: {writes:?}");
        let job = d.machines.jobs.lock().first().map(|j| j.lock().to_json());
        assert_eq!(job.is_some(), error.is_some(), "{case}: {job:?}");
        if let (Some(job), Some(error)) = (job, error) {
            let told = job["error"].as_str().unwrap();
            assert!(told.contains(error), "{case}: {told}");
        }
    }
}

#[tokio::test]
async fn a_taken_ssh_port_is_skipped() {
    // A program outside Docker has the port: Docker 29.8, then older wordings.
    for taken in [
        "failed to bind host port 0.0.0.0:12200/tcp: address already in use",
        "failed to bind host port for 0.0.0.0:12200:172.17.0.2:22/tcp: address already in use",
        "Error starting userland proxy: listen tcp4 0.0.0.0:12200: bind: address already in use",
    ] {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let ports = asked.clone();
        let d = daemon(move |method, path, body| {
            Some(match (method, path) {
                ("GET", "/version") => (200, json!({})),
                ("GET", p) if p.starts_with("/images/") => (200, json!({})),
                ("GET", p) if p.starts_with("/containers/json") => (200, json!([])),
                ("POST", p) if p.starts_with("/containers/create") => {
                    let kind = body["Labels"][LABEL_KIND].as_str().unwrap();
                    if kind == "kvm" {
                        ports.lock().push(ssh_port(body).unwrap());
                    }
                    (201, json!({ "Id": kind }))
                }
                ("POST", "/containers/kvm/start") if ports.lock().len() == 1 => {
                    (500, json!({ "message": format!("driver failed: {taken}") }))
                }
                ("POST", _) | ("DELETE", _) => (204, Value::Null),
                ("GET", "/containers/helper/json") => (
                    200,
                    json!({ "Id": "helper", "State": { "Running": false, "ExitCode": 0 } }),
                ),
                ("GET", "/containers/kvm/json") => {
                    (200, json!({ "Id": "kvm", "State": { "Running": true } }))
                }
                ("GET", p) if p.contains("/logs") => (200, Value::Null),
                _ => (404, json!({ "message": "?" })),
            })
        });
        can_run_kvm(&d);
        let body = json!({ "kind": "kvm", "os": "debian-12", "cpus": 1, "memory_mb": 1024, "disk_gb": 20,
            "ssh_key": public_key("ssh-ed25519") });
        d.machines.create(LOCAL, &body).await.unwrap();
        d.idle().await;
        assert_eq!(*asked.lock(), [12_200, 12_201], "{taken}");
        assert!(d.machines.jobs.lock().is_empty(), "{taken}");
    }
}

#[tokio::test]
async fn a_disk_whose_machine_is_there_is_not_deleted_as_a_leftover() {
    // What each look for the disk's containers finds; the last one stays.
    let cases = [
        // Refused right away, and refused by the job: the machine appeared in between.
        (vec![vec!["helper", "kvm"]], false),
        (vec![vec!["helper"], vec!["helper", "kvm"]], false),
        (vec![vec!["helper"]], true),
    ];
    for (looks, deleted) in cases {
        let case = format!("{looks:?}");
        let n = std::sync::atomic::AtomicUsize::new(0);
        let d = daemon(move |method, path, _| {
            Some(match (method, path) {
                ("GET", "/version") => (200, json!({})),
                ("GET", "/volumes/vm2api-machine-me") => (
                    200,
                    json!({ "Labels": { LABEL_KIND: "kvm", LABEL_ID: "me" } }),
                ),
                ("GET", p) if p.starts_with("/containers/json") => {
                    let n = n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let row = |kind: &&str| json!({ "Id": kind, "State": "running", "Labels": { LABEL_KIND: kind, LABEL_ID: "me" } });
                    let rows: Vec<Value> = looks[n.min(looks.len() - 1)].iter().map(row).collect();
                    (200, json!(rows))
                }
                ("DELETE", _) => (204, Value::Null),
                _ => (404, json!({ "message": "?" })),
            })
        });
        let asked = d.machines.remove(LOCAL, "vm2api-machine-me").await;
        d.idle().await;
        if deleted {
            let gone = [
                "DELETE /containers/helper?force=1&v=1",
                "DELETE /volumes/vm2api-machine-me",
            ];
            assert_eq!(d.writes(), gone, "{case}");
            continue;
        }
        assert_eq!(d.writes(), Vec::<String>::new(), "{case}");
        let told = match asked {
            Err(e) => {
                assert_eq!((e.status, e.code.as_str()), (409, "machine_exists"));
                e.message
            }
            Ok(_) => d.machines.jobs.lock()[0].lock().error.clone().unwrap(),
        };
        assert!(told.contains("请刷新"), "{case}: {told}");
    }
}

#[tokio::test]
async fn a_volume_that_is_not_this_machines_is_never_deleted() {
    // No label at all, and another machine's label.
    for labels in [
        Value::Null,
        json!({ LABEL_KIND: "kvm", LABEL_ID: "someone-else" }),
    ] {
        let d = daemon(move |method, path, _| {
            assert_eq!(method, "GET", "nothing may be written: {method} {path}");
            Some(match path {
                "/containers/vm/json" => (
                    200,
                    json!({ "Id": "vm", "Name": "/vm", "State": { "Status": "running" },
                        "Config": { "Labels": { LABEL_KIND: "kvm", LABEL_ID: "me" } },
                        "Mounts": [{ "Type": "volume", "Name": "db-data", "Destination": "/vm" }] }),
                ),
                // The mounted volume, and a disk named directly in the request.
                "/volumes/db-data" | "/volumes/vm2api-machine-db" => {
                    (200, json!({ "Name": "x", "Labels": labels }))
                }
                _ => (404, json!({ "message": "no such volume" })),
            })
        });
        for reference in ["vm", "vm2api-machine-db"] {
            let e = d.machines.remove(LOCAL, reference).await.unwrap_err();
            assert_eq!((e.status, e.code.as_str()), (403, "not_a_machine"));
        }
        assert_eq!(d.writes(), Vec::<String>::new());
    }
}

#[test]
fn a_kvm_machine_has_no_identity_and_no_privilege() {
    let body = json!({ "os": "debian-12", "name": "Web_1", "ports": ["8080:80", "53:53/udp"] });
    let size = KvmSize {
        cpus: 2.0,
        memory_mb: 1024.0,
        disk_gb: 20.0,
    };
    let spec = kvm_spec("abcdef012345", &body, &SYSTEMS[0], &size, 12_201).unwrap();
    let labels = json!({ LABEL_KIND: "kvm", LABEL_ID: "abcdef012345", LABEL_OS: "debian-12", LABEL_NAME: "Web_1" });
    let port = |p: u32| json!([{ "HostIp": "", "HostPort": p.to_string() }]);
    assert_eq!(
        spec.body,
        json!({
            "Image": spec.image, "Cmd": ["run"], "Labels": labels, "StopTimeout": 90,
            "Env": ["FORWARDS=tcp:22 udp:53 tcp:80", "OVERHEAD_MB=256", "STOP_SECONDS=90"],
            "ExposedPorts": { "22/tcp": {}, "53/udp": {}, "80/tcp": {} },
            "HostConfig": {
                "PortBindings": { "22/tcp": port(12_201), "53/udp": port(53), "80/tcp": port(8080) },
                "RestartPolicy": { "Name": "unless-stopped" },
                "Devices": [{ "PathOnHost": "/dev/kvm", "PathInContainer": "/dev/kvm", "CgroupPermissions": "rw" }],
                "CapDrop": ["ALL"], "CapAdd": ["SETUID", "SETGID"], "SecurityOpt": ["no-new-privileges"],
                "CgroupnsMode": "private",
                "LogConfig": { "Type": "json-file", "Config": { "max-size": "10m", "max-file": "2" } },
                "Mounts": [{ "Type": "volume", "Source": "vm2api-machine-abcdef012345", "Target": "/vm",
                    "VolumeOptions": { "Labels": labels } }],
                "NanoCpus": 2_000_000_000i64, "Memory": 1_342_177_280i64, "MemorySwap": 1_342_177_280i64,
            },
        })
    );
    for flag in ["-smbios", "-uuid", "tcg", "mac=", "/usr/sbin/sshd"] {
        assert!(!SCRIPT.contains(flag), "{flag}");
    }
}

#[test]
fn only_one_public_key_is_accepted() {
    let good = public_key("ssh-ed25519");
    assert_eq!(
        ssh_key(&json!({ "ssh_key": format!(" {good}\n") })).unwrap(),
        good
    );
    for bad in [
        String::new(),
        "-----BEGIN OPENSSH PRIVATE KEY-----".into(),
        "ssh-ed25519 not-base64!".into(),
        // The key inside is of another kind than the line says.
        public_key("ssh-rsa"),
        format!("command=\"id\" {good}"),
        format!("{good}\n{good}"),
    ] {
        let e = ssh_key(&json!({ "ssh_key": bad })).expect_err(&bad);
        assert_eq!((e.status, e.code.as_str()), (400, "invalid_ssh_key"));
    }
}

#[test]
fn guest_memory_is_unknown_until_the_guest_reports_it() {
    let read = |updated: u64, available: u64| {
        let stats = json!({ "return": { "last-update": updated, "stats": { "stat-available-memory": available } } });
        guest_status(&format!(
            "{{\"ssh\":true,\"now\":1000}}\n{{\"QMP\":{{}}}}\n{{\"return\":{{}}}}\n{stats}\n"
        ))
    };
    assert_eq!(read(995, 500), (Some(true), Some(500.0)));
    // No balloon driver yet, a figure the guest does not have, and a guest that stopped answering.
    assert_eq!(read(0, 500), (Some(true), None));
    assert_eq!(read(995, u64::MAX), (Some(true), None));
    assert_eq!(read(900, 500), (Some(true), None));
    assert_eq!(guest_status(""), (None, None));
}
