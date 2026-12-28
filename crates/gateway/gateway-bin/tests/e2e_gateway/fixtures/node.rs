//! A slot control plane with two cluster nodes that exist only as an SSH session answering the
//! node scripts and the Docker API.

use super::TempDir;
use super::pg::TestPg;
use gateway_bin::codex_supervisor::CodexKernelSupervisor;
use gateway_bin::cp_wire::host::{self, HostInputs, HostPlane};
use gateway_bin::cp_wire::slots::{self, SlotAssembleInputs, SlotPlane};
use gateway_bin::cp_wire::telemetry::WorkerHealthCache;
use gateway_bin::{GatewayConfig, WiredGatewayRuntime};
use parking_lot::Mutex;
use scheduler_core::{EngineOptions, SchedulerEngine};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::oneshot;
use vm2_cluster::SshError;
use vm2_cluster::ssh::session::{BoxFut, BoxIo, ExecChannel, SshSession};
use vm2_cluster::ssh::sftp::{FileAttrs, Handle, Sftp, SftpError};
use vm2_slot::jscompat_local::json::JsObject;
use vm2_slot::vm_file::{VmWriteHook, set_process_write_hook};

pub(crate) const GENERATION: &str = "gen-1";

/// Created containers: name to the create body.
type Containers = Mutex<BTreeMap<String, Value>>;

/// The process-wide record write hook as it was before a rig installed its own. One rig at a
/// time: rigs that overlap would put back each other's.
struct WriteHook {
    previous: Option<Arc<dyn VmWriteHook>>,
    _turn: tokio::sync::MutexGuard<'static, ()>,
}

impl WriteHook {
    async fn take() -> Self {
        static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let turn = TURN.lock().await;
        Self {
            previous: set_process_write_hook(None),
            _turn: turn,
        }
    }
}

impl Drop for WriteHook {
    fn drop(&mut self) {
        set_process_write_hook(self.previous.take());
    }
}

/// SFTP that accepts every write.
struct FakeSftp;

fn done<'a, T: Send + 'a>(value: T) -> BoxFut<'a, Result<T, SftpError>> {
    Box::pin(async move { Ok(value) })
}

impl Sftp for FakeSftp {
    fn open_excl(&self, _: &str, _: u32) -> BoxFut<'_, Result<Handle, SftpError>> {
        done(vec![1])
    }
    fn write<'a>(
        &'a self,
        _: &'a Handle,
        _: u64,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<(), SftpError>> {
        done(())
    }
    fn fchmod<'a>(&'a self, _: &'a Handle, _: u32) -> BoxFut<'a, Result<(), SftpError>> {
        done(())
    }
    fn fchown<'a>(&'a self, _: &'a Handle, _: u32, _: u32) -> BoxFut<'a, Result<(), SftpError>> {
        done(())
    }
    fn close<'a>(&'a self, _: &'a Handle) -> BoxFut<'a, Result<(), SftpError>> {
        done(())
    }
    fn rename<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, Result<(), SftpError>> {
        done(())
    }
    fn unlink<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<(), SftpError>> {
        done(())
    }
    fn lstat<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<FileAttrs, SftpError>> {
        done(FileAttrs::default())
    }
    fn readlink<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<String, SftpError>> {
        done(String::new())
    }
    fn symlink<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, Result<(), SftpError>> {
        done(())
    }
    fn is_closed(&self) -> bool {
        false
    }
}

pub(crate) struct FakeNode {
    conn_id: u64,
    containers: Arc<Containers>,
    /// Awaited while a slot start prepares its directory: after the start took its exit from the
    /// pool, before it reads the IPv6 switch.
    pub(crate) during_prepare: Mutex<Option<BoxFut<'static, ()>>>,
}

impl FakeNode {
    fn new(conn_id: u64) -> Arc<Self> {
        Arc::new(Self {
            conn_id,
            containers: Arc::default(),
            during_prepare: Mutex::new(None),
        })
    }
}

