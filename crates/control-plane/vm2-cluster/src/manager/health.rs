use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::docker_ssh::node_engine;
use crate::error::{ClusterError, ClusterResult};
use crate::node_host::{NodeHost, read_node_host};
use crate::ssh::link::{Conn, LinkState, SshLink};
use crate::ssh::session::exec_collect;

use super::{ClusterManager, HEALTH_DEADLINE_MS, HEALTH_STALE_MS, Health};

impl ClusterManager {
    pub fn cached_platform(&self, id: &str) -> String {
        match self.host_facts.lock().get(id) {
            Some(h) if h.platform == "darwin" => "darwin".into(),
            _ => "linux".into(),
        }
    }

    pub fn link_ready(&self, id: &str) -> bool {
        self.link(id).is_some_and(|l| l.state() == LinkState::Ready)
    }

    pub async fn remote_host(&self, id: &str) -> ClusterResult<NodeHost> {
        let conn = self.conn(id)?;
        let key = conn.session.conn_id();
        if let Some(h) = self.hosts.lock().get(&key).cloned() {
            return Ok(h);
        }
        let h = read_node_host(&*conn.session).await?;
        self.hosts.lock().insert(key, h.clone());
        self.learn_host(id, &h).await;
        Ok(h)
    }

    pub(super) async fn learn_host(&self, id: &str, h: &NodeHost) {
        if self.repo.get(id).await.ok().flatten().is_none() {
            return;
        }
        self.host_facts.lock().insert(id.to_string(), h.clone());
        if self.node_platform(id).await != h.platform && self.is_leader() {
            let _ = self.repo.set_platform(id, &h.platform).await;
        }
    }

    pub async fn node_platform(&self, id: &str) -> String {
        match self.repo.platform(id).await {
            Ok(Some(p)) if p == "darwin" => "darwin".into(),
            _ => "linux".into(),
        }
    }

    pub async fn assert_linux_node(&self, id: &str, what: &str) -> ClusterResult<()> {
        if self.node_platform(id).await == "darwin" {
            return Err(ClusterError::new(
                409,
                "native_node_unsupported",
                format!("macOS 原生节点不支持{what}"),
            ));
        }
        Ok(())
    }

    pub fn node_host_facts(&self, id: &str) -> Option<NodeHost> {
        self.host_facts.lock().get(id).cloned()
    }

    pub async fn docker(
        &self,
        id: &str,
    ) -> ClusterResult<vm2_slot::docker_engine::Engine<crate::docker_ssh::SshDockerConnector>> {
        self.assert_linux_node(id, "Docker 操作").await?;
        let conn = self.conn(id)?;
        Ok(node_engine(&conn, &self.public_ip_of(id).await))
    }

    async fn public_ip_of(&self, id: &str) -> String {
        self.repo
            .get(id)
            .await
            .ok()
            .flatten()
            .map(|n| n.host())
            .unwrap_or_default()
    }

    pub fn node_host_memory(&self, id: &str) -> Option<(f64, f64, i64)> {
        let h = self.health.lock().get(id).cloned()?;
        let host = h.host?;
        let total = host.get("mem_total")?.as_f64()?;
        let used = host.get("mem_used")?.as_f64()?;
        (total > 0.0).then_some((total, (total - used).max(0.0), h.checked_at_ms))
    }

    pub fn health_of(&self, id: &str) -> Option<Health> {
        self.health.lock().get(id).cloned()
    }

    pub fn health_view(&self, id: &str) -> Option<Value> {
        let h = self.health.lock().get(id).cloned()?;
        let mut v = json!({
            "latency_ms": h.latency_ms,
            "docker": h.docker,
            "containers": h.containers,
            "host": h.host,
            "checked_at": vm2_slot::util::iso_from_ms(h.checked_at_ms),
        });
        let ok = h.docker.get("ok").and_then(Value::as_bool) == Some(true);
        if self.now() - h.checked_at_ms > HEALTH_STALE_MS && ok {
            v["stale"] = json!(true);
            let mut d = h.docker.clone();
            d["ok"] = json!(false);
            d["error"] = json!(format!(
                "健康检查已过期（上次成功 {}）",
                hhmmss_local(h.checked_at_ms)
            ));
            d["stale"] = json!(true);
            v["docker"] = d;
        }
        Some(v)
    }

    pub async fn check_health(&self, id: &str) {
        let Some(link) = self.link(id) else { return };
        let Some(conn) = link.conn() else { return };
        let conn_id = conn.session.conn_id();
        let transport_ok = tokio::time::timeout(
            Duration::from_millis(HEALTH_DEADLINE_MS),
            self.collect_health(id, &link, conn),
        )
        .await
        .unwrap_or_default();
        self.record_health_probe_outcome(id, &link, conn_id, transport_ok);
    }

