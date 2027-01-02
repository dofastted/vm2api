//! Invariants: never pick a proxy here (use bound `vm.proxy` or fail); rename old containers aside
//! and roll back in place on failure; treat only object-naming 404s as not-found; migration boots
//! require the exact pinned image id on the node.
#![allow(clippy::result_large_err)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use vm2_slot::engine::resolve_kernel_dataplane;
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::kind::{ModeOpts, is_codex_vm, is_custom_kvm_mode, is_kvm_runtime};
use vm2_slot::naming::{
    LOCAL_EGRESS_ID, bridge_name, container_name, is_local_egress_proxy, network_name,
};

use crate::crag_publish::{Publications, SubscriptionFiles};
use crate::docker_ssh::SshDockerConnector;
use crate::error::{ClusterError, ClusterResult};
use crate::js::{to_js, to_serde};
use crate::node_files::{
    self as files, BinFile, Prepared, ShaMemo, accept_remote_native_claude_setup,
    migrate_claude_dir, push_crag_slot, push_kvm_kernel_selector, push_live_wrap,
    push_slot_credentials, remote_slot_path, slot_file_set,
};
use crate::node_host::NodeHost;
use crate::node_spec::*;
use crate::remote_fs::{
    NameRng, Owner, read_remote_file_no_follow, remote_file_sha256, run_remote, write_remote_file,
};
use crate::ssh::session::{SshSession, shell_quote};

use vm2_slot::docker_engine::{Engine, EngineError};

mod network;
mod payload;

use network::boot_ipv6;
pub use network::{
    Egress, ensure_remote_egress, ensure_remote_network, probe_remote_accel,
    resolve_remote_egress_ports,
};
pub use payload::{
    AuthCragPush, auth_crag_payload, push_auth_crag_slot, push_kernel_selection,
    push_slot_binaries, push_slot_files, reconcile_slot_credentials, refresh_docker_slot_payload,
};

pub type NodeEngine = Engine<SshDockerConnector>;

fn eng(e: EngineError) -> ClusterError {
    ClusterError::new(e.status, e.code, e.message)
}

fn js_s(vm: &JsValue, k: &str) -> String {
    vm.get(k)
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default()
}

pub trait NodeBootEnv: Send + Sync {
    fn env(&self) -> &SlotEnv;
    fn project_root(&self) -> PathBuf;
    fn routing(&self) -> JsValue;
    fn write_worker_files(&self, vm: &JsValue, ipv6: bool) -> Result<(), String>;
    fn ensure_machine_id(&self, vm: &JsValue) {
        let id = vm
            .get("fingerprint")
            .and_then(|f| f.get("guest_machine_id"))
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        let id = id.trim();
        let vm_id = js_s(vm, "id");
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || vm_id.is_empty() {
            return;
        }
        let dir = self.project_root().join("vms").join(&vm_id);
        let dest = dir.join("machine-id");
        if std::fs::read_to_string(&dest).is_ok_and(|c| c.trim().eq_ignore_ascii_case(id)) {
            return;
        }
        let _ = std::fs::create_dir_all(&dir);
        if std::fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir()) {
            let _ = std::fs::remove_dir_all(&dest);
        } else {
            let _ = std::fs::remove_file(&dest);
        }
        use std::os::unix::fs::OpenOptionsExt as _;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&dest)
        {
            let _ =
                std::io::Write::write_all(&mut f, format!("{}\n", id.to_lowercase()).as_bytes());
        }
    }
    fn live_wrap_files(&self, required: bool) -> Result<Option<Vec<BinFile>>, (String, String)>;
    fn publish_kvm_crag_license<'a>(
        &'a self,
        vm: &'a JsValue,
    ) -> crate::ssh::session::BoxFut<'a, Result<(), String>> {
        let _ = vm;
        Box::pin(async { Err("kvm_crag_license_unwired".to_string()) })
    }
    fn crag_payload(&self, required: bool) -> ClusterResult<Option<(Vec<BinFile>, String)>>;
    fn crag_payload_for(
        &self,
        _vm: &JsValue,
        required: bool,
    ) -> ClusterResult<Option<(Vec<BinFile>, String)>> {
        self.crag_payload(required)
    }
    fn slot_binaries(&self) -> Vec<(String, Option<Vec<u8>>)>;
    fn pool_config(&self) -> Option<vm2_slot::jscompat_local::json::JsObject> {
        None
    }
    /// Wait for the pool switch; guessing false would fail IPv6-bound slots.
    fn ipv6_enabled(&self) -> crate::ssh::session::BoxFut<'_, bool> {
        Box::pin(async { false })
    }
    fn subscription_files(&self, vm: &JsValue) -> Option<SubscriptionFiles> {
        let _ = vm;
        None
    }
    fn project_crag_universal(&self, vm: &JsValue) {
        let _ = vm;
    }
    fn computer_files(&self, vm: &JsValue) -> Option<Vec<(String, Vec<u8>)>> {
        let fp = self
            .project_root()
            .join("vms")
            .join(js_s(vm, "id"))
            .join("kvm")
            .join("fingerprint");
        files::local_computer_files(&fp)
    }
    fn kvm_fingerprint_files(&self, vm: &JsValue) -> Vec<(String, Vec<u8>)> {
        let fp = self
            .project_root()
            .join("vms")
            .join(js_s(vm, "id"))
            .join("kvm")
            .join("fingerprint");
        files::local_kvm_fingerprint_files(&fp)
    }
    fn persist_machine(&self, vm_id: &str, machine: &JsValue) {
        let _ = (vm_id, machine);
    }
    fn after_credentials_push(&self, vm: &JsValue, emailed: bool) {
        let _ = (vm, emailed);
    }
    fn now_ms(&self) -> i64;
    fn allow_tcg(&self) -> bool {
        false
    }
}

