use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelWritten {
    pub run_dir: String,
    pub config_path: String,
    pub changed: bool,
    pub session_policy_changed: bool,
    pub persona_preset: String,
    pub queue_sync: bool,
}

fn chmod_quiet(path: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

fn prepare_run_dir(run_dir: &str, owner: FileOwner, privilege: Privilege) -> std::io::Result<()> {
    crate::runfiles::ensure_run_dir(run_dir, owner, privilege)
}

/// Local custom-erofs KVM slots written without `listen_vsock_port` become unreachable after restart.
pub fn host_vhost_vsock_usable() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(concat!("/dev", "/vhost-vsock"))
        .is_ok()
}

pub fn write_kernel_config(
    ctx: &KernelCtx<'_>,
    vm: &JsValue,
    record_on_disk: Option<&JsValue>,
    opts: &KernelOpts,
    owner: FileOwner,
    clock: &dyn Clock,
) -> std::io::Result<KernelWritten> {
    let record = record_on_disk.unwrap_or(vm);
    let vm_id = str_nullish(vm.get("id"));
    let home_dir = jspath::join(&[ctx.project_root, "vms", &vm_id, "cli-home"]);
    let run_dir = worker_run_dir(
        record,
        Some(&home_dir),
        &ctx.env.trimmed("KIN_SLOT_RUN_ROOT"),
    )
    .unwrap_or_default();
    prepare_run_dir(&run_dir, owner, ctx.privilege)?;
    let config_path = jspath::join(&[&run_dir, "kernel.json"]);
    let token_path = jspath::join(&[&run_dir, "internal.token"]);
    let previous = fs::read_to_string(&config_path)
        .ok()
        .and_then(|t| jsjson::parse(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut secret = js_trim(opts.token.as_deref().unwrap_or("")).to_string();
    if secret.is_empty() {
        secret = fs::read_to_string(&token_path)
            .map(|t| js_trim(&t).to_string())
            .unwrap_or_default();
    }
    if secret.is_empty() {
        secret = js_trim(&str_nullish(
            previous.get("internal_token").filter(|v| v.truthy()),
        ))
        .to_string();
    }
    if !secret.is_empty() {
        replace_slot_owned_file(&token_path, &format!("{secret}\n"), owner, clock)?;
    }
    // Repair empty .claude/.claude.json before startup or the CLI crash-loops.
    if js_trim(&str_nullish(record.get("node_id"))).is_empty() && !is_codex_vm(record) {
        let _ = crate::claude_config_repair::repair_claude_config_from_backup(
            Path::new(&home_dir),
            clock.now_ms() as f64,
            crate::claude_config_repair::SETTLE_MS,
        );
    }
    let plan = plan_kernel_config(ctx, record, vm, &previous, &secret, opts);
    if plan.private_dirs {
        for name in ["crag-native-assets", "work"] {
            ensure_host_private_dir(&jspath::join(&[&run_dir, name]), owner, ctx.privilege)?;
        }
        if let Some(t) = &plan.accept_native_setup {
            sync_slot_claude_profile_json(
                &home_dir,
                t,
                "/run/kin/work",
                &slot_home(vm, &ModeOpts::default(), ctx.env),
                owner,
                ctx.privilege,
                clock,
            )?;
        }
    }
    let changed = write_config_if_changed(&config_path, &config_text(&plan.config), owner, clock)?;
    chmod_quiet(&config_path, ctx.privilege.file_mode());
    let spc = changed && session_policy_changed(&previous, &plan.config);
    Ok(KernelWritten {
        run_dir,
        config_path,
        changed,
        session_policy_changed: spc,
        persona_preset: plan
            .config
            .get("persona_preset")
            .map(JsValue::to_js_string)
            .unwrap_or_default(),
        queue_sync: changed && opts.publish,
    })
}

#[derive(Clone, Debug, Default)]
pub struct WorkerOpts {
    pub transparent: Option<bool>,
    pub routing: Option<JsValue>,
    pub accel: Option<String>,
    pub live_network_mode: Option<String>,
    pub ipv6_enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerWritten {
    pub run_dir: String,
    pub token: String,
    pub egress: WorkerEgress,
    pub worker_changed: bool,
    pub kernel: KernelWritten,
}

pub fn write_worker_files(
    ctx: &KernelCtx<'_>,
    vm: &JsValue,
    record_on_disk: Option<&JsValue>,
    opts: &WorkerOpts,
    owner: FileOwner,
    clock: &dyn Clock,
) -> Result<WorkerWritten, RunFilesError> {
    let env = ctx.env;
    let vm_id = str_nullish(vm.get("id"));
    let home_dir = jspath::join(&[ctx.project_root, "vms", &vm_id, "cli-home"]);
    let run_dir =
        worker_run_dir(vm, Some(&home_dir), &env.trimmed("KIN_SLOT_RUN_ROOT")).unwrap_or_default();
    // Check proxy allowlist before touching the run dir.
    if crate::socks::proxy_blocked_reason(vm.get("proxy"), opts.ipv6_enabled).is_some() {
        return Err(crate::socks::ProxyUrlError::Ipv6Disabled.into());
    }
    prepare_run_dir(&run_dir, owner, ctx.privilege)?;
    let token_path = jspath::join(&[&run_dir, "internal.token"]);
    let worker_path = jspath::join(&[&run_dir, "worker.json"]);
    let file_mode = ctx.privilege.file_mode();
    let mut token = fs::read_to_string(&token_path)
        .map(|t| js_trim(&t).to_string())
        .unwrap_or_default();
    if token.is_empty() {
        token = random_hex(32)?;
    }
    replace_slot_owned_file(&token_path, &format!("{token}\n"), owner, clock)?;
    chmod_quiet(&token_path, file_mode);
    let resolved_routing = match &opts.routing {
        Some(r) => r.clone(),
        None => ctx.routing_file.cloned().unwrap_or_else(JsValue::object),
    };
    let preset = resolve_slot_persona_preset(vm, &resolved_routing);
    let input = crate::runfiles::WorkerConfigInput {
        transparent: opts.transparent,
        live_network_mode: opts.live_network_mode.clone(),
        node_paths: ctx.host.node_paths.clone(),
        idle_timeout_ms: stream_idle_timeout_ms(Some(&resolved_routing), env),
        max_request_bytes: max_request_bytes(Some(&resolved_routing)),
        cli_version: JsValue::from(profile_cli_version(preset)),
        ipv6_enabled: opts.ipv6_enabled,
    };
    let egress = decide_worker_egress(vm, &input)?;
    let worker = crate::runfiles::build_worker_config(vm, &token, &egress, &input, env);
    let body = config_text(&worker);
    let worker_changed = if fs::read_to_string(&worker_path).is_ok_and(|cur| cur == body) {
        chown_slot_runtime_file(&worker_path, owner);
        false
    } else {
        replace_slot_owned_file(&worker_path, &body, owner, clock)?;
        true
    };
    chmod_quiet(&worker_path, file_mode);
    let timezone = first_truthy([vm.get("timezone")]).map(JsValue::to_js_string);
    let accel = opts
        .accel
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| first_truthy([get(vm.get("runtime"), "accel")]).map(JsValue::to_js_string));
    let kopts = KernelOpts {
        token: Some(token.clone()),
        timezone,
        routing: Some(resolved_routing),
        accel,
        publish: true,
        ..KernelOpts::default()
    };
    let kernel = write_kernel_config(ctx, vm, record_on_disk, &kopts, owner, clock)?;
    chmod_quiet(&token_path, 0o600);
    chmod_quiet(&worker_path, file_mode);
    chmod_quiet(&kernel.config_path, file_mode);
    let slot = crate::owner::slot_runtime_owner(vm, env);
    let conv =
        |x: f64| (x.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&x)).then_some(x as u32);
    if let (Some(u), Some(g)) = (conv(slot.uid), conv(slot.gid)) {
        ensure_slot_claude_ownership(&home_dir, u, g)?;
    }
    Ok(WorkerWritten {
        run_dir,
        token,
        egress,
        worker_changed,
        kernel,
    })
}
