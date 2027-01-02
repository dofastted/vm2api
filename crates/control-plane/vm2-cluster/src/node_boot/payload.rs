use super::*;

/// Reject non-amd64 host binaries (e.g. arm64 control plane) before uploading to amd64 nodes.
fn require_amd64_binaries(binaries: &[(String, Option<Vec<u8>>)]) -> ClusterResult<()> {
    for (name, data) in binaries {
        let Some(data) = data else { continue };
        let amd64 =
            data.len() >= 64 && data.starts_with(b"\x7fELF\x02\x01") && data[18..20] == [62, 0];
        if !amd64 {
            return Err(ClusterError::new(
                500,
                "slot_payload_invalid",
                format!("{name} 不是 linux amd64 ELF，未推送到节点"),
            ));
        }
    }
    Ok(())
}

pub async fn push_slot_binaries(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
) -> ClusterResult<String> {
    let binaries = env.slot_binaries();
    require_amd64_binaries(&binaries)?;
    let id = js_s(vm, "id");
    let dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let owner = owner_for(bs.host(), vm, env.env());
    let slot_gen = current_slot_generation(&env.project_root(), &id, vm)?;
    st.prepared
        .ensure(bs.s(), &dir, &id, owner, slot_gen.as_deref())
        .await?;
    let remote = format!("{dir}/slot-bin");
    let mut digest = <sha2::Sha256 as sha2::Digest>::new();
    for (name, data) in binaries {
        let Some(data) = data else { continue };
        let target = format!("{remote}/{name}");
        let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&data));
        if remote_file_sha256(bs.s(), &target).await?.as_deref() != Some(sha.as_str()) {
            let sftp = crate::gate::open_sftp(bs.s()).await?;
            write_remote_file(&*sftp, bs.rng, &target, &data, 0o755, owner, None).await?;
        }
        sha2::Digest::update(&mut digest, name.as_bytes());
        sha2::Digest::update(&mut digest, &data);
    }
    let _ = push_live_wrap(
        bs.s(),
        bs.rng,
        &st.sha,
        &dir,
        &bs.host().root,
        owner,
        env.live_wrap_files(false),
        false,
    )
    .await?;
    let required = is_kvm_runtime(vm) && !is_codex_vm(vm);
    let payload = env.crag_payload_for(vm, required)?;
    push_crag_slot(
        bs.s(),
        bs.rng,
        &st.sha,
        &dir,
        &bs.host().root,
        owner,
        payload,
        vm2_slot::spec::SeccompProfile::CragV2.text().as_bytes(),
    )
    .await?;
    Ok(hex::encode(sha2::Digest::finalize(digest)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthCragPush {
    Pushed,
    PackageMissing {
        arch: &'static str,
    },
    /// The slot serves inference from the same tree, so login must not replace it.
    ActiveCrag,
    Unsupported,
}

pub fn auth_crag_payload(
    env: &dyn NodeBootEnv,
    vm: &JsValue,
) -> ClusterResult<Result<(Vec<BinFile>, String), AuthCragPush>> {
    if is_codex_vm(vm) {
        return Ok(Err(AuthCragPush::Unsupported));
    }
    if vm2_slot::engine::is_active_crag_slot(vm, &env.routing()) {
        return Ok(Err(AuthCragPush::ActiveCrag));
    }
    Ok(env
        .crag_payload_for(vm, false)?
        .ok_or_else(|| AuthCragPush::PackageMissing {
            arch: vm2_slot::kernel_config::slot_crag_arch(vm, env.env(), "amd64"),
        }))
}

pub async fn push_auth_crag_slot(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
    payload: (Vec<BinFile>, String),
) -> ClusterResult<()> {
    let id = js_s(vm, "id");
    if id.is_empty() {
        return Err(ClusterError::new(400, "vm_required", "vm id missing"));
    }
    let dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let owner = owner_for(bs.host(), vm, env.env());
    let slot_gen = current_slot_generation(&env.project_root(), &id, vm)?;
    st.prepared
        .ensure(bs.s(), &dir, &id, owner, slot_gen.as_deref())
        .await?;
    push_crag_slot(
        bs.s(),
        bs.rng,
        &st.sha,
        &dir,
        &bs.host().root,
        owner,
        Some(payload),
        vm2_slot::spec::SeccompProfile::CragV2.text().as_bytes(),
    )
    .await
    .map(|_| ())
}

pub async fn push_slot_files(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
    sets: &[&str],
) -> ClusterResult<Vec<String>> {
    let id = js_s(vm, "id");
    let dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let owner = owner_for(bs.host(), vm, env.env());
    let slot_gen = current_slot_generation(&env.project_root(), &id, vm)?;
    st.prepared
        .ensure(bs.s(), &dir, &id, owner, slot_gen.as_deref())
        .await?;
    let local = env.project_root().join("vms").join(&id);
    let mut pushed = Vec::new();
    for rel in sets.iter().flat_map(|s| slot_file_set(s)) {
        let Ok(data) = std::fs::read(local.join(rel)) else {
            continue;
        };
        let config = (rel == "run/kernel.json")
            .then(|| serde_json::from_slice::<Value>(&data).ok())
            .flatten();
        if let Some(cfg) = &config {
            // Publish the wrap/CRAG payload before the config that references it.
            let crag = cfg.get("dataplane").and_then(Value::as_str) == Some("crag");
            if !is_codex_vm(vm) {
                let wrap = push_live_wrap(
                    bs.s(),
                    bs.rng,
                    &st.sha,
                    &dir,
                    &bs.host().root,
                    owner,
                    env.live_wrap_files(!crag),
                    true,
                )
                .await?;
                if let Err((code, msg)) = wrap {
                    return Err(ClusterError::new(
                        409,
                        &code,
                        format!("{msg}，未发布 kernel.json"),
                    ));
                }
                if crag {
                    let payload = env.crag_payload_for(vm, true)?;
                    push_crag_slot(
                        bs.s(),
                        bs.rng,
                        &st.sha,
                        &dir,
                        &bs.host().root,
                        owner,
                        payload,
                        vm2_slot::spec::SeccompProfile::CragV2.text().as_bytes(),
                    )
                    .await?;
                }
            }
            if crag && !is_codex_vm(vm) {
                let wd = cfg
                    .get("work_dir")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/run/kin/work");
                accept_remote_native_claude_setup(bs.s(), bs.rng, &dir, owner, wd).await?;
            }
        }
        let sftp = crate::gate::open_sftp(bs.s()).await?;
        write_remote_file(
            &*sftp,
            bs.rng,
            &format!("{dir}/{}", remote_slot_path(rel)),
            &data,
            files::REMOTE_FILE_MODE,
            owner,
            None,
        )
        .await?;
        if rel == "run/kernel.json" && is_kvm_runtime(vm) && !is_codex_vm(vm) {
            let crag = config
                .as_ref()
                .and_then(|c| c.get("dataplane"))
                .and_then(Value::as_str)
                == Some("crag");
            push_kvm_kernel_selector(
                bs.s(),
                bs.rng,
                &dir,
                owner,
                if crag { "crag" } else { "cli-node" },
            )
            .await?;
        }
        pushed.push(rel.to_string());
    }
    Ok(pushed)
}

pub async fn reconcile_slot_credentials(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
) -> ClusterResult<bool> {
    let id = js_s(vm, "id");
    let dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let owner = owner_for(bs.host(), vm, env.env());
    let slot_gen = current_slot_generation(&env.project_root(), &id, vm)?;
    st.prepared
        .ensure(bs.s(), &dir, &id, owner, slot_gen.as_deref())
        .await?;
    let local = env.project_root().join("vms").join(&id);
    let (pushed, emailed) =
        push_slot_credentials(bs.s(), bs.rng, &local, &dir, owner, is_codex_vm(vm)).await?;
    if pushed {
        env.after_credentials_push(vm, emailed);
    }
    Ok(pushed)
}

pub async fn push_kernel_selection(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    vm: &JsValue,
    kernel: &str,
) -> ClusterResult<Value> {
    let id = js_s(vm, "id");
    let dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let owner = owner_for(bs.host(), vm, env.env());
    let slot_gen = current_slot_generation(&env.project_root(), &id, vm)?;
    st.prepared
        .ensure(bs.s(), &dir, &id, owner, slot_gen.as_deref())
        .await?;
    let wrap = push_live_wrap(
        bs.s(),
        bs.rng,
        &st.sha,
        &dir,
        &bs.host().root,
        owner,
        env.live_wrap_files(kernel != "crag"),
        false,
    )
    .await?;
    let wrap = match wrap {
        Ok(w) => w,
        Err((code, error)) => {
            return Ok(serde_json::json!({ "ok": false, "code": code, "error": error }));
        }
    };
    let kvm = is_kvm_runtime(vm);
    let require_crag = kernel == "crag" || kvm;
    let pushed = async {
        let payload = env.crag_payload_for(vm, require_crag)?;
        push_crag_slot(
            bs.s(),
            bs.rng,
            &st.sha,
            &dir,
            &bs.host().root,
            owner,
            payload,
            vm2_slot::spec::SeccompProfile::CragV2.text().as_bytes(),
        )
        .await
    }
    .await;
    let crag = match pushed {
        Ok(c) => c,
        Err(e) if require_crag => {
            let units: Vec<u16> = e.message.encode_utf16().take(300).collect();
            let msg = String::from_utf16_lossy(&units);
            let code = if e.code.is_empty() {
                "kernel_materialize_failed".to_owned()
            } else {
                e.code
            };
            return Ok(serde_json::json!({ "ok": false, "code": code, "error": msg }));
        }
        Err(_) => serde_json::json!({ "ok": true, "pushed": false }),
    };
    let native = bs.host().platform == "darwin";
    if kernel == "crag" && !is_codex_vm(vm) && !native {
        accept_remote_native_claude_setup(bs.s(), bs.rng, &dir, owner, "/run/kin/work").await?;
    }
    if kvm {
        push_kvm_kernel_selector(bs.s(), bs.rng, &dir, owner, kernel).await?;
    }
    Ok(serde_json::json!({ "ok": true, "wrap": wrap, "crag": crag }))
}

#[allow(clippy::too_many_arguments)]
pub async fn refresh_docker_slot_payload(
    bs: &BootSession<'_>,
    st: &BootState,
    env: &dyn NodeBootEnv,
    images: &dyn ImageSource,
    relays: &dyn RelayPort,
    vm: &mut JsValue,
    recreate: bool,
) -> Value {
    let id = js_s(vm, "id");
    let node_id = bs.node_id().to_owned();
    let fail = |code: &str, error: &str| {
        let units: Vec<u16> = error.encode_utf16().take(300).collect();
        json!({ "id": id, "node_id": node_id, "ok": false,
                "code": if code.is_empty() { "slot_payload_refresh_failed" } else { code },
                "error": String::from_utf16_lossy(&units) })
    };
    let kernel = match vm.get("kernel") {
        Some(k) if k.truthy() && vm2_slot::naming::os_spec(&k.to_js_string()).is_some() => {
            k.to_js_string()
        }
        _ => "ubuntu-24.04".to_owned(),
    };
    let kind = if is_kvm_runtime(vm) { "kvm" } else { "docker" };
    let routing = env.routing();
    let dir = crate::manager::remote_slot_dir(bs.host(), &id);
    let owner = owner_for(bs.host(), vm, env.env());
    let crag_required = resolve_kernel_dataplane(vm, &routing) == Some("crag");
    let pushed = async {
        let payload = env.crag_payload_for(vm, crag_required)?;
        if payload.is_some() {
            let slot_gen = current_slot_generation(&env.project_root(), &id, vm)?;
            st.prepared
                .ensure(bs.s(), &dir, &id, owner, slot_gen.as_deref())
                .await?;
        }
        push_crag_slot(
            bs.s(),
            bs.rng,
            &st.sha,
            &dir,
            &bs.host().root,
            owner,
            payload,
            vm2_slot::spec::SeccompProfile::CragV2.text().as_bytes(),
        )
        .await
    }
    .await;
    if let Err(e) = pushed {
        return fail(&e.code, &e.message);
    }
    let running = recreate && js_s(vm, "status") == "running";
    if running {
        let r = match images.reference(&kernel, kind) {
            Ok(r) => r,
            Err(e) => return fail(&e.code, &e.message),
        };
        let name = vm
            .get("runtime")
            .and_then(|rt| rt.get("container"))
            .filter(|c| c.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_else(|| vm2_slot::naming::container_name(&id));
        let info = match crate::remote_slot::inspect(bs.ns, &name).await {
            Ok(i) => i,
            Err(e) => return fail(&e.code, &e.message),
        };
        let current = info.as_ref().is_some_and(|i| {
            i.pointer("/State/Running") == Some(&Value::Bool(true))
                && i.pointer("/Config/Image").and_then(Value::as_str) == Some(r.as_str())
        });
        if current {
            let i = info.as_ref().unwrap_or(&Value::Null);
            if crate::node_spec::cluster_docker_command_ready(vm, i, &routing, env.env()) {
                return json!({ "id": id, "node_id": node_id, "ok": true, "image": r, "kernel_changed": false,
                    "restarted": false, "kernel": { "ok": true, "skipped": true, "reason": "unchanged" } });
            }
            if crate::node_spec::cluster_docker_claude(vm) {
                let boot = start_remote_slot(
                    bs,
                    st,
                    env,
                    images,
                    relays,
                    vm,
                    &StartArgs {
                        recreate: true,
                        pinned_image_id: None,
                    },
                )
                .await;
                if !boot.ok {
                    return json!({ "id": id, "node_id": node_id, "ok": false,
                        "code": boot.code.unwrap_or_else(|| "slot_payload_refresh_failed".into()),
                        "error": boot.error.unwrap_or_else(|| "集群槽切换内核失败".into()), "image": r });
                }
                let action = if boot.action.is_empty() {
                    "recreated".to_owned()
                } else {
                    boot.action
                };
                return json!({ "id": id, "node_id": node_id, "ok": true, "image": r, "kernel_changed": true,
                    "restarted": true, "kernel": { "ok": true, "action": action } });
            }
        }
    }
    let image = match ensure_node_slot_image(bs, images, &kernel, kind).await {
        Ok(r) => r,
        Err(b) => {
            return json!({ "id": id, "node_id": node_id, "ok": false, "code": b.code, "error": b.error });
        }
    };
    if kind == "kvm" {
        if let Err(b) = ensure_node_slot_image(bs, images, &kernel, "docker").await {
            return json!({ "id": id, "node_id": node_id, "ok": false, "code": b.code, "error": b.error });
        }
    }
    if !running {
        return json!({ "id": id, "node_id": node_id, "ok": true, "image": image, "kernel_changed": true,
            "restarted": false, "kernel": { "ok": true, "skipped": true, "reason": "vm_stopped" } });
    }
    let boot = start_remote_slot(
        bs,
        st,
        env,
        images,
        relays,
        vm,
        &StartArgs {
            recreate: true,
            pinned_image_id: None,
        },
    )
    .await;
    if !boot.ok {
        return json!({ "id": id, "node_id": node_id, "ok": false,
            "code": boot.code.unwrap_or_else(|| "slot_payload_refresh_failed".into()),
            "error": boot.error.unwrap_or_else(|| "集群槽换镜像失败".into()), "image": image });
    }
    let action = if boot.action.is_empty() {
        "recreated".to_owned()
    } else {
        boot.action
    };
    json!({ "id": id, "node_id": node_id, "ok": true, "image": image, "kernel_changed": true,
        "restarted": true, "kernel": { "ok": true, "action": action } })
}

#[cfg(test)]
mod tests;
