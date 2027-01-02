use crate::cp_wire::host::HostPlane;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vm2_slot::docker_api::{ContainerDetails, DockerApi, DockerError, ExecRequest, UpdateRequest};
use vm2_slot::docker_engine::{Engine, UnixConnector};
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::spec::HostFacts;

mod host;
mod runtime;

pub use host::{BootHost, HostBoot};

fn val(o: &JsObject) -> Value {
    to_serde(&JsValue::Object(o.clone()))
}

fn obj(v: &Value) -> JsObject {
    match from_serde(v) {
        JsValue::Object(o) => o,
        _ => JsObject::new(),
    }
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_owned()
}

fn fail(code: &str, error: impl Into<String>) -> Value {
    json!({ "ok": false, "code": code, "error": error.into() })
}

fn refuse(error: impl Into<String>) -> Value {
    json!({ "ok": false, "error": error.into() })
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(_) => true,
    }
}

pub struct LocalSlots {
    pub project_root: PathBuf,
    pub env: SlotEnv,
    pub engine: Arc<Engine<UnixConnector>>,
    pub identity: Arc<vm2_slot::identity::source::SlotIdentity>,
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
    pub host: Arc<dyn BootHost>,
    pub egress: Arc<crate::cp_wire::egress::EgressHost>,
    pub clock: Arc<dyn vm2_slot::util::Clock>,
    pub self_mounts: tokio::sync::OnceCell<Vec<vm2_slot::host_path::MountEntry>>,
}

pub const KVM_GUEST_LOGS: [&str; 2] = ["console.log", "entry.log"];

/// Rotate `kvm/{console,entry}.log` to `.prev` before start because `kin-kvm-entry` truncates them.
pub fn keep_previous_guest_logs(kvm_dir: &Path, vm_id: &str) {
    for name in KVM_GUEST_LOGS {
        let from = kvm_dir.join(name);
        let to = kvm_dir.join(format!("{name}.prev"));
        match std::fs::rename(&from, &to) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(vm = %vm_id, file = name, "could not keep the previous guest log: {e}");
            }
        }
    }
}

fn merge(a: Value, b: Value) -> Value {
    let mut a = a;
    if let (Value::Object(x), Value::Object(y)) = (&mut a, b) {
        for (k, v) in y {
            x.insert(k, v);
        }
    }
    a
}

fn public_ip_of(env: &SlotEnv) -> &str {
    vm2_slot::docker_engine::public_ip(env.get("PUBLIC_HOST"))
}

fn owner_ids(vm: &Value, env: &SlotEnv) -> (Option<u32>, Option<u32>) {
    let o = vm2_slot::owner::slot_runtime_owner(&from_serde(vm), env);
    let c = |x: f64| (x.fract() == 0.0 && x >= 0.0).then_some(x as u32);
    (c(o.uid), c(o.gid))
}

fn ensure_outer_socks(vm: &JsValue) -> Result<(), Value> {
    if vm2_slot::naming::is_local_egress_proxy(vm.get("proxy")) {
        return Ok(());
    }
    let wants = vm2_slot::runfiles::vm_wants_outer_socks(vm);
    if vm.get("proxy_required") == Some(&JsValue::Bool(false)) && !wants {
        return Ok(());
    }
    if !wants {
        return Err(refuse("slot SOCKS5 proxy is required"));
    }
    Ok(())
}

const ETC_TARGETS: [&str; 4] = ["os-release", "debian_version", "localtime", "timezone"];

pub const REGULAR_ETC_TARGETS_LABEL: &str = "org.vm2api.regular-etc-targets";

async fn image_label(engine: &Engine<UnixConnector>, image: &str, label: &str) -> Option<String> {
    let path = format!(
        "/images/{}/json",
        vm2_slot::docker_engine::encode_uri_component(image)
    );
    let res = engine
        .request("GET", &path, None, std::time::Duration::from_secs(5))
        .await
        .ok()?;
    if res.status != 200 {
        return None;
    }
    let doc = res.json()?;
    Some(
        doc.get("Config")
            .and_then(|c| c.get("Labels"))
            .and_then(|l| l.get(label))
            .map(JsValue::to_js_string)
            .unwrap_or_default()
            .trim()
            .to_owned(),
    )
}

pub const KVM_BASE_ID_PATH: &str = "/opt/kin-kvm/base.id";

pub(crate) const KVM_ENTRY_PATH: &str = "/usr/local/bin/kin-kvm-entry";

pub const BASE_PROBE_PREFIX: &str = "kin-vm2-base-probe-";

fn tar_first_file(buf: &[u8]) -> Option<Vec<u8>> {
    let mut at = 0usize;
    while at + 512 <= buf.len() {
        let h = &buf[at..at + 512];
        if h.iter().all(|b| *b == 0) {
            return None;
        }
        let size_field = std::str::from_utf8(&h[124..136]).ok()?;
        let size = u64::from_str_radix(size_field.trim_matches(|c: char| c == '\0' || c == ' '), 8)
            .ok()? as usize;
        let body = at + 512;
        if body + size > buf.len() {
            return None;
        }
        if matches!(h[156], b'0' | 0) {
            return Some(buf[body..body + size].to_vec());
        }
        at = body + size.div_ceil(512) * 512;
    }
    None
}

async fn image_base_id(
    engine: &Engine<UnixConnector>,
    image: &str,
) -> Result<Option<String>, DockerError> {
    Ok(image_file(engine, image, KVM_BASE_ID_PATH)
        .await?
        .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
        .filter(|b| !b.is_empty()))
}

/// Copies one file out of a never-started throwaway container; only a path-matching 404 returns `Ok(None)`.
pub(crate) async fn image_file(
    engine: &Engine<UnixConnector>,
    image: &str,
    file: &str,
) -> Result<Option<Vec<u8>>, DockerError> {
    let name = format!(
        "{BASE_PROBE_PREFIX}{}",
        &vm2_slot::lifecycle::power::uuid_v4().replace('-', "")[..12]
    );
    let body = from_serde(&json!({
        "Image": image,
        "Entrypoint": ["/bin/true"],
        "Cmd": [],
        "NetworkDisabled": true,
        "Labels": { "io.vm2.task": "vm2-kvm-base-probe" },
        "HostConfig": { "NetworkMode": "none" },
    }));
    let id = engine
        .create_container(&name, &body)
        .await
        .map_err(|e| e.into_docker(vm2_slot::docker_engine::Missing::Container))?;
    let path = format!(
        "/containers/{}/archive?path={}",
        vm2_slot::docker_engine::encode_uri_component(&id),
        vm2_slot::docker_engine::encode_uri_component(file)
    );
    let read = engine
        .request("GET", &path, None, std::time::Duration::from_secs(15))
        .await;
    let removed = engine.remove_container(&id, true, true).await;
    let res = read.map_err(|e| e.into_docker(vm2_slot::docker_engine::Missing::Container))?;
    if let Err(e) = removed {
        return Err(e.into_docker(vm2_slot::docker_engine::Missing::Container));
    }
    match res.status {
        200 => Ok(tar_first_file(&res.body)),
        404 if vm2_slot::docker_engine::docker_message(&res).contains(file) => Ok(None),
        s => Err(DockerError::Api {
            status: s,
            message: vm2_slot::docker_engine::docker_message(&res),
        }),
    }
}

