//! `slotHost(vm).dockerApi()`: the Docker Engine that runs a slot — the local daemon, or a
//! cluster node's daemon over its SSH link (vm2-cluster `ClusterManager::docker`). Every port in
//! this crate reaches containers through [`SlotDocker`], so local and node slots share one path
//! (as Node's `docker-remote.mjs` does).
//!
//! "Not found" is only an Engine 404 that names the object (vm2-slot's Engine client); every
//! other failure is an error, never "absent".

use crate::BoxFut;
use bytes::Bytes;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use vm2_cluster::docker_ssh::SshDockerConnector;
use vm2_slot::docker_engine::{
    DockerConnector, Engine, EngineError, ExecCaptured, ExecSpec, Hijacked, UnixConnector,
};
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::slot_exec::SlotRun;

/// One daemon.
#[derive(Clone)]
pub enum SlotDocker {
    Local(Arc<Engine<UnixConnector>>),
    Node(Arc<Engine<SshDockerConnector>>),
}

macro_rules! each {
    ($self:ident, $e:ident => $body:expr) => {
        match $self {
            SlotDocker::Local($e) => $body,
            SlotDocker::Node($e) => $body,
        }
    };
}

/// A raw TTY / stream exec turned into channels (`TtySession`-like).
pub struct ExecPipe {
    pub exec_id: String,
    pub output: mpsc::Receiver<Bytes>,
    pub input: mpsc::Sender<Bytes>,
}

/// Pump a hijacked exec: output chunks into `output` (closed at EOF), `input` into the stream
/// (dropping the sender half-closes the write side). `frames` = demultiplex Docker's 8-byte
/// frame headers (non-TTY streams); stderr frames are delivered like stdout.
fn pump<IO>(exec_id: String, h: Hijacked<IO>, frames: bool) -> ExecPipe
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, out_rx) = mpsc::channel::<Bytes>(64);
    let (in_tx, mut in_rx) = mpsc::channel::<Bytes>(256);
    let Hijacked { io, leftover } = h;
    let exec_log = exec_id.clone();
    let (mut rd, mut wr) = tokio::io::split(io);
    tokio::spawn(async move {
        while let Some(b) = in_rx.recv().await {
            if wr.write_all(&b).await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    });
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut dec = vm2_slot::docker_engine::FrameDecoder::default();
        let mut first = Some(leftover);
        loop {
            let chunk = match first.take() {
                Some(l) if !l.is_empty() => l,
                _ => {
                    let mut buf = vec![0u8; 16 * 1024];
                    match rd.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.truncate(n);
                            buf
                        }
                    }
                }
            };
            let parts: Vec<Vec<u8>> = if frames {
                let mut keep = Vec::new();
                for f in dec.push(&chunk) {
                    if f.stream == 2 {
                        // `onStderr`: logged, never mixed into the byte stream.
                        let t = String::from_utf8_lossy(&f.data);
                        tracing::warn!(exec = %exec_log, "[exec-stream] {}", t.trim().chars().take(200).collect::<String>());
                    } else if !f.data.is_empty() {
                        keep.push(f.data);
                    }
                }
                keep
            } else {
                vec![chunk]
            };
            for p in parts {
                if out_tx.send(Bytes::from(p)).await.is_err() {
                    return;
                }
            }
        }
    });
    ExecPipe {
        exec_id,
        output: out_rx,
        input: in_tx,
    }
}

async fn open_tty_on<C: DockerConnector>(
    e: &Engine<C>,
    container: &str,
    spec: &ExecSpec,
    cols: u32,
    rows: u32,
) -> Result<ExecPipe, EngineError> {
    let (id, h) = e.open_exec_tty(container, spec, cols, rows).await?;
    Ok(pump(id, h, false))
}

async fn open_stream_on<C: DockerConnector>(
    e: &Engine<C>,
    container: &str,
    cmd: &[String],
    env: &[String],
    user: &str,
) -> Result<ExecPipe, EngineError> {
    let (id, h) = e.open_exec_stream(container, cmd, env, user).await?;
    Ok(pump(id, h, true))
}

fn js(v: &Value) -> JsValue {
    from_serde(v)
}

