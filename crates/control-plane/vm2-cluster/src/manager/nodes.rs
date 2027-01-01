use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::docker_ssh::node_engine;
use crate::error::{ClusterError, ClusterResult};
use crate::node_host::{NodeHost, node_platform_of, read_node_host};
use crate::repo::{NodeRecord, NodeSpec};
use crate::ssh::auth::Credentials;
use crate::ssh::client::{ConnectTarget, HostKey, connect_ssh};
use crate::ssh::link::{Conn, LinkState, SshLink};
use crate::ssh::session::{SshSession, exec_collect, shell_quote};

use super::{
    BridgeGuard, ClusterManager, INSTALL_LOG_MAX, INSTALL_SCRIPT, InstallJob, SlotRelayGuard,
};

pub fn parse_node_input(input: &Value, require_host_key: bool) -> ClusterResult<NodeSpec> {
    let s = |k: &str| -> String {
        match input.get(k) {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(v)) => v.clone(),
            Some(Value::Bool(false)) => String::new(),
            Some(v) => crate::manager::js_string(v),
        }
    };
    let host = crate::ssh::text::js_trim(&s("host")).to_string();
    if !(host.parse::<IpAddr>().is_ok() || is_hostname(&host)) {
        return Err(ClusterError::new(400, "invalid_host", "主机地址不合法"));
    }
    let port = match input.get("port") {
        None | Some(Value::Null) => 22.0,
        Some(Value::String(p)) if p.is_empty() => 22.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(p)) => js_number(p),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(_) => f64::NAN,
    };
    if port.fract() != 0.0 || !(1.0..=65535.0).contains(&port) {
        return Err(ClusterError::new(400, "invalid_port", "端口不合法"));
    }
    let username = crate::ssh::text::js_trim(&s("username")).to_string();
    if !is_username(&username) {
        return Err(ClusterError::new(400, "invalid_username", "用户名不合法"));
    }
    let label = {
        let l = crate::ssh::text::js_trim(&s("label")).to_string();
        if l.is_empty() { host.clone() } else { l }
    };
    if crate::ssh::text::js_len(&label) > 64 {
        return Err(ClusterError::new(400, "invalid_label", "备注过长"));
    }
    let auth_type = if input.get("auth_type").and_then(Value::as_str) == Some("password") {
        "password"
    } else {
        "key"
    };
    let password = (auth_type == "password").then(|| s("password"));
    let private_key =
        (auth_type == "key").then(|| crate::ssh::text::js_trim(&s("private_key")).to_string());
    let passphrase =
        (auth_type == "key" && truthy(input.get("passphrase"))).then(|| s("passphrase"));
    if auth_type == "password" && password.as_deref().is_none_or(str::is_empty) {
        return Err(ClusterError::new(400, "missing_password", "请填写密码"));
    }
    if auth_type == "key" {
        let k = private_key.as_deref().unwrap_or("");
        if k.is_empty() {
            return Err(ClusterError::new(400, "missing_private_key", "请粘贴私钥"));
        }
        if crate::ssh::text::js_len(k) > 32 * 1024 {
            return Err(ClusterError::new(400, "invalid_private_key", "私钥过大"));
        }
        if let Err(e) = russh::keys::decode_secret_key(k, passphrase.as_deref()) {
            return Err(ClusterError::new(
                400,
                "invalid_private_key",
                format!("私钥无法解析：{e}"),
            ));
        }
    }
    let jump_node_id = truthy(input.get("jump_node_id")).then(|| s("jump_node_id"));
    let host_key_sha256 = truthy(input.get("host_key_sha256")).then(|| s("host_key_sha256"));
    if require_host_key && !is_pinned_digest(host_key_sha256.as_deref().unwrap_or("")) {
        return Err(ClusterError::new(
            400,
            "missing_host_key",
            "缺少已确认的主机指纹，请先探测",
        ));
    }
    let host_key_alg =
        truthy(input.get("host_key_alg")).then(|| s("host_key_alg").chars().take(64).collect());
    Ok(NodeSpec {
        id: String::new(),
        label,
        host,
        port: port as u16,
        username,
        auth_type: auth_type.into(),
        password,
        private_key,
        passphrase,
        jump_node_id,
        host_key_sha256,
        host_key_alg,
    })
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(_) => true,
    }
}