fn extract_docker_container_id_from_mountinfo(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let mut rest = line;
        while let Some(pos) = rest.find("/containers/") {
            let after = &rest[pos + "/containers/".len()..];
            if after.len() >= 65
                && after.as_bytes()[64] == b'/'
                && after[..64].bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Some(after[..64].to_ascii_lowercase());
            }
            rest = after;
        }
    }
    None
}

fn self_container_id_from_proc() -> Option<String> {
    let raw = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    extract_docker_container_id_from_mountinfo(&raw)
}

fn path_covered_by_mounts(mounts: &[vm2_slot::host_path::MountEntry], cwd: &str, p: &str) -> bool {
    if p.is_empty() {
        return false;
    }
    let abs = vm2_slot::jscompat_local::path::resolve(cwd, &[p]);
    mounts.iter().any(|e| {
        abs == e.destination || {
            let prefix = if e.destination.ends_with('/') {
                e.destination.clone()
            } else {
                format!("{}/", e.destination)
            };
            abs.starts_with(&prefix)
        }
    })
}

impl LocalSlots {
    fn root(&self) -> String {
        self.project_root.to_string_lossy().to_string()
    }

    fn is_in_container(&self) -> bool {
        Path::new(concat!("/", ".dockerenv")).exists()
            || Path::new("/run/.containerenv").exists()
            || !self.env.trimmed("VM2API_CONTAINER_NAME").is_empty()
    }

    fn host_root_env(&self) -> String {
        let primary = self.env.trimmed("VM2API_HOST_ROOT");
        if primary.is_empty() {
            self.env.trimmed("KIN_HOST_ROOT")
        } else {
            primary
        }
    }

    fn ensure_shared_store_mounted(&self, host: &HostFacts, store_dir: &str) -> Result<(), Value> {
        if !self.is_in_container() {
            return Ok(());
        }
        // Check real container mounts before `host.host_map`: `install.sh` sets `VM2API_HOST_ROOT`,
        // which synthesizes a `project_root` entry even when Compose is missing `./store`.
        if let Some(mounts) = self.self_mounts.get().filter(|m| !m.is_empty()) {
            if path_covered_by_mounts(mounts, &host.cwd, store_dir) {
                return Ok(());
            }
            return Err(fail(
                "shared_store_not_mounted",
                format!(
                    "shared store directory {store_dir} is not bind-mounted into the control-plane container; bind-mount ./store:{store_dir} (or mount the whole project root with VM2API_HOST_ROOT) in Docker Compose and recreate the control-plane container"
                ),
            ));
        }
        if host.host_map.is_empty() {
            return Ok(());
        }
        if path_covered_by_mounts(&host.host_map, &host.cwd, store_dir) {
            return Ok(());
        }
        Err(fail(
            "shared_store_not_mounted",
            format!(
                "shared store directory {store_dir} is not bind-mounted into the control-plane container; bind-mount ./store:{store_dir} in Docker Compose or set VM2API_HOST_ROOT"
            ),
        ))
    }

    fn active_crag_caps(&self, js: &JsValue, rjs: &JsValue, home: &Path) -> Option<JsValue> {
        if vm2_slot::kind::is_codex_vm(js)
            || vm2_slot::engine::resolve_kernel_dataplane(js, rjs) != Some("crag")
        {
            return None;
        }
        if let Some(manifest) = js
            .get("kernel_installation")
            .and_then(|k| k.get("manifest"))
            .filter(|m| m.truthy())
        {
            return manifest.get("capabilities").filter(|c| c.truthy()).cloned();
        }
        let home_str = home.to_string_lossy();
        if !home_str.is_empty() {
            let installed = vm2_slot::jscompat_local::path::join(&[&home_str, ".kin", "crag-v2"]);
            if let Some(m) = vm2_slot::kernel_config::read_manifest_json_from_dir(&installed) {
                return m.get("capabilities").filter(|c| c.truthy()).cloned();
            }
        }
        vm2_slot::kernel_config::active_crag_manifest_for_slot(
            &self.root(),
            js,
            &home_str,
            &self.env,
            self.host.process_arch(),
        )
        .and_then(|m| m.get("capabilities").filter(|c| c.truthy()).cloned())
    }

    async fn inspect(&self, name: &str) -> Result<Option<ContainerDetails>, Value> {
        match self.engine.inspect(name).await {
            Ok(d) => Ok(Some(d)),
            Err(DockerError::NotFound) => Ok(None),
            Err(e) => Err(fail("docker_unavailable", e.to_string())),
        }
    }

    async fn discover_self_mounts(
        &self,
        project_root: &str,
    ) -> Result<Vec<vm2_slot::host_path::MountEntry>, String> {
        let root = vm2_slot::jscompat_local::path::resolve("/", &[project_root]);
        let prefix = if root.ends_with('/') {
            root.clone()
        } else {
            format!("{root}/")
        };
        let mut candidates = Vec::new();
        let explicit = self.env.trimmed("VM2API_CONTAINER_NAME");
        if !explicit.is_empty() {
            candidates.push(explicit);
        }
        if let Some(cid) = self_container_id_from_proc() {
            if !candidates.contains(&cid) {
                candidates.push(cid);
            }
        }
        let hostname = vm2_cluster::local_status::system_hostname();
        if !hostname.is_empty() && !candidates.contains(&hostname) {
            candidates.push(hostname);
        }
        if !candidates.iter().any(|c| c == "vm2api") {
            candidates.push("vm2api".to_owned());
        }
        for name in candidates {
            let details = match self.engine.inspect(&name).await {
                Ok(d) => d,
                Err(DockerError::NotFound) => continue,
                Err(e) => {
                    tracing::warn!(
                        container = %name,
                        error = %e,
                        "[boot] transient error inspecting control-plane container mounts"
                    );
                    // Fail closed on non-404 errors to avoid falling through to a sibling container and poisoning OnceCell.
                    return Err(e.to_string());
                }
            };
            let Some(mounts_val) = details.inspected.mounts.as_ref() else {
                continue;
            };
            let raw = vm2_slot::jscompat_local::json::stringify(mounts_val);
            let parsed = vm2_slot::host_path::parse_mounts(&raw, "/");
            if parsed
                .iter()
                .any(|m| m.destination == root || m.destination.starts_with(&prefix))
            {
                return Ok(parsed);
            }
        }
        Ok(Vec::new())
    }