/// Exit status and stdout of one node script.
fn script_answer(command: &str) -> (i64, String) {
    if command.contains("BOUND_GEN") {
        (0, format!("BOUND_GEN:{GENERATION}\n"))
    } else if command.contains("echo MATCH") {
        (0, "MATCH\n".into())
    } else if command.contains("uname -s") {
        (0, "0\n0\n/root\nsudo\nLinux\n".into())
    } else if command.contains("exit 3") {
        // Reading or hashing a remote file: there is none yet.
        (3, String::new())
    } else {
        (0, String::new())
    }
}

impl SshSession for FakeNode {
    fn conn_id(&self) -> u64 {
        self.conn_id
    }
    fn exec(&self, command: &str) -> BoxFut<'_, Result<ExecChannel, SshError>> {
        let (code, stdout) = script_answer(command);
        let pause = if command.contains("BOUND_GEN") {
            self.during_prepare.lock().take()
        } else {
            None
        };
        Box::pin(async move {
            if let Some(pause) = pause {
                pause.await;
            }
            let (io, mut far) = tokio::io::duplex(4096);
            far.write_all(stdout.as_bytes()).await.unwrap();
            let (status, exit) = oneshot::channel();
            let _ = status.send(Some(code));
            Ok(ExecChannel {
                io: Box::new(io),
                stderr: Box::new(tokio::io::empty()),
                exit,
            })
        })
    }
    fn streamlocal(&self, socket_path: &str) -> BoxFut<'_, Result<BoxIo, SshError>> {
        let docker = socket_path == vm2_slot::docker_engine::DOCKER_SOCKET_PATH;
        let containers = self.containers.clone();
        Box::pin(async move {
            if !docker {
                return Err(SshError::new("no such socket"));
            }
            let (io, far) = tokio::io::duplex(64 * 1024);
            tokio::spawn(serve_docker(far, containers));
            Ok(Box::new(io) as BoxIo)
        })
    }
    fn direct_tcpip(&self, _: &str, _: u16) -> BoxFut<'_, Result<BoxIo, SshError>> {
        Box::pin(async { Err(SshError::new("no tcp")) })
    }
    fn sftp(&self) -> BoxFut<'_, Result<Arc<dyn Sftp>, SshError>> {
        Box::pin(async { Ok(Arc::new(FakeSftp) as Arc<dyn Sftp>) })
    }
    fn is_closed(&self) -> bool {
        false
    }
    fn closed(&self) -> BoxFut<'_, ()> {
        Box::pin(std::future::pending())
    }
    fn close(&self) {}
}

/// One Docker API request per connection.
async fn serve_docker(mut io: DuplexStream, containers: Arc<Containers>) {
    let mut request = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut wanted: Option<usize> = None;
    while wanted.is_none_or(|n| request.len() < n) {
        match io.read(&mut chunk).await {
            Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
            _ => return,
        }
        if wanted.is_none()
            && let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
            let body = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse::<usize>().unwrap());
            wanted = Some(end + 4 + body);
        }
    }
    let text = String::from_utf8_lossy(&request);
    let mut line = text.lines().next().unwrap_or("").split(' ');
    let (method, target) = (line.next().unwrap_or(""), line.next().unwrap_or(""));
    let sent = text.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    let sent = serde_json::from_str(sent).unwrap_or(Value::Null);
    let (status, body) = docker_answer(method, target, sent, &containers);
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let _ = io
        .write_all(
            format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await;
}