pub fn node_host_shape() -> vm2_slot::kernel_config::HostShape {
    vm2_slot::kernel_config::HostShape {
        native: false,
        baked_kernel: true,
        node_paths: None,
        bins: Some((
            concat!("/opt", "/kin-live", "/cli-node").to_string(),
            concat!("/opt", "/kin-live", "/cc-node").to_string(),
        )),
    }
}

pub struct BootSession<'a> {
    pub ns: &'a crate::remote_slot::NodeSession,
    pub rng: &'a dyn NameRng,
}

impl BootSession<'_> {
    fn s(&self) -> &dyn SshSession {
        &*self.ns.conn.session
    }
    fn docker(&self) -> &NodeEngine {
        &self.ns.docker
    }
    fn host(&self) -> &NodeHost {
        &self.ns.host
    }
    fn node_id(&self) -> &str {
        &self.ns.node_id
    }
}

pub struct BootState {
    pub prepared: Prepared,
    pub sha: ShaMemo,
    pub publications: Arc<Publications>,
}

impl Default for BootState {
    fn default() -> Self {
        Self {
            prepared: Prepared::default(),
            sha: ShaMemo::default(),
            publications: Publications::new(),
        }
    }
}

pub trait ImageSource: Send + Sync {
    fn reference(&self, kernel: &str, runtime: &str) -> ClusterResult<String>;
    fn build<'a>(
        &'a self,
        node_id: &'a str,
        kernel: &'a str,
        runtime: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, crate::node_images::ImageJob>;
}

pub struct JobsImageSource(pub Arc<crate::node_images::SlotImageJobs>);

impl ImageSource for JobsImageSource {
    fn reference(&self, kernel: &str, runtime: &str) -> ClusterResult<String> {
        Ok(self.0.spec(kernel, runtime)?.reference)
    }
    fn build<'a>(
        &'a self,
        node_id: &'a str,
        kernel: &'a str,
        runtime: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, crate::node_images::ImageJob> {
        Box::pin(async move {
            match self.0.start(node_id, kernel, runtime) {
                Ok(h) => h.wait().await,
                Err(e) => crate::node_images::ImageJob {
                    status: "failed".into(),
                    reference: String::new(),
                    kernel: kernel.into(),
                    log: e.message,
                    started_at: String::new(),
                    finished_at: None,
                },
            }
        })
    }
}

pub async fn ensure_node_slot_image(
    bs: &BootSession<'_>,
    images: &dyn ImageSource,
    kernel: &str,
    runtime: &str,
) -> Result<String, BootResult> {
    let r = images
        .reference(kernel, runtime)
        .map_err(|e| BootResult::from_err(&e))?;
    let present = |r: String| async move {
        crate::node_images::image_present(bs.docker(), &r)
            .await
            .map_err(|e| BootResult::from_err(&e))
    };
    if present(r.clone()).await? {
        return Ok(r);
    }
    let job = images.build(bs.node_id(), kernel, runtime).await;
    if job.status != "done" || !present(r.clone()).await? {
        let last = crate::ssh::text::js_trim(&job.log)
            .split('\n')
            .next_back()
            .unwrap_or("")
            .to_string();
        return Err(BootResult::fail(
            "slot_image_build_failed",
            format!("节点 {} 构建槽位镜像 {r} 失败：{last}", bs.node_id()),
        ));
    }
    Ok(r)
}

pub trait RelayPort: Send + Sync {
    fn ensure<'a>(
        &'a self,
        node_id: &'a str,
        vm_id: &'a str,
    ) -> crate::ssh::session::BoxFut<'a, ClusterResult<(String, String)>>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct BootResult {
    pub ok: bool,
    pub action: String,
    pub code: Option<String>,
    pub error: Option<String>,
    pub runtime: Option<Value>,
}

impl BootResult {
    fn fail(code: &str, error: impl Into<String>) -> Self {
        Self {
            ok: false,
            action: String::new(),
            code: Some(code.into()),
            error: Some(error.into()),
            runtime: None,
        }
    }
    fn from_err(e: &ClusterError) -> Self {
        Self::fail(&e.code, e.message.clone())
    }
    pub fn to_json(&self) -> Value {
        if self.ok {
            json!({"ok": true, "action": self.action, "runtime": self.runtime})
        } else {
            json!({"ok": false, "code": self.code, "error": self.error})
        }
    }
}