    pub(crate) async fn resolve_host_facts(&self) -> Result<HostFacts, Value> {
        let mut host = self.host.host_facts();
        if self.is_in_container() && !host.project_root.is_empty() {
            let host_root = self.host_root_env();
            match self
                .self_mounts
                .get_or_try_init(|| async { self.discover_self_mounts(&host.project_root).await })
                .await
            {
                Ok(mounts) => {
                    if !mounts.is_empty() {
                        host.host_map = vm2_slot::host_path::build_host_map(
                            &host.project_root,
                            &host_root,
                            mounts,
                            &host.cwd,
                        );
                        // Retain self-mount entries covering an external `KIN_SHARED_STORE_DIR` outside `project_root`.
                        let store_dir = vm2_slot::spec::shared_store_base(&host, &self.env);
                        if !store_dir.is_empty()
                            && !path_covered_by_mounts(&host.host_map, &host.cwd, &store_dir)
                        {
                            let abs_store =
                                vm2_slot::jscompat_local::path::resolve(&host.cwd, &[&store_dir]);
                            let mut extra_added = false;
                            for m in mounts {
                                let covered = abs_store == m.destination || {
                                    let prefix = if m.destination.ends_with('/') {
                                        m.destination.clone()
                                    } else {
                                        format!("{}/", m.destination)
                                    };
                                    abs_store.starts_with(&prefix)
                                };
                                if covered {
                                    host.host_map.push(m.clone());
                                    extra_added = true;
                                }
                            }
                            if extra_added {
                                host.host_map
                                    .sort_by_key(|e| std::cmp::Reverse(e.destination.len()));
                            }
                        }
                    }
                }
                Err(err) => {
                    if host_root.is_empty() {
                        return Err(fail(
                            "docker_unavailable",
                            format!(
                                "failed to inspect control-plane container mounts (set VM2API_HOST_ROOT or retry when Docker is healthy): {err}"
                            ),
                        ));
                    }
                }
            }
        }
        Ok(host)
    }

    async fn start_container(&self, target: &str, id: &str, local_kvm: bool) -> Result<(), String> {
        if local_kvm {
            keep_previous_guest_logs(&self.project_root.join("vms").join(id).join("kvm"), id);
        }
        self.engine.start(target).await.map_err(|e| e.to_string())
    }

    async fn kvm_bind_chown(&self, name: &str, vm: &Value) -> Result<(), Value> {
        let js = from_serde(vm);
        if !vm2_slot::kind::is_kvm_runtime(&js) {
            return Ok(());
        }
        let owner = vm2_slot::owner::runtime_user(&js, &self.env);
        let req = ExecRequest {
            cmd: vec![
                "chown".into(),
                "-R".into(),
                owner,
                "/slot/run".into(),
                "/slot/home".into(),
            ],
            ..ExecRequest::default()
        };
        match self.engine.exec(name, &req).await {
            Ok(out) if out.exit_code == 0 => Ok(()),
            Ok(out) => {
                let text = String::from_utf8_lossy(if out.stderr.is_empty() {
                    &out.stdout
                } else {
                    &out.stderr
                })
                .trim()
                .to_owned();
                Err(refuse(format!(
                    "kvm bind chown: {}",
                    if text.is_empty() { "failed" } else { &text }
                )))
            }
            Err(e) => Err(refuse(format!("kvm bind chown: {e}"))),
        }
    }

    pub async fn start(&self, vm: &mut Value, recreate: bool) -> Value {
        self.start_with(vm, recreate, false).await
    }