fn docker_answer(method: &str, target: &str, sent: Value, containers: &Containers) -> (u16, Value) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method, parts.as_slice()) {
        ("GET", ["version"]) => (200, json!({ "Version": "29.0.0" })),
        ("GET", ["info"]) => (
            200,
            json!({ "Architecture": "x86_64", "MemTotal": 68_719_476_736_u64 }),
        ),
        ("GET", ["images", _, "json"]) => (200, json!({ "Id": "sha256:slot" })),
        ("GET", ["networks", name]) => (
            200,
            json!({
                "Id": "net", "Name": name, "Driver": "bridge",
                "IPAM": { "Config": [{ "Subnet": "172.30.0.0/24", "Gateway": "172.30.0.1" }] },
            }),
        ),
        ("GET", ["containers", name, "json"]) => match containers.lock().get(*name) {
            Some(created) => (
                200,
                json!({
                    "Id": name, "Name": format!("/{name}"),
                    "State": { "Running": true, "Status": "running" },
                    "Config": created, "HostConfig": created["HostConfig"],
                    "NetworkSettings": { "Networks": {} },
                }),
            ),
            None => (
                404,
                json!({ "message": format!("No such container: {name}") }),
            ),
        },
        ("POST", ["containers", "create"]) => {
            let name = query.split('&').find_map(|q| q.strip_prefix("name="));
            containers
                .lock()
                .insert(name.unwrap_or("").to_owned(), sent);
            (201, json!({ "Id": name }))
        }
        ("POST", ["containers", _, "start" | "restart"]) => (204, Value::Null),
        ("DELETE", ["containers", name]) => {
            containers.lock().remove(*name);
            (204, Value::Null)
        }
        _ => (
            500,
            json!({ "message": format!("unexpected {method} {target}") }),
        ),
    }
}

/// The slot plane of a leader with nodes `node-a` and `node-b`, and one slot on `node-a` whose
/// exit is the IPv6 proxy `px6`.
pub(crate) struct NodeRig {
    pub(crate) plane: SlotPlane,
    pub(crate) engine: Arc<SchedulerEngine>,
    pub(crate) routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub(crate) node_a: Arc<FakeNode>,
    _host: Arc<HostPlane>,
    wired: WiredGatewayRuntime,
    pg: TestPg,
    _write_hook: WriteHook,
    _dirs: [TempDir; 2],
}

impl NodeRig {
    /// `None` without a test database. `slot` is merged over the common record fields.
    pub(crate) async fn open(tag: &str, id: &str, slot: Value) -> Option<Self> {
        use vm2_store::migrations::{LockScope, MigrateOptions, MigrationSource, apply_migrations};

        let write_hook = WriteHook::take().await;
        let pg = TestPg::open(tag).await?;
        let tmp = TempDir::new(tag);
        // Unix socket paths are short; the default temp directory may not be.
        let sockets = TempDir {
            path: PathBuf::from(format!("/tmp/kn6-{}-{tag}", std::process::id())),
        };
        let root = tmp.path.clone();
        let cfg = GatewayConfig {
            project_root: root.clone(),
            data_dir: root.join("data"),
            routing_file: root.join("routing.json"),
            database_url: Some(pg.url.clone()),
            ..Default::default()
        };
        apply_migrations(
            &cfg.to_store_config(),
            &MigrateOptions {
                source: MigrationSource::Embedded,
                lock_scope: LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "INSERT INTO cluster_nodes (id, label, host, username, auth_type, host_key_alg,
                                            host_key_sha256, created_at, updated_at)
                 VALUES ('node-a', 'A', '192.0.2.1', 'root', 'key', 'ssh-ed25519', 'x', 'now', 'now'),
                        ('node-b', 'B', '192.0.2.2', 'root', 'key', 'ssh-ed25519', 'x', 'now', 'now')",
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO proxies (id, protocol, host, port, status, enabled, bound_vm_id,
                                      created_at, updated_at)
                 VALUES ('px6', 'socks5', '2001:db8::1', 1080, 'ok', 1, $1, 'now', 'now')",
                &[&id],
            )
            .await
            .unwrap();
        drop(client);

        // The slot image is named after these programs; a node accepts only linux/amd64 ones.
        let mut elf = vec![0u8; 64];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[18] = 62;
        for program in [
            "bin/kin-kernel",
            "bin/kin-oauth-auth",
            "bin/kin-codex-kernel",
            "share/wrap-cli/cli-node",
            "cluster-bin-amd64/kin-proxy",
        ] {
            let path = root.join(program);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, &elf).unwrap();
        }
        let routing_doc = json!({ "inference": { "eager_start": false } });
        fs::create_dir_all(&cfg.data_dir).unwrap();
        fs::write(&cfg.routing_file, routing_doc.to_string()).unwrap();
        let mut record = json!({
            "id": id, "name": id, "status": "running", "node_id": "node-a",
            "kernel": "debian-12", "slot_generation": GENERATION,
            "created_at": "2026-01-01T00:00:00.000Z",
            "machine": { "memory": "1g" },
            "proxy": { "id": "px6", "scheme": "socks5", "host": "2001:db8::1", "port": 1080 },
        });
        for (key, value) in slot.as_object().unwrap() {
            record[key.as_str()] = value.clone();
        }
        fs::create_dir_all(root.join("vms").join(id)).unwrap();
        fs::write(
            root.join("vms").join(format!("{id}.json")),
            record.to_string(),
        )
        .unwrap();

