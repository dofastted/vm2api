//! vm2-slot's [`CreateEnv`] host half (`POST /vms/create` host checks) and the local KVM probe
//! (`src/lib/vm/kvm-host.mjs` `probeLocalKvm`, 60 s cache per `allow_tcg`).
//!
//! Wrap it in vm2-slot's `IdentityCreateEnv { identity, host: Arc::new(HostCreateEnv { .. }) }`:
//! the computer pack and machine draws come from S2b's `SlotIdentity`, the host checks from here.

use crate::BoxFut;
use crate::host::SlotDocker;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use vm2_slot::jscompat_local::json::JsObject;
use vm2_slot::lifecycle::create::CreateEnv;
use vm2_slot::machine_spec::MachineRandom;

/// `{ ok, accel, error }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KvmProbe {
    pub ok: bool,
    pub accel: Option<&'static str>,
    pub error: Option<String>,
}

impl KvmProbe {
    fn ready(accel: &'static str) -> Self {
        Self {
            ok: true,
            accel: Some(accel),
            error: None,
        }
    }
    fn unavailable(e: impl Into<String>) -> Self {
        Self {
            ok: false,
            accel: None,
            error: Some(e.into()),
        }
    }
    pub fn to_json(&self) -> Value {
        json!({ "ok": self.ok, "accel": self.accel, "error": self.error })
    }
}

/// The host facts the probe reads (production: [`SystemKvmHost`]).
pub trait KvmHost: Send + Sync {
    /// `fs.existsSync('/.dockerenv')`.
    fn in_container(&self) -> bool;
    /// `fs.accessSync('/dev/kvm', R_OK | W_OK)`.
    fn kvm_device_rw(&self) -> bool;
    /// `fs.existsSync(DOCKER_SOCK)`.
    fn docker_socket(&self) -> bool;
    /// Candidate names of this control plane's own container (`VM2API_CONTAINER_NAME`,
    /// `os.hostname()`, `vm2api`).
    fn self_names(&self) -> Vec<String>;
    fn now_ms(&self) -> i64;
}

pub struct SystemKvmHost {
    pub container_name: Option<String>,
    pub docker_socket: PathBuf,
}