    pub async fn start_with(
        &self,
        vm: &mut Value,
        recreate: bool,
        use_installed_crag: bool,
    ) -> Value {
        let routing = self.host.routing();
        let rjs = from_serde(&routing);
        let id = s(vm, "id");
        let js_init = from_serde(vm);
        if vm2_slot::kind::uses_host_codex_runtime(&js_init, &self.env) {
            let mut rt = vm
                .get("runtime")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if vm2_slot::kind::is_host_runtime(&js_init) {
                rt.insert("type".into(), json!("host"));
                rt.insert("stopped".into(), json!(false));
            }
            vm["runtime"] = Value::Object(rt);
            return json!({ "ok": true, "host": true, "action": "host-ready", "runtime": vm["runtime"] });
        }
        let is_codex = vm2_slot::kind::is_codex_vm(&js_init);
        let dataplane =
            vm2_slot::engine::resolve_kernel_dataplane(&js_init, &rjs).map(str::to_owned);
        let crag = dataplane.as_deref() == Some("crag");
        let preserve_crag = crag
            && (use_installed_crag
                || vm
                    .pointer("/kernel_installation/kernel")
                    .and_then(Value::as_str)
                    == Some("crag"));
        if preserve_crag {
            let installed = self.host.installed_crag_entry(vm);
            if installed["ok"] != true {
                return installed;
            }
            if !truthy(vm.get("node_id"))
                && vm2_slot::kind::is_custom_os_slot(
                    &js_init,
                    &vm2_slot::kind::ModeOpts::default(),
                    &self.env,
                )
            {
                let h = match self.resolve_host_facts().await {
                    Ok(h) => h,
                    Err(r) => return r,
                };
                let store_dir_str = if vm2_slot::kind::is_kvm_runtime(&from_serde(vm)) {
                    vm2_slot::spec::shared_store_base(&h, &self.env)
                } else {
                    vm2_slot::spec::shared_store_dir(&h, &self.env, &from_serde(vm))
                };
                let kernel = s(vm, "kernel");
                let auto_create =
                    !store_dir_str.is_empty() && vm2_slot::kind::is_crag_debian13_kernel(&kernel);
                let home_init = self.project_root.join("vms").join(&id).join("cli-home");
                let caps_init = self.active_crag_caps(&js_init, &rjs, &home_init);
                let mode_init = vm2_slot::kind::ModeOpts::default();
                let must_fail_closed = vm2_slot::spec::is_v4_custom_os_docker_slot(
                    &js_init,
                    &rjs,
                    caps_init.as_ref(),
                    &self.env,
                ) || (vm2_slot::kind::is_kvm_runtime(&js_init)
                    && vm2_slot::kind::is_custom_kvm_mode(&js_init, &mode_init, &self.env));
                let store_mount_check = self.ensure_shared_store_mounted(&h, &store_dir_str);
                if must_fail_closed {
                    if let Err(r) = store_mount_check {
                        return r;
                    }
                }
                let store_path = PathBuf::from(&store_dir_str);
                if store_mount_check.is_ok()
                    && !store_dir_str.is_empty()
                    && (std::fs::symlink_metadata(&store_path).is_ok() || auto_create)
                {
                    let installed_dir = home_init.join(".kin").join("crag-v2");
                    let current_store_dir = store_path
                        .exists()
                        .then(|| {
                            vm2_crag::shared_store::resolve_shared_store_crag_current_dir(
                                &store_path,
                            )
                        })
                        .flatten()
                        .filter(|p| p.join("manifest.json").is_file());
                    let mut sync_sources = Vec::new();
                    if use_installed_crag {
                        if installed_dir.exists() {
                            sync_sources.push(installed_dir);
                        }
                    } else {
                        if let Some(cur) = current_store_dir {
                            sync_sources.push(cur);
                        }
                        if installed_dir.exists()
                            && !sync_sources.iter().any(|p| p == &installed_dir)
                        {
                            sync_sources.push(installed_dir);
                        }
                    }
                    if sync_sources.is_empty() {
                        if must_fail_closed {
                            return fail(
                                "crag_v2_package_missing",
                                "Installed CRAG package is missing from slot and shared store",
                            );
                        }
                    } else {
                        let mut last_err: Option<(String, String)> = None;
                        for src_dir in &sync_sources {
                            match self.host.sync_shared_store(
                                vm,
                                &store_path,
                                Some(src_dir),
                                auto_create,
                                true,
                            ) {
                                Ok(()) => {
                                    last_err = None;
                                    break;
                                }
                                Err(err) => {
                                    last_err = Some(err);
                                }
                            }
                        }
                        if let Some((code, err)) = last_err {
                            if must_fail_closed {
                                return fail(&code, err);
                            }
                            tracing::warn!(
                                vm = %id,
                                code = %code,
                                error = %err,
                                "[boot] shared store sync failed on preserve_crag"
                            );
                        }
                    }
                }
            }
        }
        let licensed = self
            .host
            .check_license(vm, dataplane.as_deref().unwrap_or(""));
        if licensed["ok"] == false {
            return licensed;
        }
        if licensed.pointer("/license/scope").and_then(Value::as_str) == Some("kernel") {
            self.host.project_universal(vm);
        }
        let kvm = vm2_slot::kind::is_kvm_runtime(&from_serde(vm));
        if !kvm {
            if let Err(e) = vm2_slot::capacity::slot_docker_cpus(&from_serde(vm)) {
                return json!({ "ok": false, "status": 400, "code": "invalid_machine", "error": e.to_string() });
            }
        }
        let mut accel = String::new();
        if kvm {
            accel = vm
                .pointer("/runtime/accel")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if accel != "kvm" && accel != "tcg" {
                let p = self.host.kvm_probe(&routing).await;
                if p["ok"] != true {
                    return fail(
                        "kvm_unavailable",
                        p["error"].as_str().unwrap_or("本机不支持 KVM"),
                    );
                }
                accel = p["accel"].as_str().unwrap_or("").to_owned();
            }
        }
        let name = vm2_slot::naming::container_name(&id);
        let mut js = from_serde(vm);
        let prepared = vm2_slot::spec::prepare_for_start(&mut js, None);
        *vm = to_serde(&js);
        let mem = vm2_slot::capacity::slot_memory(&js, &rjs);
        let node = truthy(vm.get("node_id"));
        let pinned = if kvm && !node {
            vm2_slot::naming::pinned_kvm_image(&js)
        } else {
            None
        };
        let native_crag = vm2_slot::naming::native_arm_crag(&js, &rjs, &self.env);
        let image = if kvm {
            vm2_slot::spec::start_image(&js, &self.env).image
        } else {
            vm2_slot::naming::docker_slot_image(&js, &rjs, &self.env)
        };
        if native_crag && s(vm, "kernel") == "archlinux" {
            return fail(
                "slot_image_missing",
                "Arch Linux 缺少 ARM64 镜像，请选择 Debian 或 Ubuntu",
            );
        }
        let home = self.project_root.join("vms").join(&id).join("cli-home");
        let _ = std::fs::create_dir_all(&home);
        let (uid, gid) = owner_ids(vm, &self.env);
        if let Err(e) = self
            .host
            .claude_ownership(&home, uid.unwrap_or(0), gid.unwrap_or(0))
        {
            if !kvm {
                return refuse(e);
            }
        }
        if let Err(r) = ensure_outer_socks(&js) {
            return r;
        }
        let pool_config = self.egress.pool_config().await;
        let eg = self.egress.ensure_for_vm(vm, pool_config.as_ref()).await;
        if eg["ok"] != true {
            return eg;
        }
        let existing = match self.inspect(&name).await {
            Ok(e) => e,
            Err(r) => return r,
        };
        let guest_arch = if native_crag { "arm64" } else { "amd64" };
        if kvm {
            if let Some(ex) = &existing {
                let mut js = from_serde(vm);
                if vm2_slot::recreate::kvm_machine_backfill(&mut js, Some(&ex.inspected), None) {
                    *vm = to_serde(&js);
                    if let Some(machine) = js.get("machine").cloned() {
                        let _ = self.vm_store.patch(&id, |rec| {
                            let mut m = match rec.get("machine") {
                                Some(JsValue::Object(o)) => o.clone(),
                                _ => JsObject::new(),
                            };
                            if let JsValue::Object(add) = &machine {
                                m.assign(add);
                            }
                            vm2_slot::vm_file::Patch::Assign(JsObject::new().with("machine", m))
                        });
                    }
                }
            }
        }
        // Apply restart policy only when reusing the container so a failed image check leaves it intact.
        let js = from_serde(vm);
        let ensure_restart_policy = async |ex: &ContainerDetails| {
            let policy = vm2_slot::spec::slot_restart_policy(&js, &rjs);
            if ex.inspected.info.restart_policy.as_deref() != Some(policy) {
                let req = UpdateRequest {
                    restart_policy: Some(policy.to_owned()),
                    ..UpdateRequest::default()
                };
                self.engine.update(&name, &req).await?;
            }
            Ok::<_, DockerError>(())
        };
        let host = match self.resolve_host_facts().await {
            Ok(h) => h,
            Err(r) => return r,
        };
        let paths = vm2_slot::naming::slot_paths(&self.root(), &id, &js, &self.env);
        let target_id = match &existing {
            Some(ex) if !ex.inspected.info.running && pinned.is_none() => self
                .engine
                .image_id_for_platform(&image, Some(guest_arch))
                .await
                .ok()
                .flatten(),
            _ => None,
        };
        let pre_caps = self.active_crag_caps(&js, &rjs, &home);
        let ctx = vm2_slot::recreate::RecreateCtx {
            op: vm2_slot::recreate::RecreateOp::Start { explicit: recreate },
            vm: &js,
            routing: &rjs,
            env: &self.env,
            host: &host,
            kernel_socket_exists: Path::new(&paths.kernel_socket).exists(),
            license_scope_host: licensed.pointer("/license/scope").and_then(Value::as_str)
                == Some("host"),
            target_image_id: target_id.as_deref(),
            accel: (!accel.is_empty()).then_some(accel.as_str()),
            active_crag_caps: pre_caps.as_ref(),
            cid_claim: vm2_slot::recreate::CidClaim::default(),
        };
        let mut desired = vm2_slot::recreate::Desired::for_vm(&js, &self.env);
        desired.image.image.clone_from(&image);
        let report = match vm2_slot::recreate::evaluate(
            existing.as_ref().map(|e| &e.inspected),
            &desired,
            &ctx,
        ) {
            Ok(r) => r,
            Err(vm2_slot::recreate::RecreateError::CragHostMountInspectFailed) => {
                return fail(
                    "crag_host_mount_inspect_failed",
                    vm2_slot::recreate::RecreateError::CragHostMountInspectFailed.to_string(),
                );
            }
        };
        let replace = report.recreate()
            || (native_crag
                && existing
                    .as_ref()
                    .is_some_and(|ex| ex.inspected.info.image.as_deref() != Some(image.as_str())));
        let accel_extra = if kvm {
            json!({ "accel": accel })
        } else {
            json!({})
        };
        let path_extra = json!({
            "worker_socket": paths.worker_socket,
            "worker_run_dir": paths.run_dir,
            "worker_token_file": paths.token,
            "kernel_socket": paths.kernel_socket,
        });
        if let Some(ex) = &existing {
            if ex.inspected.info.running && !replace {
                if let Err(e) = ensure_restart_policy(ex).await {
                    return refuse(e.to_string());
                }
                self.runtime_patch(
                    vm,
                    Some(&ex.inspected.info),
                    &mem,
                    merge(path_extra, accel_extra),
                );
                return json!({ "ok": true, "action": "already-running", "runtime": vm["runtime"] });
            }
        }
        // Cold-boot overlay guard: an existing guest disk requires the catalog image's `base.id` to match `overlay.id`.
        let mut verified_base_image = None;
        if kvm
            && !node
            && existing.is_none()
            && pinned.is_none()
            && !vm2_slot::kind::is_custom_kvm_mode(
                &js,
                &vm2_slot::kind::ModeOpts::default(),
                &self.env,
            )
        {
            let kvm_dir = self.project_root.join("vms").join(&id).join("kvm");
            if kvm_dir.join("disk.qcow2").exists() {
                let image_id = match self
                    .engine
                    .image_id_for_platform(&image, Some(guest_arch))
                    .await
                {
                    Ok(Some(i)) => i,
                    Ok(None) => {
                        return fail(
                            "slot_image_missing",
                            format!("slot image {image} is not present on this host"),
                        );
                    }
                    Err(e) => return fail("docker_unavailable", e.message),
                };
                let base = match image_base_id(&self.engine, &image_id).await {
                    Ok(b) => b,
                    Err(e) => return fail("docker_unavailable", e.to_string()),
                };
                let overlay_id = std::fs::read_to_string(kvm_dir.join("overlay.id")).ok();
                let overlay_size = std::fs::read_to_string(kvm_dir.join("overlay.size")).ok();
                let state = vm2_slot::recreate::OverlayState {
                    disk_exists: true,
                    overlay_id: overlay_id.as_deref(),
                    overlay_size: overlay_size.as_deref(),
                    image_base_id: base.as_deref(),
                };
                if let Err(e) = vm2_slot::recreate::overlay_guard(&state, false) {
                    return fail("kvm_disk_rebuild_refused", e.to_string());
                }
                verified_base_image = Some(image_id);
            }
        }
        if !node {
            let pre_mode = vm2_slot::kind::ModeOpts::default();
            let pre_v4_custom_docker = vm2_slot::spec::is_v4_custom_os_docker_slot(
                &js,
                &rjs,
                pre_caps.as_ref(),
                &self.env,
            );
            // Inspect incoming package manifest before `layout()` writes V4 caps into ephemeral overlayfs.
            let pkg_v4_custom_docker =
                if !pre_v4_custom_docker && !is_codex && !preserve_crag && crag && !kvm {
                    let mut probe = js.as_object().cloned().unwrap_or_default();
                    probe.set("id", "");
                    let pkg_caps = vm2_slot::kernel_config::active_crag_manifest_for_slot(
                        &self.root(),
                        &JsValue::Object(probe),
                        "",
                        &self.env,
                        self.host.process_arch(),
                    )
                    .and_then(|m| m.get("capabilities").filter(|c| c.truthy()).cloned());
                    pkg_caps.as_ref().is_some_and(|c| {
                        vm2_slot::spec::is_v4_custom_os_docker_slot(&js, &rjs, Some(c), &self.env)
                    })
                } else {
                    false
                };
            let pre_custom_kvm =
                kvm && vm2_slot::kind::is_custom_kvm_mode(&js, &pre_mode, &self.env);
            if pre_v4_custom_docker || pkg_v4_custom_docker || pre_custom_kvm {
                let store_dir = vm2_slot::spec::shared_store_base(&host, &self.env);
                if let Err(r) = self.ensure_shared_store_mounted(&host, &store_dir) {
                    return r;
                }
            }
        }
        if !is_codex && !preserve_crag {
            let dp = dataplane.clone().unwrap_or_else(|| "wrap".into());
            let laid = self.host.layout(vm, &dp, uid, gid);
            if (crag || kvm) && laid["ok"] == false {
                return laid;
            }
        }
        let wrap_kernel = home.join(".kin").join("kin-kernel");
        let kernel_bin = self.env.trimmed("KIN_KERNEL_BIN");
        let mount_kernel = !is_codex && !kernel_bin.is_empty() && Path::new(&kernel_bin).exists();
        if !is_codex && !wrap_kernel.exists() && !mount_kernel {
            return refuse("kin-kernel missing; wrap CLI sample not materialized");
        }
        // Re-check store mount and recreate after `layout()` in case V3 caps upgraded to V4.
        let mut replace = replace;
        if !node {
            let post_caps = self.active_crag_caps(&js, &rjs, &home);
            let post_mode = vm2_slot::kind::ModeOpts::default();
            let post_v4_custom_docker = vm2_slot::spec::is_v4_custom_os_docker_slot(
                &js,
                &rjs,
                post_caps.as_ref(),
                &self.env,
            );
            let post_custom_kvm =
                kvm && vm2_slot::kind::is_custom_kvm_mode(&js, &post_mode, &self.env);
            if post_v4_custom_docker || post_custom_kvm {
                let store_dir = vm2_slot::spec::shared_store_base(&host, &self.env);
                if let Err(r) = self.ensure_shared_store_mounted(&host, &store_dir) {
                    return r;
                }
            }
            if !replace && existing.is_some() && post_caps != pre_caps {
                let post_ctx = vm2_slot::recreate::RecreateCtx {
                    op: vm2_slot::recreate::RecreateOp::Start { explicit: recreate },
                    vm: &js,
                    routing: &rjs,
                    env: &self.env,
                    host: &host,
                    kernel_socket_exists: Path::new(&paths.kernel_socket).exists(),
                    license_scope_host: licensed.pointer("/license/scope").and_then(Value::as_str)
                        == Some("host"),
                    target_image_id: target_id.as_deref(),
                    accel: (!accel.is_empty()).then_some(accel.as_str()),
                    active_crag_caps: post_caps.as_ref(),
                    cid_claim: vm2_slot::recreate::CidClaim::default(),
                };
                match vm2_slot::recreate::evaluate(
                    existing.as_ref().map(|e| &e.inspected),
                    &desired,
                    &post_ctx,
                ) {
                    Ok(r) if r.recreate() => replace = true,
                    Ok(_) => {}
                    Err(vm2_slot::recreate::RecreateError::CragHostMountInspectFailed) => {
                        return fail(
                            "crag_host_mount_inspect_failed",
                            vm2_slot::recreate::RecreateError::CragHostMountInspectFailed
                                .to_string(),
                        );
                    }
                }
            }
        }
        if let (Some(u), Some(g)) = (uid, gid) {
            let _ = std::os::unix::fs::chown(&home, Some(u), Some(g));
        }
        if vm2_slot::identity::computer::slot_computer_os(&js, None) != "macos" {
            vm2_slot::identity::computer::scrub_retired_persona_files(
                &self
                    .project_root
                    .join("vms")
                    .join(&id)
                    .join("kvm")
                    .join("fingerprint"),
            );
        }
        let ipv6 = crate::cp_wire::egress::ipv6_enabled(pool_config.as_ref());
        if let Some(ex) = existing.as_ref().filter(|_| !replace) {
            let worker = match self.worker_files(
                vm,
                &routing,
                kvm.then_some(accel.as_str()),
                None,
                host.vhost_vsock_usable,
                ipv6,
            ) {
                Ok(w) => w,
                Err(r) => return r,
            };
            if let Err(e) = ensure_restart_policy(ex).await {
                return refuse(e.to_string());
            }
            if let Err(e) = self.start_container(&name, &id, kvm && !node).await {
                return refuse(e);
            }
            let info = self
                .inspect(&name)
                .await
                .ok()
                .flatten()
                .map(|d| d.inspected.info);
            if let Err(r) = self.kvm_bind_chown(&name, vm).await {
                return r;
            }
            self.runtime_patch(vm, info.as_ref(), &mem, worker);
            return json!({ "ok": true, "action": "started", "runtime": vm["runtime"] });
        }
        let mut rec = obj(vm);
        let (computer, _machine_id) = match self.identity.prepare_start(&mut rec) {
            Ok(c) => c,
            Err(e) => {
                let msg = if e.message.is_empty() {
                    "computer identity failed".to_owned()
                } else {
                    e.message
                };
                return refuse(msg);
            }
        };
        *vm = val(&rec);
        let js = from_serde(vm);
        if !kvm && computer.mac.is_empty() {
            return refuse("computer MAC missing");
        }
        // Write kernel.json AFTER `prepare_start` so any legacy auto-rebuild or SSOT merge
        // into `vm.machine_profile` / `vm.fingerprint` is reflected on the very first boot.
        let worker = match self.worker_files(
            vm,
            &routing,
            kvm.then_some(accel.as_str()),
            None,
            host.vhost_vsock_usable,
            ipv6,
        ) {
            Ok(w) => w,
            Err(r) => return r,
        };
        let mut choice = match vm2_slot::runner_image::resolve_runner_image(
            self.engine.as_ref(),
            &js,
            &self.env,
            existing.as_ref().map(|ex| &ex.inspected.info),
            None,
        )
        .await
        {
            Ok(c) => c,
            Err(vm2_slot::runner_image::RunnerImageError::PinnedImageMissing { .. }) => {
                return fail("kvm_pinned_image_missing", "槽位锁定的基础镜像不存在");
            }
            Err(e) => return fail("kvm_runner_image_refused", e.to_string()),
        };
        if native_crag {
            choice.image.clone_from(&image);
        }
        // Validate replacement image (including inherited/pinned KVM IDs) before removing the running container.
        let inspect_image = || {
            self.engine
                .image_id_for_platform(&choice.image, Some(guest_arch))
        };
        let mut local = inspect_image().await;
        if matches!(local, Ok(None))
            && !kvm
            && !node
            && choice.source == vm2_slot::spec::ImageSource::Catalog
            && !vm2_slot::naming::is_sha256_image_id(&choice.image)
        {
            let platform = format!("linux/{guest_arch}");
            if let Err(e) = self
                .engine
                .pull_image_for_platform(&choice.image, Some(&platform))
                .await
            {
                let arch = guest_arch.to_ascii_uppercase();
                return fail(
                    "slot_image_missing",
                    format!("无法拉取 Linux {arch} 镜像 {}: {}", choice.image, e.message),
                );
            }
            local = inspect_image().await;
        }
        match local {
            Ok(Some(now)) if verified_base_image.as_ref().is_some_and(|v| *v != now) => {
                return fail(
                    "kvm_disk_rebuild_refused",
                    "refusing to start the KVM runner: the catalog image changed while its base.id was checked",
                );
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                return fail(
                    "slot_image_missing",
                    format!(
                        "slot image {} is not available for linux/{guest_arch}",
                        choice.image
                    ),
                );
            }
            Err(e) => return fail("docker_unavailable", e.message),
        }
        if let Some(ex) = existing {
            if let Err(e) = self.engine.remove(&ex.id, true).await {
                return fail("slot_container_remove_failed", e.to_string());
            }
        }
        let _ = std::fs::remove_file(&paths.worker_socket);
        let _ = std::fs::remove_file(&paths.kernel_socket);
        if kvm {
            let kvm_dir = self.project_root.join("vms").join(&id).join("kvm");
            let _ = std::fs::DirBuilder::new()
                .recursive(true)
                .mode_compat(0o700)
                .create(&kvm_dir);
            if let (Some(u), Some(g)) = (uid, gid) {
                let _ = std::os::unix::fs::chown(&kvm_dir, Some(u), Some(g));
            }
        }
        let helper = self.project_root.join("bin").join("kin-oauth-auth");
        let exists = |p: &Path| p.exists().then(|| p.to_string_lossy().into_owned());
        let staged = (mount_kernel.then(|| kernel_bin.clone()), exists(&helper));
        if staged.0.is_some() || staged.1.is_some() {
            if let Err(e) = vm2_slot::guest_bin::ensure_slot_guest_bin_dir(
                &self.root(),
                staged.0.as_deref(),
                staged.1.as_deref(),
            ) {
                return refuse(e.to_string());
            }
        }
        let etc_dir = Path::new(&computer.dir).join("system").join("etc");
        let regular_etc_targets = if kvm {
            false
        } else {
            image_label(&self.engine, &choice.image, REGULAR_ETC_TARGETS_LABEL)
                .await
                .is_some_and(|v| v == "1")
        };
        let active_crag_caps = self.active_crag_caps(&js, &rjs, &home);
        let mode = vm2_slot::kind::ModeOpts::default();
        let custom_os = vm2_slot::kind::is_custom_os_slot(&js, &mode, &self.env);
        let custom_kvm = kvm && vm2_slot::kind::is_custom_kvm_mode(&js, &mode, &self.env);
        let v4_custom_docker = vm2_slot::spec::is_v4_custom_os_docker_slot(
            &js,
            &rjs,
            active_crag_caps.as_ref(),
            &self.env,
        );
        let mut custom = vm2_slot::spec::CustomFacts::default();
        if !node && (custom_os || custom_kvm) {
            let store_dir = if kvm {
                vm2_slot::spec::shared_store_base(&host, &self.env)
            } else {
                vm2_slot::spec::shared_store_dir(&host, &self.env, &js)
            };
            let store_mount_check = self.ensure_shared_store_mounted(&host, &store_dir);
            if v4_custom_docker || custom_kvm {
                if let Err(r) = store_mount_check {
                    return r;
                }
            }
            let kernel = s(vm, "kernel");
            let auto_create =
                !store_dir.is_empty() && vm2_slot::kind::is_crag_debian13_kernel(&kernel);
            if store_mount_check.is_ok()
                && !store_dir.is_empty()
                && (std::fs::symlink_metadata(&store_dir).is_ok() || auto_create)
            {
                if !preserve_crag && !is_codex && (crag || custom_kvm) {
                    if let Err((code, err)) = self.host.sync_shared_store(
                        vm,
                        Path::new(&store_dir),
                        None,
                        auto_create,
                        false,
                    ) {
                        if v4_custom_docker || custom_kvm {
                            return fail(&code, err);
                        }
                        tracing::warn!(
                            vm = %id,
                            code = %code,
                            error = %err,
                            "[boot] shared store sync failed before container create"
                        );
                    }
                }
                custom.store_dir = Path::new(&store_dir).is_dir();
            }
            custom.managed_settings = Path::new(&computer.dir)
                .join("system")
                .join("etc")
                .join("claude-code")
                .join("managed-settings.d")
                .is_dir();
            if custom_kvm {
                let assets_dir = vm2_slot::spec::crag_debian13_os_dir(&host, &self.env);
                if let Ok(rd) = std::fs::read_dir(&assets_dir) {
                    custom.os_assets = rd
                        .flatten()
                        .filter_map(|e| {
                            e.file_type()
                                .ok()
                                .filter(|t| t.is_file() || t.is_symlink())
                                .map(|_| e.file_name().to_string_lossy().into_owned())
                        })
                        .collect();
                }
                custom.os_assets.sort();
                let kvm_dir = self.project_root.join("vms").join(&id).join("kvm");
                custom.agent_token = match vm2_slot::slot_agent::ensure_slot_agent_token(&kvm_dir) {
                    Ok(tok) => tok,
                    Err(e) => return fail("agent_token_error", e.to_string()),
                };
                custom.vsock_cid = match allocate_custom_vsock_cid(&self.root(), &id, &host, &accel)
                {
                    Ok(cid) => cid,
                    Err((code, msg)) => return fail(&code, msg),
                };
            }
        }
        let slot = vm2_slot::spec::SlotFacts {
            computer_mac: computer.mac.clone(),
            computer_hostname: computer.hostname.clone(),
            wrap_kernel: wrap_kernel.exists(),
            regular_etc_targets,
            etc_regular_files: ETC_TARGETS
                .iter()
                .filter(|f| {
                    std::fs::symlink_metadata(etc_dir.join(f))
                        .is_ok_and(|m| m.file_type().is_file())
                })
                .map(|f| (*f).to_owned())
                .collect(),
            active_crag_caps,
            smbios_args: std::fs::read_to_string(
                self.project_root
                    .join("vms")
                    .join(&id)
                    .join("kvm/fingerprint/qemu-smbios.args"),
            )
            .ok(),
            fallback_uuid: vm2_slot::lifecycle::power::uuid_v4(),
            accel: accel.clone(),
            custom,
            physical_persona: if !kvm && !node && host.linux {
                let fp_dir = Path::new(&computer.dir);
                let (proc_cpuinfo, proc_meminfo) =
                    vm2_slot::spec::ensure_persona_proc_files(fp_dir);
                let is_reg =
                    |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file());
                vm2_slot::spec::PhysicalPersonaFacts {
                    sys_dmi_id: fp_dir.join("system").join("dmi").join("id").is_dir(),
                    usr_lib_os_release: is_reg(&etc_dir.join("os-release")),
                    etc_debian_version: is_reg(&etc_dir.join("debian_version")),
                    etc_timezone: is_reg(&etc_dir.join("timezone")),
                    proc_cpuinfo,
                    proc_meminfo,
                    usr_sbin_ioreg: is_reg(&fp_dir.join("persona/usr/local/bin/ioreg")),
                    host_alias: !computer.hostname.trim().is_empty(),
                }
            } else {
                vm2_slot::spec::PhysicalPersonaFacts::default()
            },
        };
        // Pre-create `runtime-etc/{passwd,group}` as regular files before `docker run`;
        // otherwise Docker creates directories and runc fails to bind-mount onto `/etc/{passwd,group}`.
        if !kvm
            && !node
            && vm2_slot::kind::slot_user(&js, &vm2_slot::kind::ModeOpts::default(), &self.env)
                != vm2_slot::kind::DEFAULT_SLOT_USER
        {
            let owner = vm2_slot::owner::slot_runtime_owner(&js, &self.env);
            if let Err(e) = vm2_slot::identity::projection::ensure_docker_slot_passwd_files(
                &self.root(),
                &js,
                &JsValue::from(owner.uid),
                &JsValue::from(owner.gid),
                "",
                "",
                &self.env,
            ) {
                return refuse(e);
            }
        }
        let spec = match vm2_slot::spec::build_spec(&vm2_slot::spec::SpecInput {
            vm: &js,
            routing: &rjs,
            env: &self.env,
            host: &host,
            slot: &slot,
            zone: &prepared.zone,
            image: choice,
        }) {
            Ok(s) => s,
            Err(e) => return refuse(e.to_string()),
        };
        let cid = match self.engine.create(&spec).await {
            Ok(id) => id,
            Err(e) => return refuse(e.to_string()),
        };
        if let Err(e) = self.start_container(&cid, &id, kvm && !node).await {
            return refuse(e);
        }
        let info = self
            .inspect(&name)
            .await
            .ok()
            .flatten()
            .map(|d| d.inspected.info);
        if let Err(r) = self.kvm_bind_chown(&name, vm).await {
            return r;
        }
        self.runtime_patch(
            vm,
            info.as_ref(),
            &mem,
            merge(merge(json!({ "container_id": cid }), accel_extra), worker),
        );
        json!({ "ok": true, "action": "created", "runtime": vm["runtime"] })
    }

    pub async fn reload(&self, vm: &mut Value) -> Value {
        let js_init = from_serde(vm);
        if vm2_slot::kind::uses_host_codex_runtime(&js_init, &self.env) {
            return json!({ "ok": true, "host": true, "action": "reloaded", "runtime": vm["runtime"], "restart_kernel": true });
        }
        let id = s(vm, "id");
        let name = vm2_slot::naming::container_name(&id);
        let existing = match self.inspect(&name).await {
            Ok(e) => e,
            Err(r) => return r,
        };
        let Some(ex) = existing.filter(|e| e.inspected.info.running) else {
            return self.start(vm, false).await;
        };
        let routing = self.host.routing();
        let rjs = from_serde(&routing);
        let js = from_serde(vm);
        let host = match self.resolve_host_facts().await {
            Ok(h) => h,
            Err(r) => return r,
        };
        let paths = vm2_slot::naming::slot_paths(&self.root(), &id, &js, &self.env);
        let home = self.project_root.join("vms").join(&id).join("cli-home");
        let pre_caps = self.active_crag_caps(&js, &rjs, &home);
        let ctx = vm2_slot::recreate::RecreateCtx {
            op: vm2_slot::recreate::RecreateOp::Reload,
            vm: &js,
            routing: &rjs,
            env: &self.env,
            host: &host,
            kernel_socket_exists: Path::new(&paths.kernel_socket).exists(),
            license_scope_host: false,
            target_image_id: None,
            accel: None,
            active_crag_caps: pre_caps.as_ref(),
            cid_claim: vm2_slot::recreate::CidClaim::default(),
        };
        let desired = vm2_slot::recreate::Desired::for_vm(&js, &self.env);
        match vm2_slot::recreate::evaluate(Some(&ex.inspected), &desired, &ctx) {
            Ok(r) if r.recreate() => {
                let mut out = self.start(vm, true).await;
                if out["ok"] == true {
                    out["action"] = json!("reloaded");
                }
                return out;
            }
            Ok(_) => {}
            Err(e) => return fail("slot_recreate_refused", e.to_string()),
        }
        let pool_config = self.egress.pool_config().await;
        let eg = self.egress.check_for_vm(vm, pool_config.as_ref()).await;
        if eg.get("ok") != Some(&Value::Bool(true)) {
            return eg;
        }
        let worker = match self.worker_files(
            vm,
            &routing,
            None,
            ex.inspected.info.network_mode.clone(),
            host.vhost_vsock_usable,
            crate::cp_wire::egress::ipv6_enabled(pool_config.as_ref()),
        ) {
            Ok(w) => w,
            Err(r) => return r,
        };
        let mem = vm2_slot::capacity::slot_memory(&js, &rjs);
        self.runtime_patch(vm, Some(&ex.inspected.info), &mem, worker);
        json!({ "ok": true, "action": "reloaded", "runtime": vm["runtime"], "restart_kernel": true })
    }
}