pub fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n
            .as_f64()
            .map(|f| crate::node_host::num_json(f).to_string())
            .unwrap_or_default(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_string(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

fn js_number(s: &str) -> f64 {
    let t = crate::ssh::text::js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

pub fn is_pinned_digest(s: &str) -> bool {
    s.strip_prefix("SHA256:").is_some_and(|b| {
        b.len() == 43
            && b.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/')
    })
}

pub fn is_hostname(h: &str) -> bool {
    if h.is_empty() || h.len() > 253 {
        return false;
    }
    h.split('.').all(|l| {
        !l.is_empty()
            && l.len() <= 63
            && l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    })
}

pub fn is_username(u: &str) -> bool {
    let mut b = u.bytes();
    match b.next() {
        Some(c) if c.is_ascii_alphabetic() || c == b'_' => {}
        _ => return false,
    }
    u.len() <= 64 && b.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

struct Edit {
    id: String,
    node: NodeRecord,
    spec: NodeSpec,
    connection: bool,
    link: Option<Arc<SshLink>>,
    generation: u64,
    conn_id: Option<u64>,
    version: String,
    vms: Vec<Value>,
}

struct Candidate {
    conn: Conn,
    host_key: crate::ssh::client::HostKey,
    docker: Value,
    host: Option<NodeHost>,
}

impl ClusterManager {
    pub async fn probe(&self, input: &Value) -> ClusterResult<Value> {
        let spec = parse_node_input(input, false)?;
        let sock = self
            .jump_sock(spec.jump_node_id.as_deref(), &spec.host, spec.port)
            .await?;
        let mut target = ConnectTarget::new(&spec.host, spec.port, creds_of(&spec), None);
        target.sock = sock;
        let (session, hk) = connect_ssh(target).await?;
        let conn = Conn::new(session.clone(), hk.clone());
        let docker = match node_engine(&conn, "").ping().await {
            Ok(()) => json!({"ok": true, "error": null}),
            Err(e) => json!({"ok": false, "error": e.message}),
        };
        let uname = exec_collect(&*session, "uname -srm", Duration::from_secs(10), 1 << 20)
            .await
            .ok()
            .filter(|r| r.code == Some(0))
            .map(|r| crate::ssh::text::js_trim(&r.stdout).to_string());
        let platform = node_platform_of(
            uname
                .as_deref()
                .and_then(|u| u.split_whitespace().next())
                .unwrap_or(""),
        );
        let existing = self
            .repo
            .find_by_endpoint(&spec.host, spec.port, &spec.username)
            .await?;
        conn.bridges.close();
        session.close();
        Ok(json!({
            "host_key": {"alg": hk.alg, "sha256": hk.sha256},
            "docker": docker, "uname": uname, "platform": platform, "existing_id": existing,
        }))
    }

    pub async fn add(self: &Arc<Self>, input: &Value) -> ClusterResult<NodeRecord> {
        let mut spec = parse_node_input(input, true)?;
        if let Some(j) = &spec.jump_node_id {
            if self.repo.get(j).await?.is_none() {
                return Err(ClusterError::new(400, "invalid_jump", "跳板节点不存在"));
            }
        }
        if self
            .repo
            .find_by_endpoint(&spec.host, spec.port, &spec.username)
            .await?
            .is_some()
        {
            return Err(ClusterError::new(409, "node_exists", "该主机与用户已接入"));
        }
        spec.id = format!("node-{}", vm2_slot::util::random_hex(4).unwrap_or_default());
        if spec.host_key_alg.is_none() {
            spec.host_key_alg = Some("unknown".into());
        }
        let node = self.repo.insert(&spec).await?;
        self.attach(&node);
        self.hooks.nodes_changed();
        Ok(node)
    }

    async fn prepare_edit(&self, id: &str, input: &Value) -> ClusterResult<Edit> {
        let node = self
            .repo
            .get(id)
            .await?
            .ok_or_else(|| ClusterError::new(404, "node_not_found", "节点不存在"))?;
        let node_v = Value::Object(node.0.clone());
        crate::node_edit::validate_node_edit_patch(&node_v, input)?;
        let vms = self.hooks.vm_records_on_node(id);
        if crate::node_edit::is_label_only(input) {
            let label = crate::node_edit::edit_label(&node, input)?;
            let mut spec = NodeSpec {
                label,
                ..NodeSpec::default()
            };
            spec.id = id.to_string();
            return Ok(Edit {
                id: id.into(),
                node,
                spec,
                connection: false,
                link: None,
                generation: 0,
                conn_id: None,
                version: String::new(),
                vms,
            });
        }
        let secrets = self.repo.secrets(id).await?.unwrap_or_default();
        let merged = crate::node_edit::merge_node_edit(&node_v, &secrets, input)?;
        let mut spec = parse_node_input(&merged, true)?;
        spec.id = id.to_string();
        let link = self.link(id);
        let edit = Edit {
            id: id.into(),
            generation: link.as_ref().map(|l| l.generation()).unwrap_or(0),
            conn_id: link
                .as_ref()
                .and_then(|l| l.conn())
                .map(|c| c.session.conn_id()),
            link,
            version: crate::node_edit::node_placement_version(&vms),
            node,
            spec,
            connection: true,
            vms,
        };
        self.assert_edit_current(&edit).await?;
        Ok(edit)
    }

    async fn assert_edit_current(&self, edit: &Edit) -> ClusterResult<()> {
        let current = self
            .repo
            .get(&edit.id)
            .await?
            .ok_or_else(|| ClusterError::new(404, "node_not_found", "节点不存在"))?;
        if current.updated_at() != edit.node.updated_at() {
            return Err(crate::node_edit::node_edit_conflict());
        }
        if !edit.connection {
            return Ok(());
        }
        let same_link = match (&edit.link, self.link(&edit.id)) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, &b),
            _ => false,
        };
        let link = edit.link.as_ref();
        if !same_link
            || link.map(|l| l.generation()) != Some(edit.generation)
            || link.and_then(|l| l.conn()).map(|c| c.session.conn_id()) != edit.conn_id
        {
            return Err(crate::node_edit::node_edit_conflict());
        }
        if crate::node_edit::node_placement_version(&self.hooks.vm_records_on_node(&edit.id))
            != edit.version
        {
            return Err(crate::node_edit::node_edit_conflict());
        }
        if !edit.vms.is_empty() && edit.spec.username != edit.node.username() {
            return Err(ClusterError::new(
                409,
                "node_username_in_use",
                "节点上仍有虚拟机，不能更换 SSH 用户；请先迁移或删除虚拟机",
            ));
        }
        if !self.repo.dependents_of(&edit.id).await?.is_empty() {
            return Err(ClusterError::new(
                409,
                "node_in_use",
                "仍有节点经由它跳转，暂不支持修改该节点的连接配置",
            ));
        }
        if let Some(dup) = self
            .repo
            .find_by_endpoint(&edit.spec.host, edit.spec.port, &edit.spec.username)
            .await?
        {
            if dup != edit.id {
                return Err(ClusterError::new(409, "node_exists", "该主机与用户已接入"));
            }
        }
        if self
            .installs
            .lock()
            .get(&edit.id)
            .is_some_and(|j| j.status == "running")
        {
            return Err(ClusterError::new(
                409,
                "node_busy",
                "节点正在安装 Docker，请稍后重试",
            ));
        }
        self.hooks.assert_node_editable(&edit.id)
    }

    async fn probe_edit(&self, edit: &Edit) -> ClusterResult<Candidate> {
        let mut previous = None;
        if !edit.vms.is_empty()
            && edit.conn_id.is_some()
            && edit
                .link
                .as_ref()
                .is_some_and(|l| l.state() == LinkState::Ready)
        {
            previous = Some(self.remote_host(&edit.id).await?);
        }
        self.assert_edit_current(edit).await?;
        let sock = self
            .jump_sock(
                edit.spec.jump_node_id.as_deref(),
                &edit.spec.host,
                edit.spec.port,
            )
            .await?;
        let mut target = ConnectTarget::new(
            &edit.spec.host,
            edit.spec.port,
            creds_of(&edit.spec),
            edit.node.host_key_sha256(),
        );
        target.sock = sock;
        let (session, hk) = connect_ssh(target).await?;
        let conn = Conn::new(session.clone(), hk.clone());
        let checked = async {
            let docker = match node_engine(&conn, "").ping().await {
                Ok(()) => json!({"ok": true, "error": null}),
                Err(_) => json!({"ok": false, "error": "Docker socket 不可用，请检查 SSH 用户权限与 Docker 服务"}),
            };
            let host = if !edit.vms.is_empty() {
                let h = read_node_host(&*session).await?;
                if docker["ok"] != json!(true) && h.platform != "darwin" {
                    return Err(ClusterError::new(409, "node_runtime_mismatch", "新连接无法访问 Docker，不能确认现有虚拟机"));
                }
                let engine = node_engine(&conn, "");
                let env = vm2_slot::env::SlotEnv::from_process();
                crate::node_edit::verify_node_runtimes(
                    &*session,
                    &h,
                    &edit.vms,
                    previous.as_ref(),
                    |vm| vm2_slot::kind::slot_home(&crate::js::to_js(vm), &vm2_slot::kind::ModeOpts::default(), &env),
                    |c| {
                        let e = &engine;
                        async move {
                            e.inspect_container(&c)
                                .await
                                .map(|d| d.map(|v| crate::js::to_serde(&v)))
                                .map_err(|e| ClusterError::new(e.status, e.code, e.message))
                        }
                    },
                )
                .await?;
                Some(h)
            } else {
                read_node_host(&*session).await.ok()
            };
            self.assert_edit_current(edit).await?;
            if session.is_closed() {
                return Err(crate::node_edit::node_edit_conflict());
            }
            Ok((docker, host))
        }
        .await;
        match checked {
            Ok((docker, host)) => Ok(Candidate {
                conn,
                host_key: hk,
                docker,
                host,
            }),
            Err(e) => {
                conn.bridges.close();
                session.close();
                Err(e)
            }
        }
    }

    pub async fn probe_update(&self, id: &str, input: &Value) -> ClusterResult<Value> {
        let edit = self.prepare_edit(id, input).await?;
        if !edit.connection {
            return Ok(json!({
                "host_key": {"alg": edit.node.0.get("host_key_alg"), "sha256": edit.node.0.get("host_key_sha256")},
                "docker": self.health.lock().get(id).map(|h| h.docker.clone()).unwrap_or(json!({"ok": false, "error": "未探测"})),
                "platform": self.node_platform(id).await,
                "vm_count": edit.vms.len(),
                "dependent_count": self.repo.dependents_of(id).await?.len(),
            }));
        }
        let c = self.probe_edit(&edit).await?;
        let platform = match &c.host {
            Some(h) => h.platform.clone(),
            None => self.node_platform(id).await,
        };
        c.conn.bridges.close();
        c.conn.session.close();
        Ok(json!({
            "host_key": {"alg": c.host_key.alg, "sha256": c.host_key.sha256},
            "docker": c.docker, "platform": platform, "vm_count": edit.vms.len(), "dependent_count": 0,
        }))
    }

    /// Saves optimistically, then swaps the link's connection in place so existing relay closures keep working.
    pub async fn update(&self, id: &str, input: &Value) -> ClusterResult<NodeRecord> {
        let edit = self.prepare_edit(id, input).await?;
        let candidate = if edit.connection {
            Some(self.probe_edit(&edit).await?)
        } else {
            None
        };
        let close = |c: &Candidate| {
            c.conn.bridges.close();
            c.conn.session.close();
        };
        let saved = async {
            self.assert_edit_current(&edit).await?;
            if candidate
                .as_ref()
                .is_some_and(|c| c.conn.session.is_closed())
            {
                return Err(crate::node_edit::node_edit_conflict());
            }
            let saved = if edit.connection {
                self.repo
                    .update(id, &edit.spec, &edit.node.updated_at())
                    .await?
            } else {
                self.repo
                    .update_label(id, &edit.spec.label, &edit.node.updated_at())
                    .await?
            };
            saved.ok_or_else(crate::node_edit::node_edit_conflict)
        }
        .await;
        match (saved, candidate) {
            (Ok(rec), Some(c)) => {
                let link = edit.link.clone().expect("connection edit has a link");
                let host = c.host.clone();
                let key = c.conn.session.conn_id();
                if !link.adopt(c.conn, edit.generation) {
                    return Err(crate::node_edit::node_edit_conflict());
                }
                if let Some(h) = host {
                    self.hosts.lock().insert(key, h.clone());
                    self.learn_host(id, &h).await;
                }
                if let Ok(all) = self.repo.list().await
                    && let Some(fp) = self.warm_node_fingerprint(&rec, &all).await
                {
                    self.link_fingerprints.lock().insert(id.to_string(), fp);
                }
                Ok(rec)
            }
            (Ok(rec), None) => Ok(rec),
            (Err(e), c) => {
                if let Some(c) = &c {
                    close(c);
                }
                Err(e)
            }
        }
    }

    pub async fn remove(&self, id: &str) -> ClusterResult<()> {
        if self.repo.get(id).await?.is_none() {
            return Err(ClusterError::new(404, "node_not_found", "节点不存在"));
        }
        let deps = self.repo.dependents_of(id).await?;
        if !deps.is_empty() {
            return Err(ClusterError::new(
                409,
                "node_in_use",
                format!("仍有节点经由它跳转：{}", deps.join(", ")),
            ));
        }
        let placed = self.hooks.vms_on_node(id);
        if !placed.is_empty() {
            return Err(ClusterError::new(
                409,
                "node_has_vms",
                format!("节点上仍有虚拟机：{}，先删除它们", placed.join(", ")),
            ));
        }
        if let Some(l) = self.links.lock().remove(id) {
            l.stop();
        }
        self.link_fingerprints.lock().remove(id);
        if let Some(handles) = self.link_watchers.lock().remove(id) {
            for h in handles {
                h.abort();
            }
        }
        self.attach_locks.lock().remove(id);
        if let Some(l) = self.prewarmed.lock().remove(id) {
            l.link.stop();
        }
        {
            let block = self.bridge_lock(id);
            let guard = BridgeGuard::lock(&block, id);
            self.drop_bridge_locked(id, true, &guard);
        }
        let slot_ids: Vec<String> = self
            .slot_relays
            .lock()
            .iter()
            .filter(|(_, r)| r.node_id == id)
            .map(|(vm, _)| vm.clone())
            .collect();
        for vm in slot_ids {
            let slock = self.slot_relay_lock(&vm);
            let guard = SlotRelayGuard::lock(&slock, &vm);
            if self
                .slot_relays
                .lock()
                .get(&vm)
                .is_some_and(|r| r.node_id == id)
            {
                self.drop_slot_relays_locked(&vm, &guard);
            }
        }
        let node_dir = self.cfg.socket_dir.join(id);
        let _ = std::fs::remove_dir(node_dir.join("slots"));
        let _ = std::fs::remove_dir(&node_dir);
        self.health.lock().remove(id);
        self.health_failures.lock().remove(id);
        self.installs.lock().remove(id);
        self.direct.lock().remove(id);
        self.host_facts.lock().remove(id);
        self.repo.remove(id).await?;
        self.hooks.nodes_changed();
        Ok(())
    }

    pub async fn view(&self, node: &NodeRecord) -> Value {
        let id = node.id();
        let mut v = Value::Object(node.0.clone());
        let link = self.link(&id);
        v["platform"] = json!(self.node_platform(&id).await);
        v["link"] = match link {
            Some(l) => {
                let s = l.snapshot();
                json!({
                    "state": s.state.as_str(),
                    "error": s.error.map(|e| json!({"code": e.code, "message": e.message})),
                    "attempt": s.attempt,
                    "connected_at": s.connected_at.map(vm2_slot::util::iso_from_ms),
                    "next_retry_at": s.next_retry_at.map(vm2_slot::util::iso_from_ms),
                    "host_key": l.host_key().map(|h: HostKey| json!({"alg": h.alg, "sha256": h.sha256})),
                })
            }
            None => json!({"state": "idle"}),
        };
        v["health"] = self.health_view(&id).unwrap_or(Value::Null);
        v["bridge"] = self.bridges.lock().get(&id).map_or(Value::Null, |b| {
            let s = b.snapshot();
            json!({"socket_path": s.socket_path, "listening": s.listening, "alive": s.alive, "error": s.error, "active": s.active})
        });
        v["install"] = self.installs.lock().get(&id).map_or(Value::Null, |j| {
            json!({"status": j.status, "log": j.log, "exit_code": j.exit_code,
                "started_at": vm2_slot::util::iso_from_ms(j.started_at_ms),
                "finished_at": j.finished_at_ms.map(vm2_slot::util::iso_from_ms)})
        });
        let cfg = self.repo.direct_link(&id).await.ok().flatten();
        v["direct_link"] = self.direct_view(&id, cfg.as_ref());
        v
    }

    pub fn install_job(&self, id: &str) -> Option<InstallJob> {
        self.installs.lock().get(id).cloned()
    }

    /// Runs `INSTALL_SCRIPT` and reconnects on success so new `docker` group membership takes effect.
    pub async fn start_docker_install(self: &Arc<Self>, id: &str) -> ClusterResult<InstallJob> {
        self.assert_linux_node(id, "安装 Docker").await?;
        let conn = self.conn(id)?;
        if let Some(j) = self
            .installs
            .lock()
            .get(id)
            .filter(|j| j.status == "running")
        {
            return Ok(j.clone());
        }
        let job = InstallJob {
            status: "running".into(),
            log: String::new(),
            exit_code: None,
            started_at_ms: self.now(),
            finished_at_ms: None,
        };
        self.installs.lock().insert(id.to_string(), job.clone());
        let me = self.clone();
        let nid = id.to_string();
        tokio::spawn(async move {
            let cmd = format!("sh -c {}", shell_quote(INSTALL_SCRIPT));
            let finish = |status: &str, code: Option<i64>, extra: Option<String>, log: String| {
                let mut g = me.installs.lock();
                if let Some(j) = g.get_mut(&nid) {
                    let mut l = log;
                    if let Some(x) = extra {
                        l.push_str(&format!("\n{x}\n"));
                    }
                    j.log = tail_chars(&l, INSTALL_LOG_MAX);
                    j.status = status.into();
                    j.exit_code = code;
                    j.finished_at_ms = Some(me.now());
                }
            };
            match conn.session.exec(&cmd).await {
                Err(e) => finish(
                    "failed",
                    None,
                    Some(format!("exec 失败：{}", e.message)),
                    String::new(),
                ),
                Ok(ch) => {
                    let out = collect_merged(ch).await;
                    let status = if out.1 == Some(0) { "done" } else { "failed" };
                    finish(status, out.1, None, out.0);
                    if status == "done" {
                        if let Some(l) = me.link(&nid) {
                            l.reconnect();
                        }
                    }
                }
            }
        });
        Ok(job)
    }
}

fn creds_of(spec: &NodeSpec) -> Credentials {
    Credentials {
        username: spec.username.clone(),
        auth_type: spec.auth_type.clone(),
        password: spec.password.clone(),
        private_key: spec.private_key.clone(),
        passphrase: spec.passphrase.clone(),
    }
}

async fn collect_merged(ch: crate::ssh::session::ExecChannel) -> (String, Option<i64>) {
    use tokio::io::AsyncReadExt;
    let crate::ssh::session::ExecChannel {
        mut io,
        mut stderr,
        exit,
    } = ch;
    let mut log = Vec::<u8>::new();
    let (mut out_done, mut err_done) = (false, false);
    let mut b1 = vec![0u8; 8192];
    let mut b2 = vec![0u8; 8192];
    while !(out_done && err_done) {
        tokio::select! {
            biased;
            r = io.read(&mut b1), if !out_done => match r {
                Ok(0) | Err(_) => out_done = true,
                Ok(n) => log.extend_from_slice(&b1[..n]),
            },
            r = stderr.read(&mut b2), if !err_done => match r {
                Ok(0) | Err(_) => err_done = true,
                Ok(n) => log.extend_from_slice(&b2[..n]),
            },
        }
    }
    let code = exit.await.ok().flatten();
    (String::from_utf8_lossy(&log).into_owned(), code)
}

fn tail_chars(s: &str, max: usize) -> String {
    crate::ssh::text::js_slice_tail(s, max)
}
