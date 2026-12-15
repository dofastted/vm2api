//! Proxy pool network prober (`vm2-proxyprobe`) wired into `kin-gateway`.
//!
//! Ported from `vm2d/src/wire/probe.rs`:
//! - [`HelperCheck`]: inspects each proxy's host egress helper (`egress.pid` + `/proc/<pid>` +
//!   `ss -H -ltnp`) and repairs via `HostEgress::repair_probe`;
//! - [`ClusterProbeNodes`]: live cluster node link health and remote latency probe over SSH;
//! - [`build`]: constructs `ProbeLoop` with real `egress`, `nodes`, `vm_site`,
//!   `uses_host_egress`, `on_change`, and `on_cascade`, and attaches it to `SlotPlane.probe_net`,
//!   `SlotPlane.runtime.probe`, and `SlotPlane.probe`.

use crate::cp_wire::slots::{HostEgress, ResyncCallback, SlotPlane};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use vm2_proxyprobe::nodelat::NodeExec;
use vm2_proxyprobe::probe::{EgressCheck, EgressHelper, NodePort, ProbeDeps, ProbeLoop};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};

/// `proxyEgressReadyAsync(proxy, projectRoot)` for the `process` runtime: owned helper
/// (`egress.pid` + `/proc/<pid>/{exe,cmdline}`) and its LISTEN socket (`ss -H -ltnp`).
pub struct HelperCheck {
    pub project_root: String,
    pub ipv6: Arc<dyn Fn() -> bool + Send + Sync>,
    pub runner: Arc<HostEgress>,
}