pub fn slot_owner(host: &NodeHost, vm: &JsValue, env: &SlotEnv) -> Owner {
    let o = vm2_slot::owner::slot_runtime_owner(vm, env);
    let (uid, gid) = crate::manager::remote_slot_owner(host, (o.uid as u32, o.gid as u32));
    Owner { uid, gid }
}

fn owner_for(host: &NodeHost, vm: &JsValue, env: &SlotEnv) -> Option<Owner> {
    (host.uid == 0).then(|| slot_owner(host, vm, env))
}

pub fn vm_slot_generation(vm: &JsValue) -> Option<String> {
    let g = js_s(vm, "slot_generation");
    if !g.trim().is_empty() {
        return Some(g.trim().to_owned());
    }
    let c = js_s(vm, "created_at");
    if !c.trim().is_empty() {
        return Some(c.trim().to_owned());
    }
    None
}

fn current_slot_generation(
    root: &std::path::Path,
    id: &str,
    vm: &JsValue,
) -> ClusterResult<Option<String>> {
    let store = vm2_slot::vm_file::VmStore::new(
        root.to_string_lossy(),
        Arc::new(vm2_slot::util::SystemClock),
    );
    let expected = vm_slot_generation(vm);
    let live = store
        .read(id)
        .map_err(|_| ClusterError::new(502, "slot_record_read_failed", "无法校验槽位记录"))?;
    if live.is_none_or(|record| vm_slot_generation(&JsValue::Object(record)) != expected) {
        return Err(ClusterError::new(
            409,
            "remote_dir_generation_mismatch",
            "槽位已删除或重建，拒绝使用过期记录初始化远端目录",
        ));
    }
    Ok(expected)
}

pub fn cluster_computer_policy(env: &dyn NodeBootEnv, vm: &JsValue) -> (bool, bool) {
    let computer = !is_kvm_runtime(vm) && !is_codex_vm(vm) && env.computer_files(vm).is_some();
    let required = computer && vm2_slot::kernel_config::slot_telemetry_enabled(vm);
    (computer, required)
}

async fn publish_subscription(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
    force: bool,
) -> ClusterResult<bool> {
    let pubs = &st.publications;
    let id = js_s(vm, "id");
    let root = crate::manager::remote_slot_dir(bs.host(), &id);
    let files = env.subscription_files(vm);
    pubs.publish(
        bs.s(),
        bs.rng,
        &root,
        owner_for(bs.host(), vm, env.env()),
        files.as_ref(),
        force,
    )
    .await
}

fn stamped_vm(vm: &JsValue) -> JsValue {
    let mut v = vm.clone();
    if let JsValue::Object(o) = &mut v {
        let kernel = match o.get("kernel") {
            Some(k) if k.truthy() && vm2_slot::naming::os_spec(&k.to_js_string()).is_some() => {
                k.clone()
            }
            _ => JsValue::from("ubuntu-24.04"),
        };
        o.set("kernel", kernel);
        let tz = vm2_slot::machine_profile::valid_timezone(&js_s(
            &JsValue::Object(o.clone()),
            "timezone",
        ));
        o.set(
            "timezone",
            if tz.is_empty() {
                "America/Los_Angeles".to_string()
            } else {
                tz
            },
        );
        if !o.get("locale").is_some_and(JsValue::truthy) {
            o.set("locale", vm2_slot::spec::STANDARD_LOCALE);
        }
    }
    v
}

type Backup = (String, bool, Vec<(String, Value)>);