impl KvmHost for SystemKvmHost {
    fn in_container(&self) -> bool {
        std::path::Path::new(concat!("/", ".dockerenv")).exists()
    }
    fn kvm_device_rw(&self) -> bool {
        let p = std::ffi::CString::new(concat!("/dev", "/kvm")).unwrap();
        // SAFETY: NUL-terminated path, no other preconditions.
        unsafe { libc::access(p.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
    }
    fn docker_socket(&self) -> bool {
        self.docker_socket.exists()
    }
    fn self_names(&self) -> Vec<String> {
        let mut v = Vec::new();
        if let Some(n) = self.container_name.as_ref().map(|s| s.trim().to_owned()) {
            if !n.is_empty() {
                v.push(n);
            }
        }
        v.push(vm2_cluster::local_status::system_hostname());
        v.push("vm2api".into());
        v
    }
    fn now_ms(&self) -> i64 {
        use vm2_slot::util::Clock;
        vm2_slot::util::SystemClock.now_ms()
    }
}

const CACHE_MS: i64 = 60_000;

/// `probeLocalKvm({ routing })` with Node's 60 s cache per `allow_tcg`.
pub struct LocalKvmProbe {
    pub host: Arc<dyn KvmHost>,
    pub docker: SlotDocker,
    /// `kin-kvm-probe-<pid>-<8 hex>` (tests pin it).
    pub probe_name: Arc<dyn Fn() -> String + Send + Sync>,
    cache: Mutex<HashMap<bool, (i64, KvmProbe)>>,
}

impl LocalKvmProbe {
    pub fn new(host: Arc<dyn KvmHost>, docker: SlotDocker) -> Self {
        Self {
            host,
            docker,
            probe_name: Arc::new(|| {
                format!(
                    "kin-kvm-probe-{}-{}",
                    std::process::id(),
                    hex::encode(rand_bytes4())
                )
            }),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// `allowTcgOf(routing)` = `normalizeVmConfig(routing.vm).allow_tcg === true`.
    pub fn allow_tcg(routing: &Value) -> bool {
        // `typeof src.allow_tcg === 'boolean' ? src.allow_tcg : false` (machine-spec.mjs:238).
        routing
            .get("vm")
            .and_then(|v| v.get("allow_tcg"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub async fn probe(&self, routing: &Value, force: bool) -> KvmProbe {
        let allow = Self::allow_tcg(routing);
        let at = self.host.now_ms();
        if !force {
            if let Some((t, v)) = self.cache.lock().get(&allow) {
                if at - t < CACHE_MS {
                    return v.clone();
                }
            }
        }
        let v = self.run(allow).await;
        self.cache.lock().insert(allow, (at, v.clone()));
        v
    }

    async fn run(&self, allow_tcg: bool) -> KvmProbe {
        let tcg = || {
            if allow_tcg {
                KvmProbe::ready("tcg")
            } else {
                KvmProbe::unavailable("本机没有可用的 /dev/kvm")
            }
        };
        if !self.host.in_container() {
            return if self.host.kvm_device_rw() {
                KvmProbe::ready("kvm")
            } else {
                tcg()
            };
        }
        if !self.host.docker_socket() {
            return if allow_tcg {
                KvmProbe::ready("tcg")
            } else {
                KvmProbe::unavailable("控制面容器无法访问 Docker，无法探测 /dev/kvm")
            };
        }
        let image = match self.self_image().await {
            Err(m) => {
                return if allow_tcg {
                    KvmProbe::ready("tcg")
                } else {
                    KvmProbe::unavailable(format!("无法读取控制面镜像：{m}"))
                };
            }
            Ok(None) => {
                return if allow_tcg {
                    KvmProbe::ready("tcg")
                } else {
                    KvmProbe::unavailable("无法确定控制面镜像，无法探测 /dev/kvm")
                };
            }
            Ok(Some(i)) => i,
        };
        match self.device_container(&image).await {
            Ok(true) => KvmProbe::ready("kvm"),
            Ok(false) => tcg(),
            Err(m) => {
                if allow_tcg {
                    KvmProbe::ready("tcg")
                } else {
                    KvmProbe::unavailable(m)
                }
            }
        }
    }

    /// `selfImage(docker)`: `Config.Image || Image` of the first own-name container found.
    async fn self_image(&self) -> Result<Option<String>, String> {
        let mut seen = std::collections::HashSet::new();
        for name in self.host.self_names() {
            if name.is_empty() || !seen.insert(name.clone()) {
                continue;
            }
            let doc = self
                .docker
                .inspect_container(&name)
                .await
                .map_err(|e| e.message)?;
            if let Some(d) = doc {
                let img = d
                    .get("Config")
                    .and_then(|c| c.get("Image"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| d.get("Image").and_then(Value::as_str))
                    .filter(|s| !s.is_empty());
                if let Some(i) = img {
                    return Ok(Some(i.to_owned()));
                }
            }
        }
        Ok(None)
    }

    /// `probeKvmViaDeviceContainer`: a throwaway `/bin/true` container with `/dev/kvm` mapped;
    /// removed in every case (its name is unique to this probe).
    async fn device_container(&self, image: &str) -> Result<bool, String> {
        let name = (self.probe_name)();
        let body = json!({
            "Image": image, "Entrypoint": ["/bin/true"], "Cmd": [], "NetworkDisabled": true,
            "HostConfig": { "AutoRemove": false, "Privileged": false,
                "Devices": [{ "PathOnHost": concat!("/dev", "/kvm"), "PathInContainer": concat!("/dev", "/kvm"), "CgroupPermissions": "rwm" }] },
        });
        let id = self
            .docker
            .create_container(&name, &body)
            .await
            .map_err(|e| e.message)?;
        let run = async {
            self.docker
                .container_action(&id, "start", None)
                .await
                .map_err(|e| e.message)?;
            self.docker
                .wait_container(&id, Duration::from_secs(20))
                .await
                .map_err(|e| e.message)
        };
        let out = run.await;
        let _ = self.docker.remove_container(&id).await;
        out.map(|code| code == 0)
    }
}

fn rand_bytes4() -> [u8; 4] {
    let mut b = [0u8; 4];
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0)
        ^ std::process::id().rotate_left(16);
    b.copy_from_slice(&n.to_le_bytes());
    b
}

/// `slotRegistry.ensureSlot(id, provider, displayName, createdAt)` → `(slot_code, slot_seq)`.
pub type EnsureSlotFn =
    Arc<dyn Fn(&str, &str, Option<&str>, &str) -> Option<(String, f64)> + Send + Sync>;
/// `slotRegistry.syncSlotMetadata({ rawId, provider, displayName })`.
pub type SyncSlotDisplayNameFn = Arc<dyn Fn(&str, &str, &str) + Send + Sync>;
/// A pool row by id (snapshot view).
pub type ProxyRowFn = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;

/// The create route's host checks.
pub struct HostCreateEnv {
    pub kvm: Arc<LocalKvmProbe>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    /// `process.platform === 'linux' && cragTargetArch(project) === 'amd64'`.
    pub crag_supported: bool,
    pub wrap: vm2_kernelops::wrap::WrapFiles,
    pub package: Arc<vm2_crag::package::FsPackageTrust>,
    /// `slotRegistry.ensureSlot(...)` → `(slot_code, slot_seq)` (vm2-store slot identities).
    pub ensure_slot: EnsureSlotFn,
    /// Optional `slotRegistry.syncSlotMetadata` callback when default slot name adopts `slot_code`.
    pub sync_slot_name: Option<SyncSlotDisplayNameFn>,
    /// Pool row of a picked exit (`proxyPool.snapshot().proxies` view with
    /// `bound_claude_count` / `bound_vm_ids` / `bind_limit` / `blocked_reason`).
    pub proxy_row: ProxyRowFn,
    pub random: Arc<dyn MachineRandom + Send + Sync>,
}

/// `resolveProxyGeoAndIp(proxyPool, proxyId, fallbackProxy)` (identity/unified-identity.mjs:996)
/// over the pool row (`row`) and the record's `proxy` (`fallback`) → `(proxyGeo, ip)`.
pub fn resolve_proxy_geo_and_ip(
    row: Option<&Value>,
    fallback: Option<&Value>,
) -> (Option<Value>, Option<String>) {
    let truthy = |v: Option<&Value>| v.is_some_and(vm2_gemini_admin::jsv::truthy);
    let src = row.or(fallback.filter(|f| f.is_object()));
    let flat = src.filter(|s| {
        [
            "geo_country_code",
            "geo_country",
            "geo_timezone",
            "geo_city",
            "geo_ip",
        ]
        .iter()
        .any(|k| truthy(s.get(*k)))
    });
    let flat_geo = flat.map(|s| {
        let g = |k: &str| {
            s.get(k)
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null)
        };
        serde_json::json!({
            "ip": g("geo_ip"),
            "country": g("geo_country"),
            "iso3166": g("geo_country_code"),
            "country_code": g("geo_country_code"),
            "region": g("geo_region"),
            "city": g("geo_city"),
            "timezone": g("geo_timezone"),
        })
    });
    let nested = |v: Option<&Value>| {
        v.and_then(|p| p.get("geo"))
            .filter(|g| g.is_object())
            .cloned()
    };
    let proxy_geo = nested(row).or_else(|| nested(fallback)).or(flat_geo);
    let raw_host = row
        .and_then(|r| r.get("host"))
        .filter(|v| truthy(Some(v)))
        .or_else(|| fallback.and_then(|f| f.get("host")))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let host_ip = (!raw_host.is_empty()
        && raw_host
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        && (raw_host.contains('.') || raw_host.contains(':')))
    .then(|| raw_host.to_owned());
    let pick = |v: Option<&Value>, k: &str| -> Option<String> {
        v.and_then(|o| o.get(k))
            .filter(|x| truthy(Some(x)))
            .map(|x| match x {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
    };
    let ip = pick(proxy_geo.as_ref(), "ip")
        .or_else(|| pick(row, "geo_ip"))
        .or_else(|| pick(row, "exit_ip"))
        .or_else(|| pick(row, "ip"))
        .or_else(|| pick(fallback, "geo_ip"))
        .or_else(|| pick(fallback, "exit_ip"))
        .or_else(|| pick(fallback, "ip"))
        .or(host_ip)
        .map(|s| s.trim().to_owned());
    (proxy_geo, ip)
}

/// `canBindProxyToVm(proxy, { owner_user_id }, { role })` (admin/resource-owner.mjs:199).
pub fn can_bind_proxy_to_vm(proxy_owner: Option<&str>, vm_owner: Option<&str>, role: &str) -> bool {
    let p = proxy_owner.map(str::trim).filter(|s| !s.is_empty());
    let v = vm_owner.map(str::trim).filter(|s| !s.is_empty());
    if role.trim().eq_ignore_ascii_case("user") {
        return matches!((p, v), (Some(a), Some(b)) if a == b);
    }
    !(p.is_some() && v.is_none())
}

impl CreateEnv for HostCreateEnv {
    fn probe_kvm<'a>(&'a self) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let r = self.kvm.probe(&(self.routing)(), false).await;
            if r.ok {
                Ok(())
            } else {
                Err(r.error.unwrap_or_default())
            }
        })
    }

    fn local_crag_supported(&self) -> bool {
        self.crag_supported
    }

    /// `preflightFreshClaudeKernels(projectRoot, vm)` (vm-recreate.mjs:121).
    fn preflight_kernels(&self, vm: &JsObject) -> Result<(), String> {
        let dir = self
            .wrap
            .template_dir()
            .map_err(|_| "kernel_package_missing".to_owned())?;
        let kernel = self
            .wrap
            .describe_kernel_payload(&dir)
            .map_err(|_| "kernel_package_missing".to_owned())?;
        let cli = self.wrap.cli_payload_path("cli-node", &dir);
        if kernel["path"].as_str().unwrap_or("").is_empty() || !cli.is_file() {
            return Err("kernel_package_missing".into());
        }
        let v = vm2_slot::json_bridge::to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(
            vm.clone(),
        ));
        if crate::host::node_id(&v).is_some() {
            return Ok(());
        }
        let arch = self.package.env().slot_arch(&v);
        let Some(root) = self
            .package
            .env()
            .package_root(&arch)
            .map_err(|_| "crag_v2_package_missing".to_owned())?
        else {
            return Err("crag_v2_package_missing".into());
        };
        vm2_crag::package::verify_crag_v2_tree(
            &root,
            &vm2_crag::package::VerifyOpts::new(&arch),
            self.package.digests(),
        )
        .map(|_| ())
        .map_err(|e| e.code)
    }

    fn computer_pack(
        &self,
        _probe: &JsObject,
        _live: &[JsObject],
    ) -> Result<JsObject, (String, String)> {
        // Supplied by vm2-slot's IdentityCreateEnv (S2b SlotIdentity); never reached through it.
        Err((
            "computer_service_missing".into(),
            "wrap HostCreateEnv in vm2_slot::identity::source::IdentityCreateEnv".into(),
        ))
    }

    fn ensure_slot(
        &self,
        id: &str,
        display_name: Option<&str>,
        created_at: &str,
    ) -> Option<(String, f64)> {
        (self.ensure_slot)(id, "anthropic", display_name, created_at)
    }

    fn ensure_slot_for_provider(
        &self,
        id: &str,
        provider: &str,
        display_name: Option<&str>,
        created_at: &str,
    ) -> Option<(String, f64)> {
        (self.ensure_slot)(id, provider, display_name, created_at)
    }

    fn sync_slot_display_name(&self, id: &str, provider: &str, display_name: &str) {
        if let Some(f) = &self.sync_slot_name {
            f(id, provider, display_name);
        }
    }

    /// The picked-exit check of the create route (panel-routes.mjs:9112-9130).
    fn picked_proxy_state(&self, proxy_id: &str, owner: Option<&str>, role: &str) -> Option<bool> {
        let row = (self.proxy_row)(proxy_id)?;
        let p_owner = row.get("owner_user_id").and_then(Value::as_str);
        if !can_bind_proxy_to_vm(p_owner, owner, role) {
            return None;
        }
        let used = row
            .get("bound_claude_count")
            .and_then(Value::as_f64)
            .or_else(|| {
                row.get("bound_vm_ids")
                    .and_then(Value::as_array)
                    .map(|a| a.len() as f64)
            })
            .unwrap_or(0.0);
        let cap = row
            .get("bind_limit")
            .and_then(Value::as_f64)
            .filter(|c| *c != 0.0)
            .unwrap_or(5.0);
        let enabled = row
            .get("enabled")
            .is_some_and(vm2_gemini_admin::jsv::truthy);
        let dead = row.get("status").and_then(Value::as_str) == Some("dead");
        let blocked = row
            .get("blocked_reason")
            .is_some_and(vm2_gemini_admin::jsv::truthy);
        Some(enabled && !dead && !blocked && used < cap)
    }

    fn random(&self) -> &dyn MachineRandom {
        self.random.as_ref()
    }
}

#[cfg(test)]
mod proxy_geo_tests {
    use super::resolve_proxy_geo_and_ip;
    use serde_json::json;

    #[test]
    fn nested_row_geo_wins_and_supplies_the_ip() {
        let row = json!({ "id": "px-1", "host": "1.2.3.4", "geo": { "ip": "9.9.9.9", "timezone": "Asia/Tokyo" } });
        let fallback = json!({ "id": "px-1", "geo": { "ip": "8.8.8.8" } });
        let (geo, ip) = resolve_proxy_geo_and_ip(Some(&row), Some(&fallback));
        assert_eq!(geo.unwrap()["timezone"], json!("Asia/Tokyo"));
        assert_eq!(ip.as_deref(), Some("9.9.9.9"));
    }

    #[test]
    fn flat_geo_columns_and_ip_host_fallback() {
        let row = json!({ "id": "px-2", "host": "5.6.7.8", "geo_country_code": "JP", "geo_timezone": "Asia/Tokyo" });
        let (geo, ip) = resolve_proxy_geo_and_ip(Some(&row), None);
        let geo = geo.unwrap();
        assert_eq!(geo["country_code"], json!("JP"));
        assert_eq!(geo["timezone"], json!("Asia/Tokyo"));
        assert_eq!(geo["ip"], json!(null));
        // No geo ip / exit ip: an IP-literal host is the request IP.
        assert_eq!(ip.as_deref(), Some("5.6.7.8"));
        // A hostname is never taken for an IP.
        let named = json!({ "id": "px-3", "host": "proxy.example.com" });
        assert_eq!(resolve_proxy_geo_and_ip(Some(&named), None), (None, None));
    }
}
