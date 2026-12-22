//! Machines against a fake daemon on a Unix socket: what is refused, what a failure leaves behind,
//! and that one stuck machine does not take the others with it.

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
/// created with. `start` answers its start; `inspect` its state, read by read.
fn creating(
    start: Option<(u16, Value)>,
    inspect: impl Fn(usize) -> (u16, Value) + Send + Sync + 'static,
) -> Daemon {
    let labels = Mutex::new(Value::Null);
    let reads = std::sync::atomic::AtomicUsize::new(0);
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
                let n = reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (status, mut doc) = inspect(n);
                doc["Id"] = json!("half");
                doc["Config"] = json!({ "Labels": labels.lock().clone() });
                (status, doc)
            }
            ("GET", p) if p.starts_with("/containers/half/logs") => (200, Value::Null),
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
    let d = creating(Some((500, taken)), |_| (200, json!({})));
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
                    { "Id": "unmarked", "Labels": { LABEL_ID: "me" } },
                    { "Id": "other", "Labels": { LABEL_KIND: "docker", LABEL_ID: "someone-else" } },
                ]),
            ),
            _ => (204, Value::Null),
        })
    });
    let docker = d.machines.engine(LOCAL).await.unwrap();
    let swept = sweep(&docker, "me").await;
    assert_eq!(d.writes(), ["DELETE /containers/ours?force=1&v=1"]);
    assert_eq!(swept.unwrap_err().code, "not_a_machine");
}

#[tokio::test]
async fn only_a_machine_that_surely_failed_is_deleted() {
    type Reads = fn(usize) -> (u16, Value);
    fn up(restarts: usize) -> (u16, Value) {
        (
            200,
            json!({ "State": { "Running": true, "Restarting": false }, "RestartCount": restarts }),
        )
    }
    fn unreadable() -> (u16, Value) {
        (500, json!({ "message": "boom" }))
    }
    // (what the reads after the start say, deleted, the job left on the page)
    let cases: [(&str, Reads, bool, Value); 7] = [
        ("never readable", |_| unreadable(), false, json!("done")),
        (
            "unreadable once",
            |n| if n == 0 { unreadable() } else { up(0) },
            false,
            Value::Null,
        ),
        ("restarted once, runs", |_| up(1), false, Value::Null),
        (
            "restarted a few times, runs",
            |n| up(n.min(3) + 1),
            false,
            Value::Null,
        ),
        (
            "restarted, then unreadable",
            |n| if n == 0 { up(1) } else { unreadable() },
            false,
            json!("done"),
        ),
        ("keeps restarting", |n| up(n + 1), true, json!("failed")),
        (
            "exited",
            |_| (200, json!({ "State": { "Running": false, "ExitCode": 3 } })),
            true,
            json!("failed"),
        ),
    ];
    let mut got = Vec::new();
    let mut want = Vec::new();
    for (name, reads, deleted, status) in cases {
        let d = creating(Some((204, Value::Null)), reads);
        d.machines.create(LOCAL, &debian()).await.unwrap();
        d.idle().await;
        let gone = d.writes().iter().any(|c| c.starts_with("DELETE"));
        let jobs = d.machines.list(LOCAL).await.unwrap()["jobs"].clone();
        got.push((name, gone, jobs[0]["status"].clone()));
        want.push((name, deleted, status));
    }
    assert_eq!(got, want);
}

#[tokio::test]
async fn a_start_without_an_answer_is_settled_by_the_machines_state() {
    // Still `created`: Docker may be about to start it, so nothing is known to have failed.
    for (status, deleted) in [("running", false), ("exited", true), ("created", false)] {
        let state = json!({ "State": { "Status": status, "Running": status == "running" } });
        let d = creating(Some((0, Value::Null)), move |_| (200, state.clone()));
        d.machines.create(LOCAL, &debian()).await.unwrap();
        d.idle().await;
        let gone = d.writes().iter().any(|c| c.starts_with("DELETE"));
        assert_eq!(gone, deleted, "{status}");
        // Not blamed on the image when it was the start that failed.
        let left = d.machines.jobs.lock().first().map(|j| j.lock().to_json());
        let error = left.map(|j| j["error"].as_str().unwrap_or("").to_string());
        assert!(!error.is_some_and(|e| e.contains("常驻程序")));
    }
}

#[tokio::test]
async fn a_machine_being_created_cannot_be_operated_on() {
    // The start never answers: the create stays in progress.
    let d = creating(None, |_| (200, json!({ "State": { "Running": true } })));
    d.machines.create(LOCAL, &debian()).await.unwrap();
    for _ in 0..200 {
        if d.writes().iter().any(|c| c.ends_with("/start")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let before = d.writes();
    let m = &d.machines;
    let size = json!({ "cpus": 1, "memory_mb": 512 });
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

#[tokio::test]
async fn what_docker_warns_about_a_resize_is_shown() {
    let d = daemon(|method, path, _| {
        Some(match (method, path) {
            ("GET", "/version") => (200, json!({})),
            ("GET", "/info") => (200, json!({ "NCPU": 4, "MemTotal": 8_589_934_592u64 })),
            ("GET", "/containers/vm/json") => (
                200,
                json!({ "Id": "vm", "Name": "/vm", "Config": { "Labels": { LABEL_KIND: "docker", LABEL_ID: "me" } } }),
            ),
            ("POST", "/containers/vm/update") => {
                (200, json!({ "Warnings": ["no swap limit support"] }))
            }
            _ => (404, json!({ "message": "?" })),
        })
    });
    let size = json!({ "cpus": 1, "memory_mb": 512 });
    d.machines.resize(LOCAL, "vm", &size).await.unwrap();
    d.idle().await;
    let job = d.machines.jobs.lock().first().map(|j| j.lock().to_json());
    let job = job.expect("the warning stays on the page");
    assert_eq!(
        (&job["status"], &job["error"]),
        (&json!("done"), &Value::Null)
    );
    let notice = job["notice"].as_str().unwrap();
    assert!(notice.contains("no swap limit support"), "{notice}");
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