impl SlotDocker {
    pub async fn inspect_container(&self, id: &str) -> Result<Option<Value>, EngineError> {
        each!(self, e => e.inspect_container(id).await.map(|o| o.map(|d| to_serde(&d))))
    }

    pub async fn run_in_slot(
        &self,
        vm: &Value,
        run: &SlotRun,
    ) -> Result<ExecCaptured, EngineError> {
        let v = js(vm);
        each!(self, e => vm2_slot::slot_exec::run_in_slot(e, &v, run).await)
    }

    pub async fn exec_capture(
        &self,
        container: &str,
        spec: &ExecSpec,
        timeout: Duration,
        max_output: usize,
    ) -> Result<ExecCaptured, EngineError> {
        each!(self, e => e.exec_capture(container, spec, timeout, max_output).await)
    }

    pub async fn exec_detached(&self, container: &str, spec: &ExecSpec) -> Result<(), EngineError> {
        each!(self, e => e.exec_detached(container, spec).await)
    }

    pub async fn inspect_exec(
        &self,
        exec_id: &str,
        timeout: Duration,
    ) -> Result<Value, EngineError> {
        each!(self, e => e.inspect_exec(exec_id, timeout).await.map(|d| to_serde(&d)))
    }

    pub async fn open_tty(
        &self,
        container: &str,
        spec: &ExecSpec,
        cols: u32,
        rows: u32,
    ) -> Result<ExecPipe, EngineError> {
        each!(self, e => open_tty_on(e, container, spec, cols, rows).await)
    }

    pub async fn open_stream(
        &self,
        container: &str,
        cmd: &[String],
        env: &[String],
        user: &str,
    ) -> Result<ExecPipe, EngineError> {
        each!(self, e => open_stream_on(e, container, cmd, env, user).await)
    }

    pub async fn resize_exec(
        &self,
        exec_id: &str,
        cols: u32,
        rows: u32,
    ) -> Result<(), EngineError> {
        each!(self, e => e.resize_exec(exec_id, cols, rows).await)
    }

    pub async fn image_id_or_null(&self, reference: &str) -> Result<Option<String>, EngineError> {
        each!(self, e => e.image_id_or_null(reference).await)
    }

    pub async fn pull_image(&self, image: &str) -> Result<(), EngineError> {
        each!(self, e => e.pull_image(image).await)
    }

    pub async fn create_container(&self, name: &str, body: &Value) -> Result<String, EngineError> {
        let b = js(body);
        each!(self, e => e.create_container(name, &b).await)
    }

    pub async fn container_action(
        &self,
        id: &str,
        action: &str,
        t: Option<u32>,
    ) -> Result<(), EngineError> {
        each!(self, e => e.container_action(id, action, t).await)
    }

    /// `removeContainer(connect, id)` (`?force=1`).
    pub async fn remove_container(&self, id: &str) -> Result<(), EngineError> {
        each!(self, e => e.remove_container(id, true, false).await)
    }

    pub async fn update_container(&self, id: &str, body: &Value) -> Result<(), EngineError> {
        let b = js(body);
        each!(self, e => e.request("POST", &format!("/containers/{}/update", vm2_slot::docker_engine::encode_uri_component(id)), Some(&b), Duration::from_secs(30)).await)
            .and_then(|res| {
                if res.status == 200 {
                    Ok(())
                } else {
                    Err(engine_answer("docker_update_failed", res.status, &vm2_slot::docker_engine::docker_message(&res)))
                }
            })
    }