    async fn collect_health(&self, id: &str, link: &Arc<SshLink>, conn: Conn) -> bool {
        let t0 = std::time::Instant::now();
        let mut latency = None;
        match crate::ssh::bridge::connect_unix_socket(
            &*conn.session,
            &conn.bridges,
            vm2_slot::docker_engine::DOCKER_SOCKET_PATH,
            crate::ssh::bridge::UnixOpts {
                docker: true,
                ..Default::default()
            },
        )
        .await
        {
            Ok(s) => {
                latency = Some(t0.elapsed());
                drop(s);
            }
            Err(e) if e.code == "streamlocal_failed" => latency = Some(t0.elapsed()),
            Err(_) => {}
        }
        let host_cmd = crate::node_host::node_host_command();
        let host_read = exec_collect(
            &*conn.session,
            &host_cmd,
            Duration::from_millis(crate::node_host::NODE_HOST_TIMEOUT_MS),
            1 << 20,
        );
        let docker_fut = self.docker_health(id, &conn);
        let (host_out, (docker, containers)) = tokio::join!(host_read, docker_fut);
        let host_exec_ok = host_out.is_ok();
        let docker_transport_wedged = docker.get("ok").and_then(Value::as_bool) != Some(true)
            && (matches!(
                docker.get("code").and_then(Value::as_str),
                Some(
                    "engine_timeout"
                        | "exec_timeout"
                        | "bridge_wait_timeout"
                        | "bridge_busy"
                        | "bridge_link_closed"
                        | "ssh_closed"
                )
            ) || (docker.get("stage").and_then(Value::as_str) == Some("relay")
                && docker.get("code").and_then(Value::as_str) != Some("relay_not_listening")));
        let transport_ok = host_exec_ok && !docker_transport_wedged;
        let host = host_out
            .ok()
            .filter(|r| r.code == Some(0))
            .and_then(|r| crate::node_host::parse_node_stats(&r.stdout));
        // Ignore stale results from a session that has already been replaced.
        if link.conn().map(|c| c.session.conn_id()) != Some(conn.session.conn_id()) {
            return true;
        }
        self.health.lock().insert(
            id.to_string(),
            Health {
                latency_ms: latency
                    .map(|d| crate::ssh::backoff::js_round(d.as_secs_f64() * 1000.0) as i64),
                docker,
                containers,
                host,
                checked_at_ms: self.now(),
            },
        );
        transport_ok
    }

    async fn docker_health(&self, id: &str, conn: &Conn) -> (Value, Value) {
        let engine = node_engine(conn, "");
        let info = match engine
            .request("GET", "/info", None, Duration::from_secs(15))
            .await
        {
            Ok(r) if r.status == 200 => r,
            Ok(r) => {
                let msg = vm2_slot::docker_engine::docker_message(&r);
                return (
                    json!({"ok": false, "error": msg, "stage": "api", "code": "docker_api_error"}),
                    Value::Null,
                );
            }
            Err(e) => {
                return (
                    json!({"ok": false, "error": e.message, "stage": "api", "code": e.code}),
                    Value::Null,
                );
            }
        };
        let doc: Value = serde_json::from_slice(&info.body).unwrap_or(Value::Null);
        let containers =
            json!({"total": doc.get("Containers"), "running": doc.get("ContainersRunning")});
        let bridge = self.bridges.lock().get(id).cloned();
        if let Some(b) = bridge {
            let err = if !b.alive() {
                Some((
                    "relay_not_listening",
                    b.snapshot()
                        .error
                        .unwrap_or_else(|| "本地 Docker 中继未监听".into()),
                ))
            } else {
                let local = vm2_slot::docker_engine::Engine::unix(&self.bridge_socket_path(id), "");
                match local.ping().await {
                    Ok(()) => None,
                    Err(e) => Some((e.code, e.message)),
                }
            };
            if let Some((code, msg)) = err {
                return (
                    json!({"ok": false, "error": format!("Docker CLI 中继不可用：{msg}"), "stage": "relay", "code": code, "containers": containers}),
                    containers,
                );
            }
        }
        let transport = conn
            .bridges
            .transport_of(vm2_slot::docker_engine::DOCKER_SOCKET_PATH, true)
            .map(|t| t.name());
        (
            json!({"ok": true, "error": null, "transport": transport}),
            containers,
        )
    }

    pub async fn health_tick(self: &Arc<Self>) {
        if self.is_leader()
            && let Ok(nodes) = self.repo.list().await
        {
            for node in &nodes {
                let id = node.id();
                let Some((link, _)) = self
                    .attach_node_serialized(node, &nodes, true, false, false)
                    .await
                else {
                    continue;
                };
                if !self.is_leader() {
                    break;
                }
                let bridge_alive = self.bridges.lock().get(&id).is_some_and(|b| b.alive());
                if !bridge_alive {
                    let lock = self.node_attach_lock(&id);
                    let _guard = lock.lock().await;
                    let _ = self.start_bridge_relay(&id, &link, None);
                }
            }
            if self.is_leader() {
                let _ = self.restore_slot_relays_for(&nodes, false, None).await;
            }
        }
        let ids: Vec<String> = self.links.lock().keys().cloned().collect();
        let mut set = tokio::task::JoinSet::new();
        for id in ids {
            let this = Arc::clone(self);
            set.spawn(async move {
                this.check_health(&id).await;
            });
        }
        while set.join_next().await.is_some() {}
    }
}

fn hhmmss_local(ms: i64) -> String {
    let secs = ms.div_euclid(1000).rem_euclid(86_400);
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}