fn proc_text(pid: u32, file: &str) -> String {
    std::fs::read_to_string(format!("{}/{pid}/{file}", concat!("/", "proc")))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: kill(pid, 0) only probes for existence; no signal is delivered.
    if unsafe { libc::kill(pid as i32, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[async_trait]
impl EgressHelper for HelperCheck {
    async fn check(&self, proxy: &JsObject) -> EgressCheck {
        let pv = JsValue::Object(proxy.clone());
        if let Some(b) = vm2_slot::socks::proxy_blocked_reason(Some(&pv), (self.ipv6)()) {
            return EgressCheck::down(b);
        }
        if vm2_slot::naming::is_local_egress_proxy(Some(&pv)) {
            return EgressCheck::ok();
        }
        let id = proxy
            .get("id")
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        let dir = vm2_slot::naming::egress_run_dir(&self.project_root, &id);
        let pid: u32 = std::fs::read_to_string(format!("{dir}/egress.pid"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        let cfg = format!("{dir}/egress.json");
        let exe = std::fs::read_link(format!("{}/{pid}/exe", concat!("/", "proc")))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let cmdline = proc_text(pid, "cmdline");
        let owned = alive(pid)
            && !exe.ends_with(" (deleted)")
            && vm2_slot::egress::helper::egress_cmdline_matches(&cmdline, &cfg);
        if !owned {
            return EgressCheck::down("not_running");
        }
        let spec = vm2_slot::egress::helper::read_egress_listen_tcp(&self.project_root, &id);
        let Some((host, port)) = spec.rsplit_once(':') else {
            return EgressCheck::down("bad_listen");
        };
        let Ok(port) = port.parse::<u32>() else {
            return EgressCheck::down("bad_listen");
        };
        if host.is_empty() || port == 0 {
            return EgressCheck::down("bad_listen");
        }
        let started = std::time::Instant::now();
        loop {
            let out = tokio::time::timeout(
                Duration::from_secs(2),
                tokio::process::Command::new("ss")
                    .args(["-H", "-ltnp", &format!("sport = :{port}")])
                    .output(),
            )
            .await;
            let Ok(Ok(o)) = out else {
                return EgressCheck::pending("egress_listener_probe_unavailable");
            };
            if !o.status.success() {
                return EgressCheck::pending("egress_listener_probe_unavailable");
            }
            let text = String::from_utf8_lossy(&o.stdout);
            let hit = text.lines().any(|line| {
                let f: Vec<&str> = line.split_whitespace().collect();
                let local = f.get(3).copied().unwrap_or("");
                let addr_ok = local == format!("{host}:{port}")
                    || local == format!("0.0.0.0:{port}")
                    || local == format!("*:{port}")
                    || local == format!("[::]:{port}");
                let last = f.last().copied().unwrap_or("");
                addr_ok
                    && last.find(&format!("pid={pid}")).is_some_and(|i| {
                        let rest = &last[i + format!("pid={pid}").len()..];
                        rest.chars().next().is_none_or(|c| !c.is_ascii_digit())
                    })
            });
            if hit {
                return EgressCheck::ok();
            }
            if started.elapsed() >= Duration::from_millis(400) {
                return EgressCheck::down("not_listening");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn repair(&self, proxy: &JsObject, should_start: &(dyn Fn() -> bool + Send + Sync)) {
        let id = proxy
            .get("id")
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        match self.runner.repair_probe(proxy, should_start).await {
            Ok(v) => {
                tracing::info!(proxy = %id, pid = %v["pid"], "[proxy-probe] egress helper repaired")
            }
            Err(e) => {
                tracing::warn!(proxy = %id, error = %e, "[proxy-probe] egress helper repair failed")
            }
        }
    }
}

/// Cluster side of proxy probes (link state + SSH curl latency measurement).
pub struct ClusterProbeNodes {
    pub cluster: Arc<vm2_cluster::manager::ClusterManager>,
}

fn link_state(c: &vm2_cluster::manager::ClusterManager, id: &str) -> Option<&'static str> {
    c.link(id).map(|l| l.state().as_str())
}

#[async_trait]
impl NodePort for ClusterProbeNodes {
    fn cluster_node_ids(&self) -> Vec<String> {
        let mut v = self.cluster.node_ids();
        v.sort();
        v
    }

    async fn local_exit_health(&self, node_id: &str) -> Value {
        let state = link_state(&self.cluster, node_id).unwrap_or("idle");
        if state == "ready" {
            let lat = self
                .cluster
                .health_of(node_id)
                .and_then(|h| h.latency_ms)
                .map_or(Value::Null, |n| json!(n));
            return json!({ "ok": true, "latency_ms": lat });
        }
        if state == "idle" || state == "connecting" {
            return json!({ "pending": true, "error": format!("node_link_{state}") });
        }
        json!({ "ok": false, "error": format!("node_link_{state}") })
    }

    async fn latency(
        &self,
        node_id: &str,
        proxy: &JsObject,
        target: &str,
        timeout_ms: Option<u64>,
    ) -> Option<Value> {
        let state = link_state(&self.cluster, node_id);
        if state != Some("ready") {
            return Some(json!({
                "ok": false,
                "pending": true,
                "error": format!("node_link_{}", state.unwrap_or("idle"))
            }));
        }
        let url =
            vm2_slot::socks::socks_proxy_url(Some(&JsValue::Object(proxy.clone())), "socks5h")
                .unwrap_or_default();
        Some(
            vm2_proxyprobe::nodelat::measure_node_latency(
                &SshExec(self.cluster.clone()),
                node_id,
                &url,
                Some(target),
                timeout_ms,
            )
            .await,
        )
    }

    fn has_latency_probe(&self) -> bool {
        true
    }

    fn local_exit_url(&self, _node_id: &str) -> Result<String, String> {
        Err("node_egress_unavailable".into())
    }
}

struct SshExec(Arc<vm2_cluster::manager::ClusterManager>);

#[async_trait]
impl NodeExec for SshExec {
    async fn exec_with_input(
        &self,
        node_id: &str,
        command: &str,
        input: &str,
        timeout: Duration,
    ) -> Result<(Option<i64>, String, String), bool> {
        let conn = self.0.conn(node_id).map_err(|_| false)?;
        let run = async {
            let ch = conn.session.exec(command).await.map_err(|_| false)?;
            let vm2_cluster::ssh::session::ExecChannel {
                mut io,
                mut stderr,
                exit,
            } = ch;
            let _ = io.write_all(input.as_bytes()).await;
            let _ = io.shutdown().await;
            let mut out = Vec::new();
            let mut err = Vec::new();
            let mut b = vec![0u8; 4096];
            loop {
                match io.read(&mut b).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) if out.len() < 4096 => out.extend_from_slice(&b[..n]),
                    Ok(_) => {}
                }
            }
            let _ = stderr.read_to_end(&mut err).await;
            let code = exit.await.ok().flatten();
            Ok((
                code,
                String::from_utf8_lossy(&out).into_owned(),
                String::from_utf8_lossy(&err[..err.len().min(4096)]).into_owned(),
            ))
        };
        match tokio::time::timeout(timeout, run).await {
            Err(_) => Err(true),
            Ok(r) => r,
        }
    }
}

/// Build [`ProbeLoop`] over [`SlotPlane`] and attach it to `probe_net`, `runtime.probe`, and `probe`.
pub fn build(
    slots: &Arc<SlotPlane>,
    env: &vm2_core::EnvMap,
    on_change: ResyncCallback,
) -> Arc<ProbeLoop> {
    let root = slots.project_root.to_string_lossy().into_owned();
    let vm_store = slots.vm_store.clone();
    let read = Arc::new(move |id: &str| vm_store.read(id).ok().flatten());
    let r1 = read.clone();
    let r2 = read;
    let svc = slots.proxies.clone();
    let svc2 = svc.clone();
    let dialer: Arc<dyn vm2_proxyprobe::nodeio::Dialer> =
        if env.get("VM2D_PROXY_PROBE_LOOPBACK_ONLY") == Some("1") {
            Arc::new(vm2_proxyprobe::nodeio::LoopbackDialer)
        } else {
            Arc::new(vm2_proxyprobe::nodeio::SystemDialer)
        };
    let trust = vm2_proxyprobe::tls::Trust::system();
    let now = vm2_proxyprobe::nodeio::wall_clock();
    let deps = ProbeDeps {
        dialer: dialer.clone(),
        trust: trust.clone(),
        latency: Arc::new(vm2_proxyprobe::latency::HttpsTtfb {
            dialer: dialer.clone(),
            trust: trust.clone(),
            now: now.clone(),
        }),
        geo: Arc::new(vm2_proxyprobe::geo::HttpGeo {
            dialer: dialer.clone(),
            trust: trust.clone(),
            env: vm2_proxyprobe::geo::GeoEnv::from_env(|k| env.get(k).map(str::to_owned)),
        }),
        egress: Arc::new(HelperCheck {
            project_root: root,
            runner: slots.egress_runner.clone(),
            ipv6: Arc::new(move || {
                svc2.ctl
                    .try_lock()
                    .map(|c| c.pool.config.get("ipv6_enabled") == Some(&JsValue::Bool(true)))
                    .unwrap_or(false)
            }),
        }),
        nodes: Arc::new(ClusterProbeNodes {
            cluster: slots.cluster.clone(),
        }),
        vm_site: Arc::new(move |vm| {
            r1(vm).map(|v| {
                v.get("node_id")
                    .filter(|x| x.truthy())
                    .map(JsValue::to_js_string)
            })
        }),
        uses_host_egress: Arc::new(move |vm, proxy| {
            r2(vm).is_some_and(|v| {
                let jv = JsValue::Object(v.clone());
                v.get("proxy").and_then(|p| p.get("id")) == Some(&JsValue::from(proxy))
                    && !v.get("node_id").is_some_and(JsValue::truthy)
                    && !vm2_slot::kind::is_codex_vm(&jv)
                    && matches!(
                        v.get("status").and_then(JsValue::as_str),
                        Some("running" | "paused")
                    )
            })
        }),
        anthropic_target: Default::default(),
        dns_id: Arc::new(|| {
            let b = uuid::Uuid::new_v4();
            let raw = b.as_bytes();
            u16::from_be_bytes([raw[0], raw[1]])
        }),
        now,
        stagger: Duration::from_millis(vm2_proxyprobe::probe::PROBE_REMOTE_STAGGER_MS),
        on_change: Arc::new(move || on_change("proxy_probe_changed")),
        warn: Arc::new(|m| tracing::warn!("{m}")),
        on_cascade: Arc::new(|c| match c {
            vm2_slot::proxy_pool::Cascade::Disable {
                vm_id,
                reason,
                proxy_id,
            } => {
                tracing::info!(
                    vm = %vm_id,
                    proxy = %proxy_id,
                    reason = %reason,
                    "[proxy-probe] slot held"
                )
            }
            vm2_slot::proxy_pool::Cascade::Enable {
                vm_id, proxy_id, ..
            } => {
                tracing::debug!(
                    vm = %vm_id,
                    proxy = %proxy_id,
                    "[proxy-probe] proxy hold cleared"
                )
            }
        }),
    };
    let lp = ProbeLoop::new(svc, deps);
    let _ = slots.probe_net.inner.set(lp.clone());
    let _ = slots.runtime.probe.set(lp.clone());
    let _ = slots.probe.set(lp.clone());
    lp
}