#[derive(Clone, Debug, Default)]
pub struct StartArgs {
    pub recreate: bool,
    pub pinned_image_id: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub async fn start_remote_slot(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    images: &dyn ImageSource,
    relays: &dyn RelayPort,
    vm: &mut JsValue,
    args: &StartArgs,
) -> BootResult {
    start_with_ipv6(bs, st, env, images, relays, vm, args, None).await
}

#[allow(clippy::too_many_arguments)]
async fn start_with_ipv6(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    images: &dyn ImageSource,
    relays: &dyn RelayPort,
    vm: &mut JsValue,
    args: &StartArgs,
    ipv6: Option<bool>,
) -> BootResult {
    let mut backup: Option<Backup> = None;
    let r = start_inner(bs, st, env, images, relays, vm, args, ipv6, &mut backup).await;
    match r {
        Ok(b) => b,
        Err(e) => {
            if let Some((name, was_running, endpoints)) = backup {
                let slot = container_name(&js_s(vm, "id"));
                if let Ok(Some(left)) = bs.docker().inspect_container(&slot).await {
                    let id = left
                        .get("Id")
                        .map(JsValue::to_js_string)
                        .unwrap_or_default();
                    let _ = bs.docker().remove_container(&id, true, true).await;
                }
                if let Ok(Some(b)) = bs.docker().inspect_container(&name).await {
                    let id = b.get("Id").map(JsValue::to_js_string).unwrap_or_default();
                    let _ = bs.docker().rename_container(&id, &slot).await;
                    for (net, ep) in endpoints {
                        let _ = bs.docker().connect_network(&net, &slot, &to_js(&ep)).await;
                    }
                    if was_running {
                        let _ = bs.docker().container_action(&slot, "start", None).await;
                    }
                }
            }
            e
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_inner(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    images: &dyn ImageSource,
    relays: &dyn RelayPort,
    vm: &mut JsValue,
    args: &StartArgs,
    ipv6: Option<bool>,
    backup: &mut Option<Backup>,
) -> Result<BootResult, BootResult> {
    let fail = |e: ClusterError| BootResult::from_err(&e);
    let kvm = is_kvm_runtime(vm);
    if !kvm && vm2_slot::capacity::slot_docker_cpus(vm).is_err() {
        return Err(BootResult::fail(
            "invalid_machine",
            "docker_cpus must be 0 (unlimited) or a number from 0.01 to 16",
        ));
    }
    *vm = stamped_vm(vm);
    let routing = env.routing();
    let id = js_s(vm, "id");
    let kernel = js_s(vm, "kernel");
    let image = match &args.pinned_image_id {
        Some(pin) => {
            let ok = pin.len() == 71
                && pin.starts_with("sha256:")
                && pin[7..]
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            let present = ok
                && crate::node_images::image_present(bs.docker(), pin)
                    .await
                    .map_err(fail)?;
            if !present {
                return Ok(BootResult::fail(
                    "migration_image_missing",
                    "迁移锁定的原始镜像不存在",
                ));
            }
            pin.clone()
        }
        None => {
            match ensure_node_slot_image(bs, images, &kernel, if kvm { "kvm" } else { "docker" })
                .await
            {
                Ok(r) => r,
                Err(r) => return Ok(r),
            }
        }
    };
    // Egress helper needs kin-egress at /usr/local/bin; KVM images bake payload under /opt/kin-guest.
    let egress_image = if kvm {
        match ensure_node_slot_image(bs, images, &kernel, "docker").await {
            Ok(r) => r,
            Err(r) => return Ok(r),
        }
    } else {
        image.clone()
    };
    let owner = slot_owner(bs.host(), vm, env.env());
    let user = format!("{}:{}", owner.uid, owner.gid);
    let remote_dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let slot_dir = env
        .project_root()
        .join("vms")
        .join(&id)
        .to_string_lossy()
        .to_string();
    if resolve_kernel_dataplane(vm, &routing) == Some("crag") {
        env.project_crag_universal(vm);
    }
    let crag = !kvm && resolve_kernel_dataplane(vm, &routing) == Some("crag");
    let subscription = crag && env.subscription_files(vm).is_some();
    let (computer_on, computer_required) = cluster_computer_policy(env, vm);
    let mut accel = vm
        .get("runtime")
        .and_then(|r| r.get("accel"))
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    if kvm && accel != "kvm" && accel != "tcg" {
        match probe_remote_accel(bs.s(), env.allow_tcg()).await {
            Ok(a) => accel = a,
            Err(e) => return Ok(BootResult::fail("kvm_unavailable", e)),
        }
    }
    let digest = push_slot_binaries(bs, st, env, vm).await.map_err(fail)?;
    let ipv6 = match ipv6 {
        Some(v) => v,
        None => boot_ipv6(env, vm).await,
    };
    let eg = match ensure_remote_egress(bs, env, vm, &egress_image, &digest, ipv6).await {
        Ok(e) => e,
        Err(r) => return Ok(r),
    };
    let name = container_name(&id);
    let relay = relays.ensure(bs.node_id(), &id).await.map_err(fail)?;
    let mut existing = bs
        .docker()
        .inspect_container(&name)
        .await
        .map_err(|e| fail(eng(e)))?
        .map(|v| to_serde(&v));
    if kvm {
        if let Some(ex) = &existing {
            backfill_machine(env, vm, ex);
        }
    }
    let env_ref = env.env();
    let matches = existing.as_ref().is_some_and(|ex| {
        ex.pointer("/Config/Image").and_then(Value::as_str) == Some(image.as_str())
            && ex
                .pointer("/HostConfig/NetworkMode")
                .and_then(Value::as_str)
                == Some(eg.network.as_str())
            && ex
                .pointer("/Config/Labels/kin.vm.layout")
                .and_then(Value::as_str)
                == Some(SLOT_LAYOUT)
            && runtime_label_of(ex) == vm2_slot::kind::runtime_kind(vm).as_str()
            && codex_role_matches(ex, vm)
            && cluster_docker_command_ready(vm, ex, &routing, env_ref)
            && (!subscription || has_cluster_subscription_binds_info(ex, &remote_dir))
            && (!computer_required || has_cluster_computer_binds(ex, &remote_dir))
            && ex.pointer("/State/Restarting") != Some(&Value::Bool(true))
            && !args.recreate
    });
    if matches {
        let ex = existing.as_ref().unwrap();
        update_restart_policy(bs.docker(), ex, remote_slot_restart_policy(vm, &routing))
            .await
            .map_err(fail)?;
    }
    let apply = |vm: &mut JsValue, info: Option<&Value>| {
        apply_runtime(
            vm,
            &RuntimeFacts {
                node_id: bs.node_id(),
                name: &name,
                info,
                image: &image,
                network: &eg.network,
                user: &user,
                relays: (&relay.0, &relay.1),
                slot_dir: &slot_dir,
                egress: &eg.mode,
                egress_container: eg.egress.as_deref(),
                routing: &routing,
                accel: (!accel.is_empty()).then_some(accel.as_str()),
                shared_ip: Some(eg.ip.as_str()),
            },
        );
    };
    if matches
        && existing.as_ref().and_then(|e| e.pointer("/State/Running")) == Some(&Value::Bool(true))
    {
        if subscription {
            publish_subscription(bs, st, env, vm, false)
                .await
                .map_err(fail)?;
        }
        reconcile_slot_credentials(bs, st, env, vm)
            .await
            .map_err(fail)?;
        apply(vm, existing.as_ref());
        return Ok(BootResult {
            ok: true,
            action: "already-running".into(),
            code: None,
            error: None,
            runtime: vm.get("runtime").map(to_serde),
        });
    }
    let mut previous_network: Option<String> = None;
    let env_broken = kvm && existing.as_ref().is_some_and(kvm_env_incomplete);
    if let Some(ex) = existing.clone().filter(|_| !matches || env_broken) {
        previous_network = ex
            .pointer("/HostConfig/NetworkMode")
            .and_then(Value::as_str)
            .map(str::to_string);
        let was_running = ex.pointer("/State/Running") == Some(&Value::Bool(true));
        let bname = migration_backup_name(&format!("{name}-pre-recreate"), env.now_ms());
        let nets = user_defined_network_names(&ex);
        let endpoints = network_endpoint_snapshot(&ex);
        let ex_id = ex
            .get("Id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if was_running {
            bs.docker()
                .container_action(&ex_id, "stop", Some(10))
                .await
                .map_err(|e| fail(eng(e)))?;
        }
        bs.docker()
            .rename_container(&ex_id, &bname)
            .await
            .map_err(|e| fail(eng(e)))?;
        *backup = Some((bname, was_running, endpoints));
        for net in nets {
            let _ = bs.docker().disconnect_network(&net, &ex_id).await;
        }
        existing = None;
    }
    env.write_worker_files(vm, ipv6)
        .map_err(|e| BootResult::fail("remote_slot_failed", e))?;
    env.ensure_machine_id(vm);
    push_slot_files(bs, st, env, vm, &["run", "seed"])
        .await
        .map_err(fail)?;
    if subscription {
        publish_subscription(bs, st, env, vm, true)
            .await
            .map_err(fail)?;
    }
    let computer = if computer_on {
        let rt = runtime_etc(env, vm, &user);
        match env.computer_files(vm) {
            Some(f) => files::push_cluster_computer(
                bs.s(),
                bs.rng,
                f,
                rt,
                &remote_dir,
                owner_for(bs.host(), vm, env_ref),
            )
            .await
            .map_err(fail)?,
            None => false,
        }
    } else {
        false
    };
    let managed = computer
        && env
            .computer_files(vm)
            .is_some_and(|f| f.iter().any(|(r, _)| r.starts_with(MANAGED_SETTINGS_D_REL)));
    if existing.is_none() {
        migrate_claude_dir(
            bs.s(),
            bs.rng,
            &remote_dir,
            owner_for(bs.host(), vm, env_ref),
        )
        .await
        .map_err(fail)?;
    }
    if kvm {
        let k = shell_quote(&format!("{remote_dir}/kvm"));
        run_remote(
            bs.s(),
            &format!("umask 077 && mkdir -p {k} && chmod 700 {k}"),
            None,
            None,
        )
        .await
        .map_err(fail)?;
        let kvm_fp = env.kvm_fingerprint_files(vm);
        if !kvm_fp.is_empty() {
            files::push_cluster_kvm_fingerprint(
                bs.s(),
                bs.rng,
                kvm_fp,
                &remote_dir,
                owner_for(bs.host(), vm, env_ref),
            )
            .await
            .map_err(fail)?;
        }
    }
    reconcile_slot_credentials(bs, st, env, vm)
        .await
        .map_err(fail)?;
    if let Some(prev) = previous_network.filter(|p| *p != eg.network) {
        crate::remote_slot::release_remote_egress(bs.ns, &prev)
            .await
            .map_err(fail)?;
    }
    let mut action = "started";
    if existing.is_none() {
        let custom_os = vm2_slot::kind::is_custom_os_slot(vm, &ModeOpts::default(), env_ref);
        let remote_root = bs.host().root.trim_end_matches('/').to_string();
        let store = if custom_os {
            resolve_remote_shared_store_dir(
                "",
                &remote_root,
                env_ref.get_or_empty("KIN_REMOTE_SHARED_STORE_DIR"),
            )
        } else {
            String::new()
        };
        let os_dir = if kvm && is_custom_kvm_mode(vm, &ModeOpts::default(), env_ref) {
            let raw = env_ref.get_or_empty("KIN_REMOTE_CRAG_DEBIAN13_OS_DIR");
            if !raw.is_empty() {
                raw.trim().to_string()
            } else if remote_root.is_empty() {
                String::new()
            } else {
                format!("{remote_root}/share/os/crag-debian13")
            }
        } else {
            String::new()
        };
        let custom_user = vm2_slot::kind::slot_user(vm, &ModeOpts::default(), env_ref)
            != vm2_slot::kind::DEFAULT_SLOT_USER;
        let regular = if !kvm && computer {
            regular_etc_names(bs, env, vm, &image).await
        } else {
            Vec::new()
        };
        let (persona_mac, computer_hostname) = if !kvm && computer {
            let fp = env
                .project_root()
                .join("vms")
                .join(js_s(vm, "id"))
                .join("kvm")
                .join("fingerprint");
            (
                crate::node_spec::local_computer_mac(&fp),
                crate::node_spec::local_computer_hostname(&fp),
            )
        } else {
            (String::new(), String::new())
        };
        let body = slot_container_body(
            vm,
            &BodyOpts {
                image: image.clone(),
                network: eg.network.clone(),
                ip: eg.ip.clone(),
                remote_dir: remote_dir.clone(),
                user: user.clone(),
                routing: routing.clone(),
                accel: accel.clone(),
                subscription,
                computer,
                managed_settings: managed,
                runtime_etc: (computer && custom_user).then_some(true),
                regular_etc_names: regular,
                shared_store_dir: store,
                os_assets_dir: os_dir,
                env_remote_store: env_ref.trimmed("KIN_REMOTE_SHARED_STORE_DIR"),
                env_remote_os_dir: env_ref.trimmed("KIN_REMOTE_CRAG_DEBIAN13_OS_DIR"),
                env_store_mode: env_ref.trimmed("KIN_KVM_STORE_MODE"),
                env_store_blk: env_ref.trimmed("KIN_KVM_STORE_BLK_IMAGE"),
                mac: persona_mac,
                computer_hostname,
            },
            env_ref,
        );
        bs.docker()
            .create_container(&name, &to_js(&body))
            .await
            .map_err(|e| fail(eng(e)))?;
        action = "created";
    }
    bs.docker()
        .container_action(&name, "start", None)
        .await
        .map_err(|e| fail(eng(e)))?;
    if kvm {
        let argv = kvm_bind_chown_argv(&name, vm, env_ref);
        run_remote(
            bs.s(),
            &argv
                .iter()
                .map(|a| shell_quote(a))
                .collect::<Vec<_>>()
                .join(" "),
            Some(Duration::from_millis(15_000)),
            None,
        )
        .await
        .map_err(fail)?;
    }
    let info = bs
        .docker()
        .inspect_container(&name)
        .await
        .map_err(|e| fail(eng(e)))?
        .map(|v| to_serde(&v));
    apply(vm, info.as_ref());
    if let Some((bname, ..)) = backup.take() {
        let _ = bs.docker().remove_container(&bname, true, true).await;
    }
    Ok(BootResult {
        ok: true,
        action: action.into(),
        code: None,
        error: None,
        runtime: vm.get("runtime").map(to_serde),
    })
}

fn runtime_etc(env: &dyn NodeBootEnv, vm: &JsValue, user: &str) -> Option<(String, String)> {
    let e = env.env();
    let name = vm2_slot::kind::slot_user(vm, &ModeOpts::default(), e);
    if name == vm2_slot::kind::DEFAULT_SLOT_USER {
        return None;
    }
    let mut p = user.split(':');
    let uid: u32 = p.next()?.parse().ok()?;
    let gid: u32 = p.next()?.parse().ok()?;
    Some(files::render_slot_passwd_group(
        &name,
        uid,
        gid,
        &vm2_slot::kind::slot_home(vm, &ModeOpts::default(), e),
    ))
}

async fn regular_etc_names(
    bs: &BootSession<'_>,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
    image: &str,
) -> Vec<String> {
    let fp = env
        .project_root()
        .join("vms")
        .join(js_s(vm, "id"))
        .join("kvm")
        .join("fingerprint");
    let candidates = files::local_regular_etc_names(&fp);
    if candidates.is_empty() {
        return Vec::new();
    }
    let path = format!(
        "/images/{}/json",
        vm2_slot::docker_engine::encode_uri_component(image)
    );
    let Ok(res) = bs
        .docker()
        .request("GET", &path, None, Duration::from_secs(30))
        .await
    else {
        return Vec::new();
    };
    if res.status != 200 {
        return Vec::new();
    }
    let ok = serde_json::from_slice::<Value>(&res.body)
        .ok()
        .and_then(|v| {
            v.pointer("/Config/Labels/org.vm2api.regular-etc-targets")
                .and_then(Value::as_str)
                .map(|s| s == "1")
        })
        .unwrap_or(false);
    if ok { candidates } else { Vec::new() }
}

fn backfill_machine(env: &dyn NodeBootEnv, vm: &mut JsValue, ex: &Value) {
    let rows: Vec<String> = ex
        .pointer("/Config/Env")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let get = |k: &str| {
        rows.iter()
            .rev()
            .find_map(|r| r.strip_prefix(&format!("{k}=")).map(str::to_string))
    };
    let machine = vm
        .get("machine")
        .and_then(JsValue::as_object)
        .cloned()
        .unwrap_or_default();
    let mac = {
        let a = vm2_slot::spec::mac_ok(machine.get("mac"));
        if a.is_empty() {
            vm2_slot::spec::mac_ok(get("KIN_KVM_MAC").map(JsValue::from).as_ref())
        } else {
            a
        }
    };
    let mac = if mac.is_empty() {
        let hw = env
            .project_root()
            .join("vms")
            .join(js_s(vm, "id"))
            .join("kvm")
            .join("fingerprint")
            .join("hardware.json");
        std::fs::read(&hw)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .map(|h| {
                let pick = h
                    .get("en0_mac")
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                    .or_else(|| h.get("mac"));
                vm2_slot::spec::mac_ok(pick.map(to_js).as_ref())
            })
            .unwrap_or_default()
    } else {
        mac
    };
    let mac = if mac.is_empty() {
        vm2_slot::spec::mac_ok(
            vm.get("fingerprint")
                .and_then(|f| f.get("hardware"))
                .and_then(|h| h.get("mac")),
        )
    } else {
        mac
    };
    let serial = {
        let a = vm2_slot::spec::disk_serial_ok(machine.get("disk_serial"));
        if a.is_empty() {
            vm2_slot::spec::disk_serial_ok(get("KIN_KVM_DISK_SERIAL").map(JsValue::from).as_ref())
        } else {
            a
        }
    };
    if mac.is_empty() && serial.is_empty() {
        return;
    }
    let mut m = machine.clone();
    let mut changed = false;
    if !mac.is_empty() && m.get("mac").and_then(JsValue::as_str) != Some(mac.as_str()) {
        m.set("mac", mac);
        changed = true;
    }
    if !serial.is_empty() && m.get("disk_serial").and_then(JsValue::as_str) != Some(serial.as_str())
    {
        m.set("disk_serial", serial);
        changed = true;
    }
    if changed {
        if let JsValue::Object(o) = vm {
            o.set("machine", m.clone());
        }
        env.persist_machine(&js_s(vm, "id"), &JsValue::Object(m));
    }
}

pub async fn update_restart_policy(
    docker: &NodeEngine,
    info: &Value,
    policy: &str,
) -> ClusterResult<bool> {
    let cur = info
        .pointer("/HostConfig/RestartPolicy/Name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("no");
    if cur == policy {
        return Ok(false);
    }
    let id = info.get("Id").and_then(Value::as_str).unwrap_or("");
    docker
        .update_container(
            id,
            &to_js(&json!({"RestartPolicy": {"Name": policy}})),
            Duration::from_millis(15_000),
        )
        .await
        .map_err(eng)?;
    Ok(true)
}

pub async fn reload_remote_slot(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    images: &dyn ImageSource,
    relays: &dyn RelayPort,
    vm: &mut JsValue,
) -> BootResult {
    match reload_inner(bs, st, env, images, relays, vm).await {
        Ok(r) | Err(r) => r,
    }
}

async fn reload_inner(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    images: &dyn ImageSource,
    relays: &dyn RelayPort,
    vm: &mut JsValue,
) -> Result<BootResult, BootResult> {
    let fail = |e: ClusterError| BootResult::from_err(&e);
    let kvm = is_kvm_runtime(vm);
    if !kvm && vm2_slot::capacity::slot_docker_cpus(vm).is_err() {
        return Err(BootResult::fail(
            "invalid_machine",
            "docker_cpus must be 0 (unlimited) or a number from 0.01 to 16",
        ));
    }
    *vm = stamped_vm(vm);
    let routing = env.routing();
    let id = js_s(vm, "id");
    let kernel = js_s(vm, "kernel");
    let image =
        match ensure_node_slot_image(bs, images, &kernel, if kvm { "kvm" } else { "docker" }).await
        {
            Ok(r) => r,
            Err(r) => return Ok(r),
        };
    let egress_image = if kvm {
        match ensure_node_slot_image(bs, images, &kernel, "docker").await {
            Ok(r) => r,
            Err(r) => return Ok(r),
        }
    } else {
        image.clone()
    };
    let owner = slot_owner(bs.host(), vm, env.env());
    let user = format!("{}:{}", owner.uid, owner.gid);
    let remote_dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let slot_dir = env
        .project_root()
        .join("vms")
        .join(&id)
        .to_string_lossy()
        .to_string();
    let subscription = !kvm
        && resolve_kernel_dataplane(vm, &routing) == Some("crag")
        && env.subscription_files(vm).is_some();
    let digest = push_slot_binaries(bs, st, env, vm).await.map_err(fail)?;
    let ipv6 = boot_ipv6(env, vm).await;
    let eg = match ensure_remote_egress(bs, env, vm, &egress_image, &digest, ipv6).await {
        Ok(e) => e,
        Err(r) => return Ok(r),
    };
    let name = container_name(&id);
    let existing = bs
        .docker()
        .inspect_container(&name)
        .await
        .map_err(|e| fail(eng(e)))?
        .map(|v| to_serde(&v));
    let env_ref = env.env();
    let (_, computer_required) = cluster_computer_policy(env, vm);
    let usable = existing.as_ref().is_some_and(|ex| {
        ex.pointer("/Config/Image").and_then(Value::as_str) == Some(image.as_str())
            && ex
                .pointer("/HostConfig/NetworkMode")
                .and_then(Value::as_str)
                == Some(eg.network.as_str())
            && ex
                .pointer("/Config/Labels/kin.vm.layout")
                .and_then(Value::as_str)
                == Some(SLOT_LAYOUT)
            && runtime_label_of(ex) == vm2_slot::kind::runtime_kind(vm).as_str()
            && codex_role_matches(ex, vm)
            && cluster_docker_command_ready(vm, ex, &routing, env_ref)
            && (!subscription || has_cluster_subscription_binds_info(ex, &remote_dir))
            && (!computer_required || has_cluster_computer_binds(ex, &remote_dir))
    });
    if !usable {
        let args = StartArgs {
            recreate: existing.is_some(),
            pinned_image_id: None,
        };
        return Ok(start_with_ipv6(bs, st, env, images, relays, vm, &args, Some(ipv6)).await);
    }
    let ex = existing.unwrap();
    update_restart_policy(bs.docker(), &ex, remote_slot_restart_policy(vm, &routing))
        .await
        .map_err(fail)?;
    let relay = relays.ensure(bs.node_id(), &id).await.map_err(fail)?;
    env.write_worker_files(vm, ipv6)
        .map_err(|e| BootResult::fail("remote_slot_failed", e))?;
    push_slot_files(bs, st, env, vm, &["run", "seed"])
        .await
        .map_err(fail)?;
    if subscription {
        publish_subscription(bs, st, env, vm, true)
            .await
            .map_err(fail)?;
    }
    reconcile_slot_credentials(bs, st, env, vm)
        .await
        .map_err(fail)?;
    let running = ex.pointer("/State/Running") == Some(&Value::Bool(true));
    if kvm && running {
        let argv = kvm_bind_chown_argv(&name, vm, env_ref);
        run_remote(
            bs.s(),
            &argv
                .iter()
                .map(|a| shell_quote(a))
                .collect::<Vec<_>>()
                .join(" "),
            Some(Duration::from_millis(15_000)),
            None,
        )
        .await
        .map_err(fail)?;
        if resolve_kernel_dataplane(vm, &routing) == Some("crag") {
            env.publish_kvm_crag_license(vm)
                .await
                .map_err(|e| BootResult::fail("kvm_crag_license_failed", e))?;
        }
        if !is_custom_kvm_mode(vm, &ModeOpts::default(), env_ref) {
            let mut exec_vm = vm.clone();
            if let JsValue::Object(o) = &mut exec_vm {
                let mut rt = o
                    .get("runtime")
                    .and_then(JsValue::as_object)
                    .cloned()
                    .unwrap_or_default();
                rt.set("container", name.clone());
                rt.set("type", "kvm");
                o.set("runtime", rt);
            }
            let script = KVM_CRAG_APPARMOR_SCRIPT;
            let mut argv = vec![
                "python3".to_string(),
                "-c".into(),
                script.into(),
                "--".into(),
                "systemctl".into(),
                "restart".into(),
                "kin-kernel.service".into(),
            ];
            argv = vm2_slot::slot_exec::slot_exec_argv(
                &exec_vm,
                &argv,
                &vm2_slot::slot_exec::SlotExecOpts {
                    user: Some("0".into()),
                    interactive: true,
                    ..Default::default()
                },
            );
            let mut full = vec!["docker".to_string()];
            full.extend(argv);
            run_remote(
                bs.s(),
                &full
                    .iter()
                    .map(|a| shell_quote(a))
                    .collect::<Vec<_>>()
                    .join(" "),
                Some(Duration::from_millis(60_000)),
                None,
            )
            .await
            .map_err(fail)?;
        }
    } else {
        bs.docker()
            .container_action(&name, if running { "restart" } else { "start" }, None)
            .await
            .map_err(|e| fail(eng(e)))?;
        if kvm {
            let argv = kvm_bind_chown_argv(&name, vm, env_ref);
            run_remote(
                bs.s(),
                &argv
                    .iter()
                    .map(|a| shell_quote(a))
                    .collect::<Vec<_>>()
                    .join(" "),
                Some(Duration::from_millis(15_000)),
                None,
            )
            .await
            .map_err(fail)?;
        }
    }
    let info = bs
        .docker()
        .inspect_container(&name)
        .await
        .map_err(|e| fail(eng(e)))?
        .map(|v| to_serde(&v));
    let accel = vm
        .get("runtime")
        .and_then(|r| r.get("accel"))
        .map(JsValue::to_js_string);
    apply_runtime(
        vm,
        &RuntimeFacts {
            node_id: bs.node_id(),
            name: &name,
            info: info.as_ref(),
            image: &image,
            network: &eg.network,
            user: &user,
            relays: (&relay.0, &relay.1),
            slot_dir: &slot_dir,
            egress: &eg.mode,
            egress_container: eg.egress.as_deref(),
            routing: &routing,
            accel: accel.as_deref().filter(|a| !a.is_empty()),
            shared_ip: Some(eg.ip.as_str()),
        },
    );
    Ok(BootResult {
        ok: true,
        action: if running { "reloaded" } else { "started" }.into(),
        code: None,
        error: None,
        runtime: vm.get("runtime").map(to_serde),
    })
}

pub const KVM_CRAG_APPARMOR_SCRIPT: &str = include_str!("../assets/kin-crag-apparmor");
