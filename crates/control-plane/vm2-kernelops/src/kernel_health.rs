use crate::health::{HealthOpts, KernelExec, kernel_paths, reachable, rust_kernel_health};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use vm2_crag::subscription::BoxFut;
use vm2_slot::json_bridge::from_serde;

pub type ListTargets = Arc<dyn Fn() -> Vec<Value> + Send + Sync>;
pub type Routing = Arc<dyn Fn() -> Value + Send + Sync>;
pub type RelayPaths = Arc<dyn Fn(&str, &str) -> Option<(PathBuf, PathBuf)> + Send + Sync>;
pub type CheckLicense = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

pub struct SlotKernelHealth {
    pub project_root: PathBuf,
    pub list: ListTargets,
    pub routing: Routing,
    pub run_root: String,
    pub relay_paths: Option<RelayPaths>,
    pub check: CheckLicense,
    pub linux: bool,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
}

fn node_id(vm: &Value) -> Option<String> {
    vm.get("node_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn socket_entry(p: &Path) -> &'static str {
    use std::os::unix::fs::FileTypeExt;
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_socket() => "socket",
        Ok(_) => "other",
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "missing",
        Err(_) => "other",
    }
}

impl SlotKernelHealth {
    fn js(vm: &Value) -> vm2_slot::jscompat_local::json::JsValue {
        from_serde(vm)
    }

    fn probe_target(&self, vm: &Value) -> Option<Value> {
        let Some(node) = node_id(vm) else {
            return Some(vm.clone());
        };
        let (kernel, worker) = (self.relay_paths.as_ref()?)(&node, vm.get("id")?.as_str()?)?;
        if socket_entry(&kernel) != "socket" {
            return None;
        }
        let mut t = vm.clone();
        let rt = t
            .as_object_mut()?
            .entry("runtime")
            .or_insert_with(|| json!({}));
        if !rt.is_object() {
            *rt = json!({});
        }
        rt["kernel_socket"] = json!(kernel.to_string_lossy());
        rt["worker_socket"] = json!(worker.to_string_lossy());
        Some(t)
    }

    fn direct_socket(&self, exec: &KernelExec) -> bool {
        let vm = &exec.vm;
        if !(self.linux && node_id(vm).is_none() && !vm2_slot::kind::is_kvm_runtime(&Self::js(vm)))
        {
            return false;
        }
        let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
        let expected = if exec.run_root.is_empty() {
            self.project_root.join("vms").join(id).join("run")
        } else {
            Path::new(&exec.run_root).join(id)
        };
        let p = kernel_paths(exec);
        if p.socket_path.as_deref() != Some(expected.join("kernel.sock").as_path())
            || p.token_path.as_deref() != Some(expected.join("internal.token").as_path())
        {
            return false;
        }
        std::fs::canonicalize(&expected).is_ok_and(|r| r == expected)
            && std::fs::symlink_metadata(expected.join("internal.token")).is_ok_and(|m| m.is_file())
            && socket_entry(&expected.join("kernel.sock")) != "other"
    }
}

impl vm2_panel::p8::wiring::KernelHealth for SlotKernelHealth {
    fn list_targets(&self) -> Vec<Value> {
        (self.list)()
    }

    fn selects_crag(&self, vm: &Value) -> bool {
        vm2_slot::engine::resolve_kernel_dataplane(&Self::js(vm), &from_serde(&(self.routing)()))
            == Some("crag")
    }

    fn is_native_node(&self, _vm: &Value) -> bool {
        false
    }

    fn run_dir(&self, vm: &Value) -> Option<PathBuf> {
        let mut exec = KernelExec::new(&self.project_root, vm);
        exec.run_root = self.run_root.clone();
        kernel_paths(&exec).run_dir
    }

    fn health<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Option<(Value, bool)>> {
        Box::pin(async move {
            let target = self.probe_target(vm)?;
            let mut exec = KernelExec::new(&self.project_root, &target);
            exec.run_root = self.run_root.clone();
            if node_id(&target).is_none() && vm2_slot::kind::is_kvm_runtime(&Self::js(&target)) {
                let run_dir = kernel_paths(&exec).run_dir?;
                let mut t = target.clone();
                let rt = t
                    .as_object_mut()?
                    .entry("runtime")
                    .or_insert_with(|| json!({}));
                if !rt.is_object() {
                    *rt = json!({});
                }
                rt["kernel_socket"] = json!(run_dir.join("kernel.sock").to_string_lossy());
                rt["worker_token_file"] = json!(run_dir.join("internal.token").to_string_lossy());
                if socket_entry(&run_dir.join("kernel.sock")) != "socket" {
                    return None;
                }
                exec.vm = t;
            }
            let direct = self.direct_socket(&exec);
            let opts = HealthOpts {
                timeout: Duration::from_millis(2500),
                require_internal_token: true,
            };
            let mut h = rust_kernel_health(&exec, opts, (self.now_ms)()).await;
            let ok = reachable(&h);
            if direct && self.direct_socket(&exec) {
                if let Value::Object(m) = &mut h {
                    m.insert("direct".into(), Value::Bool(true));
                }
            }
            Some((h, ok))
        })
    }

    fn check_license(&self, vm: &Value) -> Value {
        (self.check)(vm)
    }
}