        let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
        let wired = WiredGatewayRuntime::open(&cfg, engine.clone())
            .await
            .unwrap();
        let store = vm2_store::Store::from_gateway(&wired.store);
        let env = vm2_core::EnvMap::from_pairs([
            (
                "VM2API_CLUSTER_SOCKET_DIR",
                sockets.path.to_string_lossy().into_owned(),
            ),
            (
                "VM2D_DOCKER_SOCKET",
                sockets
                    .path
                    .join("no-docker.sock")
                    .to_string_lossy()
                    .into_owned(),
            ),
        ]);
        let plane = slots::assemble(SlotAssembleInputs {
            env: &env,
            project_root: root.clone(),
            data_dir: cfg.data_dir.clone(),
            store: &store,
            lifecycle_flusher: vm2_store::flushers::LifecycleFlusher::new(store.clone()),
            costs: wired.store.observability.clone(),
            sched: engine.clone(),
            role: Arc::new(vm2_core::RoleCell::new(vm2_core::Role::Leader)),
            on_resync: Arc::new(|_: &str| {}),
            leader: true,
        })
        .await
        .unwrap();
        let routing: Arc<dyn Fn() -> Value + Send + Sync> = Arc::new(move || routing_doc.clone());
        let host = Arc::new(
            host::assemble(HostInputs {
                env: &env,
                project_root: root.clone(),
                store: &store,
                plane: &plane,
                routing: routing.clone(),
                routing_file: cfg.routing_file.clone(),
                sched: engine.clone(),
                health: Arc::new(WorkerHealthCache::default()),
                codex_supervisor: Arc::new(CodexKernelSupervisor::new(root)),
                model_policy_models: Default::default(),
                persist_patch: None,
                tags_on_change: None,
            })
            .await,
        );
        host::attach(&plane, &host);
        let node_a = FakeNode::new(1);
        for (id, node) in [("node-a", node_a.clone()), ("node-b", FakeNode::new(2))] {
            plane
                .cluster
                .install_test_link(id, node, Arc::new(AtomicUsize::new(0)));
        }
        Some(Self {
            plane,
            engine,
            routing,
            node_a,
            _host: host,
            wired,
            pg,
            _write_hook: write_hook,
            _dirs: [tmp, sockets],
        })
    }

    /// The panel's IPv6 switch.
    pub(crate) async fn set_ipv6(&self, on: bool) {
        let patch = JsObject::new().with("ipv6_enabled", on);
        let mut ctl = self.plane.proxies.ctl.lock().await;
        ctl.pool.update_config(&patch).unwrap();
    }

    /// Takes the pool lock and keeps it for `time`; ready once the lock is taken.
    pub(crate) fn hold_pool(&self, time: Duration) -> BoxFut<'static, ()> {
        let proxies = self.plane.proxies.clone();
        Box::pin(async move {
            let (taken, ready) = oneshot::channel();
            tokio::spawn(async move {
                let _ctl = proxies.ctl.lock().await;
                let _ = taken.send(());
                tokio::time::sleep(time).await;
            });
            ready.await.unwrap();
        })
    }

    pub(crate) fn record(&self, id: &str) -> JsObject {
        self.plane.vm_store.read(id).unwrap().unwrap()
    }

    pub(crate) async fn close(mut self) {
        self.wired.stop_background_jobs();
        drop(self.wired);
        self.pg.cleanup().await;
    }
}
