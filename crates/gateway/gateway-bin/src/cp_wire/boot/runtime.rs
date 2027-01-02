use super::*;

impl LocalSlots {
    pub(super) fn runtime_patch(
        &self,
        vm: &mut Value,
        info: Option<&vm2_slot::naming::InspectInfo>,
        mem: &str,
        extra: Value,
    ) {
        let js = from_serde(vm);
        let kernel = s(vm, "kernel");
        let os = vm2_slot::naming::os_spec_or_default(if kernel.is_empty() {
            "ubuntu-24.04"
        } else {
            &kernel
        });
        let kvm = vm2_slot::kind::is_kvm_runtime(&js);
        let id = s(vm, "id");
        let prev = vm.get("runtime").cloned().unwrap_or_else(|| json!({}));
        let pick = |k: &str| {
            extra
                .get(k)
                .filter(|v| truthy(Some(v)))
                .cloned()
                .or_else(|| prev.get(k).filter(|v| truthy(Some(v))).cloned())
                .unwrap_or(Value::Null)
        };
        let public_ip = public_ip_of(&self.env).to_owned();
        let nonempty = |o: Option<&String>| o.filter(|x| !x.is_empty()).cloned();
        let net = Some(
            self.env
                .get("KIN_VM_NETWORK")
                .unwrap_or_default()
                .to_owned(),
        )
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "bridge".to_owned());
        let mut rt = json!({
            "type": if kvm { "kvm" } else { "docker" },
            "container": info.map(|i| i.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| vm2_slot::naming::container_name(&id)),
            "pid": info.map(|i| i.pid).filter(|p| *p != 0.0 && !p.is_nan()).map_or(Value::Null, |p| json!(p as i64)),
            "stopped": !info.is_some_and(|i| i.running),
            "ip": info.and_then(|i| nonempty(i.ip.as_ref())).unwrap_or(public_ip),
            "network": net,
            "network_mode": info.and_then(|i| nonempty(i.network_mode.as_ref())).unwrap_or_else(|| net.clone()),
            "started_at": info.and_then(|i| nonempty(i.started_at.as_ref())).map(Value::from)
                .or_else(|| extra.get("started_at").filter(|v| truthy(Some(v))).cloned())
                .unwrap_or(Value::Null),
            "image": info.and_then(|i| nonempty(i.image.as_ref())).unwrap_or_else(|| {
                if kvm { vm2_slot::naming::kvm_image_for_kernel(os.key, &self.env) } else { vm2_slot::naming::image_for_kernel(os.key, &self.env) }
            }),
            "hostname": info.and_then(|i| nonempty(i.hostname.as_ref())).unwrap_or_else(|| vm2_slot::naming::display_name(&id)),
            "os": os.pretty,
            "memory": mem,
            "user": vm2_slot::owner::runtime_user(&js, &self.env),
            "worker": extra.get("worker").filter(|v| truthy(Some(v))).cloned()
                .or_else(|| prev.get("worker").filter(|v| truthy(Some(v))).cloned())
                .unwrap_or_else(|| json!("rust")),
            "worker_socket": pick("worker_socket"),
            "worker_run_dir": pick("worker_run_dir"),
            "worker_token_file": pick("worker_token_file"),
            "kernel_socket": pick("kernel_socket"),
            "egress": extra.get("egress").filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| json!(
                if vm2_slot::naming::is_local_egress_proxy(js.get("proxy")) { "local" } else { "explicit-socks5" })),
            "egress_mode": pick("egress_mode"),
            "shared_ip": pick("shared_ip"),
        });
        if let (Value::Object(r), Value::Object(e)) = (&mut rt, extra) {
            for (k, v) in e {
                r.insert(k, v);
            }
        }
        vm["runtime"] = rt;
    }

    pub(super) fn worker_files(
        &self,
        vm: &Value,
        routing: &Value,
        accel: Option<&str>,
        network_mode: Option<String>,
        vhost_vsock_usable: bool,
        ipv6_enabled: bool,
    ) -> Result<Value, Value> {
        let root = self.root();
        let models = self
            .host
            .model_policy_models()
            .map(|m| from_serde(&m))
            .and_then(|m| match m {
                JsValue::Object(o) => Some(o),
                _ => None,
            });
        let ctx = vm2_slot::kernel_config::KernelCtx {
            project_root: &root,
            env: &self.env,
            routing_file: None,
            model_policy_models: models.as_ref(),
            process_arch: self.host.process_arch(),
            dev_kvm: self.host.dev_kvm(),
            vhost_vsock_usable: !truthy(vm.get("node_id")) && vhost_vsock_usable,
            crag_claude_version: vm2_hostports::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
            host: vm2_slot::kernel_config::HostShape::default(),
            privilege: self.host.privilege(),
        };
        let js = from_serde(vm);
        let owner = vm2_slot::owner::runtime_file_owner(&js, &self.env);
        let w = vm2_slot::kernel_config::write_worker_files(
            &ctx,
            &js,
            None,
            &vm2_slot::kernel_config::WorkerOpts {
                transparent: Some(true),
                routing: Some(from_serde(routing)),
                accel: accel.map(str::to_owned),
                live_network_mode: network_mode,
                ipv6_enabled,
            },
            owner,
            self.clock.as_ref(),
        )
        .map_err(|e| refuse(e.to_string()))?;
        let p = vm2_slot::naming::slot_paths(&root, &s(vm, "id"), &js, &self.env);
        Ok(json!({
            "worker_socket": p.worker_socket,
            "worker_run_dir": w.run_dir,
            "worker_token_file": p.token,
            "kernel_socket": p.kernel_socket,
        }))
    }
}