    /// Raw request (volumes: the Engine client has no helpers for them).
    async fn raw(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<vm2_slot::docker_engine::RawResponse, EngineError> {
        let b = body.map(js);
        each!(self, e => e.request(method, path, b.as_ref(), timeout).await)
    }

    /// `POST /containers/{id}/wait` → `StatusCode`.
    pub async fn wait_container(&self, id: &str, timeout: Duration) -> Result<i64, EngineError> {
        let path = format!(
            "/containers/{}/wait",
            vm2_slot::docker_engine::encode_uri_component(id)
        );
        let res = self.raw("POST", &path, None, timeout).await?;
        if res.status != 200 {
            return Err(engine_answer(
                "docker_api_error",
                res.status,
                &vm2_slot::docker_engine::docker_message(&res),
            ));
        }
        Ok(res
            .json()
            .and_then(|d| d.get("StatusCode").and_then(JsValue::as_f64))
            .map(|n| n as i64)
            .unwrap_or(-1))
    }

    /// `inspectVolumeOrNull(connect, name)`: `None` only on a 404 naming the volume.
    pub async fn inspect_volume(&self, name: &str) -> Result<Option<Value>, EngineError> {
        let path = format!(
            "/volumes/{}",
            vm2_slot::docker_engine::encode_uri_component(name)
        );
        let res = self
            .raw("GET", &path, None, Duration::from_secs(15))
            .await?;
        let msg = vm2_slot::docker_engine::docker_message(&res);
        match res.status {
            200 => Ok(res.json().map(|d| to_serde(&d))),
            404 if msg.to_lowercase().contains("no such volume") => Ok(None),
            s => Err(engine_answer("docker_api_error", s, &msg)),
        }
    }

    /// `ensureVolume(connect, name, labels)` (`POST /volumes/create`).
    pub async fn ensure_volume(&self, name: &str, labels: &Value) -> Result<(), EngineError> {
        let body = serde_json::json!({ "Name": name, "Labels": labels });
        let res = self
            .raw(
                "POST",
                "/volumes/create",
                Some(&body),
                Duration::from_secs(30),
            )
            .await?;
        match res.status {
            200 | 201 => Ok(()),
            s => Err(engine_answer(
                "docker_api_error",
                s,
                &vm2_slot::docker_engine::docker_message(&res),
            )),
        }
    }

    /// `removeVolume(connect, name)` (204; a 404 naming the volume counts as removed).
    pub async fn remove_volume(&self, name: &str) -> Result<(), EngineError> {
        let path = format!(
            "/volumes/{}",
            vm2_slot::docker_engine::encode_uri_component(name)
        );
        let res = self
            .raw("DELETE", &path, None, Duration::from_secs(30))
            .await?;
        let msg = vm2_slot::docker_engine::docker_message(&res);
        match res.status {
            204 | 200 => Ok(()),
            404 if msg.to_lowercase().contains("no such volume") => Ok(()),
            s => Err(engine_answer("docker_api_error", s, &msg)),
        }
    }
}

fn engine_answer(code: &'static str, status: u16, message: &str) -> EngineError {
    EngineError {
        status: match status {
            404 => 404,
            409 => 409,
            _ => 502,
        },
        code,
        message: message.to_owned(),
        http_status: Some(status),
    }
}

/// Which daemon runs a slot (`slotHost(vm).dockerApi()`).
pub trait DockerHosts: Send + Sync {
    /// The daemon of `vm` (its `node_id` picks a cluster node). `Err` = the node is not reachable
    /// (`ClusterError` text).
    fn docker_for<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Result<SlotDocker, String>>;
}

/// Production [`DockerHosts`]: the local daemon plus the cluster manager's node daemons.
pub struct LocalAndNodes {
    pub local: Arc<Engine<UnixConnector>>,
    pub cluster: Option<Arc<vm2_cluster::manager::ClusterManager>>,
}

pub fn node_id(vm: &Value) -> Option<String> {
    vm.get("node_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl DockerHosts for LocalAndNodes {
    fn docker_for<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Result<SlotDocker, String>> {
        Box::pin(async move {
            let Some(node) = node_id(vm) else {
                return Ok(SlotDocker::Local(self.local.clone()));
            };
            let Some(mgr) = &self.cluster else {
                return Err("cluster_unavailable".to_owned());
            };
            mgr.docker(&node)
                .await
                .map(|e| SlotDocker::Node(Arc::new(e)))
                .map_err(|e| e.message)
        })
    }
}

/// The local daemon only (tests; hosts without cluster nodes).
pub struct LocalOnly(pub Arc<Engine<UnixConnector>>);

impl DockerHosts for LocalOnly {
    fn docker_for<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Result<SlotDocker, String>> {
        Box::pin(async move {
            if node_id(vm).is_some() {
                return Err("cluster_unavailable".to_owned());
            }
            Ok(SlotDocker::Local(self.0.clone()))
        })
    }
}