trait ModeCompat {
    fn mode_compat(&mut self, mode: u32) -> &mut Self;
}
impl ModeCompat for std::fs::DirBuilder {
    fn mode_compat(&mut self, mode: u32) -> &mut Self {
        use std::os::unix::fs::DirBuilderExt as _;
        self.mode(mode)
    }
}

fn allocate_custom_vsock_cid(
    root_str: &str,
    id: &str,
    host: &HostFacts,
    accel: &str,
) -> Result<Option<u32>, (String, String)> {
    if accel != "kvm" || !host.vhost_vsock_usable {
        return Ok(None);
    }
    let lease_file = vm2_slot::vsock_cid::default_vsock_lease_file(Path::new(root_str));
    let leases = vm2_slot::vsock_cid::CidLeases::new(
        lease_file,
        &vm2_slot::util::SystemClock,
        &vm2_slot::vsock_cid::default_is_pid_alive,
    );
    let outcome = leases
        .allocate(id, None)
        .map_err(|e| ("vsock_cid_error".to_owned(), e.to_string()))?;
    if !outcome.ok() {
        let code = outcome.code().unwrap_or("vsock_cid_error").to_owned();
        let err = outcome
            .0
            .get("error")
            .map(JsValue::to_js_string)
            .unwrap_or_else(|| "failed to allocate vsock CID".to_owned());
        return Err((code, err));
    }
    Ok(outcome
        .cid()
        .and_then(|c| u32::try_from(c).ok())
        .filter(|c| *c >= 1000))
}

#[cfg(test)]
mod tests;
