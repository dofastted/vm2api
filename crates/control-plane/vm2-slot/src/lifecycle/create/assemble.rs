use crate::identity::custom_spec::{database_empty, database_supports};
use crate::kind::{VmKind, is_crag_debian13_kernel, normalize_vm_kind, stamp_vm_kind};
use crate::machine_spec::{normalize_computer_os, normalize_vm_config, resolve_machine_spec};
use crate::naming::{is_local_egress_id, normalize_os_kernel};
use crate::owner::pad_vm;
use crate::util::iso_from_ms;

use super::*;

struct ComputerGuard<'a> {
    env: Option<&'a dyn CreateEnv>,
    id: String,
    slot_dir_existed: bool,
}

impl Drop for ComputerGuard<'_> {
    fn drop(&mut self) {
        if let Some(env) = self.env {
            env.discard_computer(&self.id, self.slot_dir_existed);
        }
    }
}

struct PinGuard {
    store: Option<ComputerSpecStore>,
    id: String,
}

impl PinGuard {
    fn disarm(&mut self) {
        self.store = None;
    }
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        if let Some(s) = &self.store {
            s.unpin_slot(&self.id);
        }
    }
}

fn openai_quota_defaults(routing: &JsValue) -> (f64, f64, f64) {
    let q = routing.get("codex").and_then(|c| c.get("quota"));
    let clamp_int = |key: &str, def: f64, min: f64, max: f64| match q.and_then(|o| o.get(key)) {
        Some(JsValue::Number(n)) if n.is_finite() && n.fract() == 0.0 => n.clamp(min, max),
        _ => def,
    };
    (
        vm2_core::routing::capacity::table(&crate::json_bridge::to_serde(routing))["openai_plus"]["max_concurrency"].as_f64().expect("validated concurrency"),
        clamp_int("max_rpm", 0.0, 0.0, 1e6),
        clamp_int("max_sessions", 0.0, 0.0, 256.0),
    )
}

impl RecordFactory for BodyFactory<'_> {
    fn build<'a>(
        &'a self,
        id: &'a str,
        idx: u64,
        live: &'a [JsObject],
    ) -> BoxFut<'a, Result<BuiltRecord, StepError>> {
        Box::pin(async move { self.assemble(id, idx, live, None).await })
    }

    fn build_with_cluster<'a>(
        &'a self,
        id: &'a str,
        idx: u64,
        live: &'a [JsObject],
        cluster: Option<&'a dyn super::ClusterPort>,
    ) -> BoxFut<'a, Result<BuiltRecord, StepError>> {
        Box::pin(async move { self.assemble(id, idx, live, cluster).await })
    }

    fn discard(&self, id: &str, built: &BuiltRecord) {
        self.discard_built(id, built);
    }
}

impl BodyFactory<'_> {
    async fn assemble(
        &self,
        id: &str,
        idx: u64,
        live: &[JsObject],
        cluster: Option<&dyn super::ClusterPort>,
    ) -> Result<BuiltRecord, StepError> {
        let body = &self.body;
        let role = self.caller.role.as_str();
        let now_iso = iso_from_ms(self.now_ms);
        let start_now = body.get("start") != Some(&JsValue::Bool(false))
            && body.get("auto_start") != Some(&JsValue::Bool(false))
            && body.get("status").and_then(JsValue::as_str) != Some("stopped");
        let codex_create = normalize_vm_kind(&JsValue::Object(body.clone())) == VmKind::Codex;
        let vm_cfg = normalize_vm_config(self.routing.get("vm"));
        let default_runtime = self
            .defaults
            .runtime
            .clone()
            .unwrap_or_else(|| vm_cfg.default_runtime.clone());
        let runtime = match body.get("runtime_type") {
            None | Some(JsValue::Null) => {
                if codex_create {
                    "host".to_string()
                } else {
                    default_runtime.clone()
                }
            }
            Some(JsValue::String(s)) if s.is_empty() => {
                if codex_create {
                    "host".to_string()
                } else {
                    default_runtime.clone()
                }
            }
            Some(v) => {
                let k = js_trim(&v.to_js_string()).to_lowercase();
                let allowed = if codex_create {
                    matches!(k.as_str(), "host" | "host-kernel" | "docker" | "kvm")
                } else {
                    matches!(k.as_str(), "docker" | "kvm")
                };
                if !allowed {
                    return Err(bad(
                        400,
                        "invalid_runtime_type",
                        if codex_create {
                            "runtime_type 必须是 host、docker 或 kvm"
                        } else {
                            "runtime_type 必须是 docker 或 kvm"
                        },
                    ));
                }
                if k == "host-kernel" {
                    "host".to_string()
                } else {
                    k
                }
            }
        };
        let host_codex_create = codex_create && runtime == "host";
        let explicit_kernel = normalize_os_kernel(
            &body
                .get("kernel")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_default(),
        );
        let mut want_kernel: Option<String> = if host_codex_create {
            None
        } else if !explicit_kernel.is_empty() {
            Some(explicit_kernel.clone())
        } else if !codex_create {
            if let Some(k) = self.defaults.kernel.clone().filter(|k| !k.is_empty()) {
                Some(k)
            } else {
                Some(kernel_for_index(idx).to_string())
            }
        } else {
            Some(kernel_for_index(idx).to_string())
        };
        let crag_debian13 = want_kernel.as_deref().is_some_and(is_crag_debian13_kernel);
        if codex_create && (crag_debian13 || is_crag_debian13_kernel(&explicit_kernel)) {
            return Err(bad(
                400,
                "invalid_create_dataplane",
                "crag-debian13 仅支持 Anthropic CRAG 槽位",
            ));
        }
        if has(body, "dataplane")
            && (codex_create
                || !matches!(
                    body.get("dataplane").and_then(JsValue::as_str),
                    Some("wrap" | "crag")
                ))
        {
            return Err(bad(
                400,
                "invalid_create_dataplane",
                "仅 Anthropic 支持选择 cli-node 或 CRAG 推理内核",
            ));
        }
        let dataplane: Option<String> = if codex_create {
            None
        } else if crag_debian13 {
            Some("crag".to_string())
        } else {
            Some(
                body.get("dataplane")
                    .and_then(JsValue::as_str)
                    .unwrap_or("wrap")
                    .to_string(),
            )
        };
        let crag_selected = dataplane.as_deref() == Some("crag");
        let machine = if host_codex_create {
            None
        } else {
            Some(
                resolve_machine_spec(&vm_cfg, body.get("machine"), &runtime, self.env.random())
                    .map_err(|e| bad(400, "invalid_machine", &e.0))?,
            )
        };
        let mut requested_os: Option<&'static str> = None;
        let mut requested_arch: Option<String> = None;
        if !codex_create {
            match body.get("computer_os") {
                None | Some(JsValue::Null) => {}
                Some(JsValue::String(s)) if js_trim(s).is_empty() => {}
                Some(JsValue::String(s)) => {
                    let t = js_trim(s).to_lowercase();
                    if t != "auto" {
                        requested_os =
                            Some(normalize_computer_os(Some(&t)).ok_or_else(|| {
                                bad(400, "invalid_computer_os", INVALID_COMPUTER_OS)
                            })?);
                    }
                }
                Some(_) => return Err(bad(400, "invalid_computer_os", INVALID_COMPUTER_OS)),
            }
            match body.get("computer_arch") {
                None | Some(JsValue::Null) => {}
                Some(JsValue::String(s)) if js_trim(s).is_empty() => {}
                Some(JsValue::String(s)) => {
                    let t = js_trim(s).to_lowercase();
                    if matches!(t.as_str(), "any" | "arm64" | "x64") {
                        requested_arch = Some(t);
                    } else {
                        return Err(bad(400, "invalid_computer_arch", INVALID_COMPUTER_ARCH));
                    }
                }
                Some(_) => return Err(bad(400, "invalid_computer_arch", INVALID_COMPUTER_ARCH)),
            }
        }
        let explicit_source = match body.get("computer_source") {
            None | Some(JsValue::Null) => false,
            Some(JsValue::String(s)) => !js_trim(s).is_empty(),
            Some(_) => true,
        };
        let backup_enabled = self.env.builtin_backup_enabled();
        let default_source = if backup_enabled || host_codex_create {
            ComputerSource::Builtin
        } else {
            ComputerSource::Synthetic
        };
        let mut source_req = parse_source_request_with_default(body, default_source)?;
        let needs_store = matches!(
            source_req.source,
            ComputerSource::UserDb | ComputerSource::MergedPreferUser | ComputerSource::CustomSpec
        );
        let mut source_doc: Option<(ComputerSpecStore, serde_json::Value)> = None;
        if needs_store {
            if codex_create {
                return Err(bad(
                    400,
                    "computer_source_unsupported",
                    "GPT (Codex) 槽位只使用内置计算机，不支持自定义规格 / 共享真机数据库",
                ));
            }
            let store = self.env.computer_specs().ok_or_else(|| {
                bad(
                    503,
                    "computer_source_unavailable",
                    "本机未启用自定义规格 / 共享真机数据库",
                )
            })?;
            let doc = store.resolve(&source_req).map_err(spec_error)?;
            source_doc = Some((store, doc));
        }
        if explicit_source && source_req.source == ComputerSource::Synthetic && codex_create {
            return Err(bad(
                400,
                "computer_source_unsupported",
                "GPT (Codex) 槽位不支持自定义计算机来源",
            ));
        }
        let default_os =
            normalize_computer_os(Some(vm_cfg.default_computer_os.as_str())).unwrap_or("linux");
        let resolved_os = if source_req.source == ComputerSource::CustomSpec {
            let spec_os = source_doc
                .as_ref()
                .and_then(|(_, d)| {
                    normalize_computer_os(d.get("os").and_then(serde_json::Value::as_str))
                })
                .ok_or_else(|| bad(400, "invalid_computer_os", INVALID_COMPUTER_OS))?;
            if let Some(req) = requested_os {
                if req != spec_os {
                    return Err(bad(
                        400,
                        "computer_os_mismatch",
                        "模拟计算机系统与所选自定义规格的系统不一致",
                    ));
                }
            }
            spec_os
        } else {
            requested_os.unwrap_or(default_os)
        };
        if !codex_create && !explicit_source && !self.env.builtin_supports_os(resolved_os) {
            // Bundled backup DB is disabled or has 0 templates for this OS; omitted computer_source defaults cleanly to synthetic.
            source_req.source = ComputerSource::Synthetic;
        }
        let computer_os: Option<(&'static str, &'static str)> =
            (!codex_create).then_some((resolved_os, resolved_os));
        let computer_arch: Option<String> = (!codex_create && resolved_os == "macos")
            .then(|| requested_arch.unwrap_or_else(|| "any".into()));
        if let (Some((_, doc)), Some((_, target))) = (&source_doc, computer_os) {
            if source_req.source == ComputerSource::UserDb && !database_supports(doc, target) {
                return Err(spec_error(database_empty(target)));
            }
        }
        let requested_node_id = body
            .get("node_id")
            .filter(|v| v.truthy())
            .map(|v| js_trim(&v.to_js_string()).to_string())
            .filter(|s| !s.is_empty());
        let mut node_id: Option<String> = None;
        let mut node_crag_capable = false;
        if let Some(nid) = requested_node_id {
            if role != "admin" {
                return Err(bad(
                    403,
                    "placement_forbidden",
                    "只有管理员可以把虚拟机放到集群节点",
                ));
            }
            if host_codex_create {
                return Err(bad(
                    400,
                    "remote_unsupported",
                    "宿主机模式 Codex 槽位不支持放到集群节点，请改用 docker 运行时",
                ));
            }
            if needs_store {
                // Remote nodes lack the user's pinned spec; refuse instead of silently falling back.
                return Err(bad(
                    400,
                    "remote_unsupported",
                    "集群节点暂不支持自定义规格 / 共享真机数据库，请在本机创建或改用算法生成的虚拟机环境",
                ));
            }
            let Some(cluster_port) = cluster else {
                return Err(bad(503, "cluster_unavailable", "集群未初始化"));
            };
            node_crag_capable = cluster_port
                .preflight_create(
                    &nid,
                    codex_create,
                    crag_selected,
                    &runtime,
                    want_kernel.as_deref(),
                )
                .await?;
            node_id = Some(nid);
        }
        if !codex_create {
            let target = computer_os.map(|(_, t)| t).unwrap_or("linux");
            if !backup_enabled {
                if source_req.source == ComputerSource::Builtin {
                    return Err(bad(
                        400,
                        "builtin_backup_disabled",
                        "内置真机库（Backup）未启用，请改用「算法生成的虚拟机环境」或「用户自建真机数据库」",
                    ));
                }
                if source_req.source == ComputerSource::MergedPreferUser {
                    return Err(bad(
                        400,
                        "builtin_backup_disabled",
                        "内置真机库（Backup）未启用，不支持「优先用户库，不足回落内置备份」，请改用「用户自建真机数据库」或「算法生成的虚拟机环境」",
                    ));
                }
            } else if !self.env.builtin_supports_os(target) {
                if source_req.source == ComputerSource::Builtin {
                    return Err(bad(
                        400,
                        "builtin_backup_unsupported_os",
                        if target == "windows" {
                            "内置真机库暂不含 Windows 模板，请改用「算法生成的虚拟机环境」或导入用户 Windows 真机数据库"
                        } else {
                            "内置真机库不含当前系统模板，请改用「算法生成的虚拟机环境」或「用户自建真机数据库」"
                        },
                    ));
                }
                if source_req.source == ComputerSource::MergedPreferUser {
                    let has_user = source_doc
                        .as_ref()
                        .is_some_and(|(_, doc)| database_supports(doc, target));
                    if !has_user {
                        return Err(bad(
                            400,
                            "builtin_backup_unsupported_os",
                            "共享真机数据库和内置备份库均不含当前系统模板，请改用「算法生成的虚拟机环境」或先导入对应系统模板",
                        ));
                    }
                }
            }
        }
        let crag_supported = if node_id.is_some() {
            node_crag_capable
        } else {
            self.env.local_crag_supported()
        };
        if crag_selected && !crag_supported {
            return Err(bad(
                409,
                "crag_v2_unsupported_placement",
                "此机器不支持 CRAG，只安装标准内核",
            ));
        }
        let local_arm = node_id.is_none()
            && runtime == "docker"
            && vm2_core::crag_target::process_arch() == "arm64";
        if local_arm
            && crag_selected
            && runtime == "docker"
            && want_kernel.as_deref() == Some("archlinux")
        {
            if !explicit_kernel.is_empty() {
                return Err(bad(
                    409,
                    "crag_v2_unsupported_placement",
                    "Arch Linux 缺少 ARM64 镜像，请选择 Debian 或 Ubuntu",
                ));
            }
            want_kernel = Some("debian-12".into());
        }
        let preinstall_both = !codex_create && crag_supported && (!local_arm || crag_selected);
        let mut picked = body
            .get("proxy_id")
            .and_then(JsValue::as_str)
            .map(|s| js_trim(s).to_string())
            .unwrap_or_default();
        if !picked.is_empty() && is_local_egress_id(&picked) {
            // Local egress is per host; resolve the generic ID to the target node's row.
            picked = match node_id.as_deref() {
                Some(nid) => crate::naming::local_egress_id_for_node(nid),
                None => crate::naming::LOCAL_EGRESS_ID.to_string(),
            };
        }
        if !picked.is_empty() {
            let owner = if role == "user" {
                owner_of(
                    self.caller
                        .user_id
                        .as_ref()
                        .map(|s| JsValue::from(s.as_str()))
                        .as_ref(),
                )
            } else {
                owner_of(body.get("owner_user_id"))
            };
            match self.env.picked_proxy_state(&picked, owner.as_deref(), role) {
                None => {
                    return Err(bad(
                        404,
                        "proxy_not_found",
                        "所选出口不存在或不能绑到此槽位",
                    ));
                }
                Some(false) => {
                    return Err(bad(409, "proxy_unavailable", "所选出口已失效或已绑满"));
                }
                Some(true) => {}
            }
        }
        if runtime == "kvm" && node_id.is_none() {
            if let Err(e) = self.env.probe_kvm().await {
                return Err(bad(
                    409,
                    "kvm_unavailable",
                    if e.is_empty() {
                        "本机 KVM 不可用"
                    } else {
                        &e
                    },
                ));
            }
        }
        // Precedence: explicit slot value > custom spec preset > global default.
        let preset = |k: &str| -> Option<String> {
            source_doc
                .as_ref()
                .filter(|_| source_req.source == ComputerSource::CustomSpec)
                .and_then(|(_, doc)| doc.get("preset"))
                .and_then(|p| p.get(k))
                .and_then(serde_json::Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        let tz = crate::machine_profile::valid_timezone(
            &body
                .get("timezone")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .or_else(|| preset("timezone"))
                .unwrap_or_default(),
        );
        let fallback_locale = || {
            preset("locale").unwrap_or_else(|| {
                if source_req.source == ComputerSource::CustomSpec {
                    self.routing
                        .get("vm")
                        .and_then(|v| v.get("default_locale"))
                        .and_then(JsValue::as_str)
                        .filter(|l| SLOT_LOCALES.contains(l))
                        .unwrap_or("en_US.UTF-8")
                        .to_string()
                } else {
                    "en_US.UTF-8".into()
                }
            })
        };
        let locale = match body.get("locale") {
            None | Some(JsValue::Null) => fallback_locale(),
            Some(JsValue::String(s)) if s.is_empty() => fallback_locale(),
            Some(v) => v.to_js_string(),
        };
        let preset_theme = preset("theme");
        if !SLOT_LOCALES.contains(&locale.as_str()) {
            return Err(bad(
                400,
                "invalid_locale",
                &format!("语言必须是 {}", SLOT_LOCALES.join("、")),
            ));
        }
        let explicit_name = body
            .get("name")
            .filter(|v| !v.is_null())
            .is_some_and(|v| !js_trim(&v.to_js_string()).is_empty());
        let mut label = pad_vm(idx as f64);
        if explicit_name {
            label =
                crate::slot_code::parse_vm_display_name(body.get("name").unwrap_or(&JsValue::Null))
                    .map_err(|m| bad(400, "invalid_name", m))?;
        }
        let has_conc = has(body, "max_concurrency") || has(body, "maxConcurrency");
        let has_rpm = has(body, "max_rpm") || has(body, "maxRpm") || has(body, "rpm_limit");
        let has_sess = has(body, "max_sessions") || has(body, "maxSessions");
        let raw_conc = if has(body, "max_concurrency") {
            body.get("max_concurrency")
        } else {
            body.get("maxConcurrency")
        };
        let raw_rpm = if has(body, "max_rpm") {
            body.get("max_rpm")
        } else if has(body, "maxRpm") {
            body.get("maxRpm")
        } else {
            body.get("rpm_limit")
        };
        let raw_sess = if has(body, "max_sessions") {
            body.get("max_sessions")
        } else {
            body.get("maxSessions")
        };
        let invalid = |v: Option<&JsValue>, min: f64, max: f64| {
            !matches!(v, Some(JsValue::Null)) && !strict_int(v, min, max)
        };
        // Run all rejecting checks before pinning specs or building a computer so refusals leave no artifacts.
        let schedule_bad = if codex_create {
            (has_conc && invalid(raw_conc, 1.0, 256.0))
                || (has_rpm && invalid(raw_rpm, 0.0, 1e6))
                || (has_sess && invalid(raw_sess, 0.0, 256.0))
        } else {
            (has_conc && invalid(raw_conc, 0.0, 256.0))
                || (has_rpm && invalid(raw_rpm, 0.0, 1e6))
                || has(body, "max_sessions")
        };
        if schedule_bad {
            return Err(bad(
                400,
                "invalid_create_schedule",
                if codex_create {
                    "OpenAI scheduling values must be finite integers in range"
                } else {
                    "Claude scheduling values are invalid or unsupported"
                },
            ));
        }
        if preinstall_both {
            let mut probe = JsObject::new();
            probe.set("id", id);
            probe.set("runtime", JsObject::new().with("type", runtime.as_str()));
            if let Some(ref nid) = node_id {
                probe.set("node_id", nid.as_str());
            }
            self.env.preflight_kernels(&probe).map_err(|c| {
                bad(
                    409,
                    if c.is_empty() {
                        "kernel_package_missing"
                    } else {
                        &c
                    },
                    if local_arm && runtime == "docker" && c == "crag_v2_package_missing" {
                        "请在「内核」页选择包含 crag-v2-licensed-arm64.tar.gz 的 CRAG 版本。"
                    } else {
                        "请在「内核」页拉取可信内核包后重试。"
                    },
                )
            })?;
        }
        let mut pin_guard = PinGuard {
            store: None,
            id: id.to_string(),
        };
        let mut source_snapshot: Option<JsValue> = None;
        if let (Some((store, doc)), Some((_, target))) = (&source_doc, computer_os) {
            let snap = store
                .pin_for_slot(id, source_req.source, doc, target, &now_iso)
                .map_err(spec_error)?;
            pin_guard.store = Some(ComputerSpecStore::new(store.root()));
            source_snapshot = Some(crate::json_bridge::from_serde(&snap));
        }
        let slot_dir_existed = self.env.slot_dir_exists(id);
        let mut computer_guard = ComputerGuard {
            env: None,
            id: id.to_string(),
            slot_dir_existed,
        };
        let generated: Option<JsObject> = if host_codex_create {
            None
        } else {
            computer_guard.env = Some(self.env);
            let mut probe = JsObject::new();
            probe.set("id", id);
            probe.set("kernel", want_kernel.as_deref().unwrap_or(""));
            probe.set("timezone", tz.as_str());
            probe.set("locale", locale.as_str());
            if let Some(theme) = &preset_theme {
                probe.set("seed_policy", JsObject::new().with("theme", theme.as_str()));
            }
            probe.set("runtime", JsObject::new().with("type", runtime.as_str()));
            if let Some((_, target)) = computer_os {
                probe.set("computer_os", target);
                probe.set("target_computer_os", target);
            }
            if let Some(ref arch) = computer_arch {
                probe.set("computer_arch", arch.as_str());
            }
            if source_req.source == ComputerSource::Synthetic {
                probe.set("computer_source", source_req.source.as_str());
            } else if let Some(snap) = &source_snapshot {
                probe.set("computer_source", source_req.source.as_str());
                probe.set("computer_spec_snapshot", snap.clone());
            }
            Some(self.env.computer_pack(&probe, live).map_err(|(c, m)| {
                bad(
                    400,
                    if c.is_empty() {
                        "computer_create_failed"
                    } else {
                        &c
                    },
                    &m,
                )
            })?)
        };
        let mut vm = JsObject::new();
        vm.set("id", id);
        vm.set("name", label.as_str());
        let status = if start_now {
            JsValue::from("running")
        } else {
            body.get("status")
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from("stopped"))
        };
        vm.set("status", status);
        vm.set(
            "kernel",
            want_kernel
                .as_deref()
                .map(JsValue::from)
                .unwrap_or(JsValue::Null),
        );
        vm.set(
            "timezone",
            if tz.is_empty() {
                JsValue::Null
            } else {
                JsValue::from(tz.as_str())
            },
        );
        vm.set(
            "timezone_source",
            if tz.is_empty() { "auto" } else { "manual" },
        );
        vm.set(
            "locale",
            generated
                .as_ref()
                .and_then(|g| g.get("locale"))
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from(locale.as_str())),
        );
        vm.set(
            "region",
            body.get("region")
                .filter(|v| v.truthy())
                .or_else(|| body.get("zone").filter(|v| v.truthy()))
                .cloned()
                .unwrap_or(JsValue::Null),
        );
        let default_note = if host_codex_create {
            "OpenAI Codex · Host Rust Kernel".to_string()
        } else {
            let k = want_kernel.as_deref().unwrap_or("");
            let pretty = os_spec(k).map(|s| s.pretty).unwrap_or(k);
            format!("{pretty} · Go slot worker")
        };
        vm.set(
            "note",
            body.get("note")
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from(default_note)),
        );
        vm.set("proxy", JsValue::Null);
        let w = match body.get("weight") {
            None | Some(JsValue::Null) => 10.0,
            v => crate::engine::js_number(v),
        };
        let weight = w.clamp(1.0, 100.0);
        let mut policy = JsObject::new();
        policy.set("maxConcurrency", 0.0);
        policy.set("concurrencyOverride", false);
        policy.set("maxRpm", 0.0);
        policy.set("rpmOverride", false);
        policy.set("maxSessions", 0.0);
        policy.set("sessionsOverride", false);
        policy.set("weight", weight);
        policy.set("inflight", 0.0);
        vm.set("policy", policy);
        vm.set("claude", JsObject::new());
        if !codex_create {
            vm.set("machine_profile_mode", "3os");
        }
        if let Some(ref g) = generated {
            vm.set(
                "fingerprint",
                super::remove::apply_generated_fingerprint(&JsObject::new(), g),
            );
        }
        vm.set("stats", JsObject::new());
        vm.set("created_at", now_iso.as_str());
        vm.set("updated_at", now_iso.as_str());
        vm.set("slot_generation", super::remove::fresh_slot_generation());
        vm.set("schedulable", false);
        vm.set("schedule_disabled_reason", "no_credential");
        let mut u = JsObject::new();
        u.set("reason", "no_credential");
        u.set("detail", JsValue::Null);
        u.set("at", now_iso.as_str());
        vm.set("unschedulable", u);
        vm.set(
            "proxy_cli_enabled",
            body.get("proxy_cli_enabled") == Some(&JsValue::Bool(true)),
        );
        if !codex_create
            && runtime != "kvm"
            && role == "admin"
            && body.get("desktop") == Some(&JsValue::Bool(true))
        {
            vm.set("desktop", JsObject::new().with("enabled", true));
        }
        vm.set("proxy_required", false);
        let telemetry_default = self
            .routing
            .get("telemetry")
            .and_then(|t| t.get("default_enabled"))
            == Some(&JsValue::Bool(true));
        let mut seed_policy = standard_seed_policy(telemetry_default);
        if let Some(theme) = &preset_theme {
            // Persist preset theme in seed_policy so resets rebuild with it instead of `dark`.
            seed_policy.set("theme", theme.as_str());
        }
        vm.set("seed_policy", seed_policy);
        vm.set("runtime", JsObject::new().with("type", runtime.as_str()));
        if let Some(ref nid) = node_id {
            vm.set("node_id", nid.as_str());
        }
        if let Some(m) = machine {
            vm.set("machine", m);
        }
        if let Some((mode, target)) = computer_os {
            vm.set("computer_os", mode);
            vm.set("target_computer_os", target);
            if let Some(ref arch) = computer_arch {
                vm.set("computer_arch", arch.as_str());
            }
            self.env.ensure_profile(&mut vm);
        }
        // Builtin records omit computer_source keys to preserve existing record schema.
        if source_req.source == ComputerSource::Synthetic {
            vm.set("computer_source", source_req.source.as_str());
        } else if let Some(snap) = &source_snapshot {
            vm.set("computer_source", source_req.source.as_str());
            match source_req.source {
                ComputerSource::CustomSpec => {
                    vm.set(
                        "computer_spec_id",
                        source_req.spec_id.as_deref().unwrap_or(""),
                    );
                }
                _ => vm.set("computer_db_id", crate::identity::custom_spec::SHARED_DB_ID),
            }
            vm.set("computer_spec_snapshot", snap.clone());
        }
        if role == "user" {
            let o = owner_of(
                self.caller
                    .user_id
                    .as_ref()
                    .map(|s| JsValue::from(s.as_str()))
                    .as_ref(),
            );
            vm.set(
                "owner_user_id",
                o.map(JsValue::from).unwrap_or(JsValue::Null),
            );
            vm.set("origin", "user_created");
        } else {
            let o = owner_of(body.get("owner_user_id"));
            let origin = if o.is_some() {
                "user_created"
            } else {
                "platform"
            };
            vm.set(
                "owner_user_id",
                o.map(JsValue::from).unwrap_or(JsValue::Null),
            );
            vm.set("origin", origin);
        }
        if let Some(t) = &self.caller.integration_token_id {
            vm.set("integration_token_id", t.as_str());
        }
        stamp_vm_kind(&mut vm, &JsValue::Object(body.clone()));
        if let Some(ref dp) = dataplane {
            vm.set("dataplane", dp.as_str());
        }
        if crag_selected {
            vm.set("crag_kernel_version", "v2");
            // Keep status stopped until the selected CRAG kernel passes licensing.
            vm.set("status", "stopped");
        }
        if codex_create {
            let (def_conc, def_rpm, def_sess) = openai_quota_defaults(&self.routing);
            let conc_override = has_conc && !matches!(raw_conc, Some(JsValue::Null));
            let rpm_override = has_rpm && !matches!(raw_rpm, Some(JsValue::Null));
            let sess_override = has_sess && !matches!(raw_sess, Some(JsValue::Null));
            if let Some(JsValue::Object(p)) = vm.get_mut("policy") {
                p.set(
                    "maxConcurrency",
                    if conc_override {
                        raw_conc.cloned().unwrap_or(JsValue::Number(def_conc))
                    } else {
                        JsValue::Number(def_conc)
                    },
                );
                p.set("concurrencyOverride", conc_override);
                p.set(
                    "maxRpm",
                    if rpm_override {
                        raw_rpm.cloned().unwrap_or(JsValue::Number(def_rpm))
                    } else {
                        JsValue::Number(def_rpm)
                    },
                );
                p.set("rpmOverride", rpm_override);
                p.set(
                    "maxSessions",
                    if sess_override {
                        raw_sess.cloned().unwrap_or(JsValue::Number(def_sess))
                    } else {
                        JsValue::Number(def_sess)
                    },
                );
                p.set("sessionsOverride", sess_override);
            }
        } else {
            let conc_default = vm2_core::routing::capacity::table(&crate::json_bridge::to_serde(
                &self.routing,
            ))["anthropic_pro"]["max_concurrency"]
                .as_f64()
                .expect("validated concurrency");
            let has_conc = has_conc && !matches!(raw_conc, Some(JsValue::Null));
            let rpm_default = crate::engine::js_number(
                self.routing
                    .get("concurrency")
                    .and_then(|c| c.get("default_max_rpm"))
                    .filter(|v| !v.is_null())
                    .or(Some(&JsValue::Number(0.0))),
            );
            if let Some(JsValue::Object(p)) = vm.get_mut("policy") {
                p.set(
                    "maxConcurrency",
                    if has_conc {
                        raw_conc.cloned().unwrap_or(JsValue::Null)
                    } else {
                        JsValue::Number(conc_default)
                    },
                );
                p.set("concurrencyOverride", has_conc);
                p.set(
                    "maxRpm",
                    if has_rpm {
                        raw_rpm.cloned().unwrap_or(JsValue::Null)
                    } else {
                        JsValue::Number(rpm_default)
                    },
                );
                p.set("rpmOverride", has_rpm);
            }
        }
        let display = explicit_name.then(|| label.clone());
        let create_provider = if codex_create { "openai" } else { "anthropic" };
        let identity =
            self.env
                .ensure_slot_for_provider(id, create_provider, display.as_deref(), &now_iso);
        if let Some((code, seq)) = &identity {
            vm.set("slot_code", code.as_str());
            vm.set("slot_seq", *seq);
        }
        if codex_create
            && !explicit_name
            && let Some(name) = crate::slot_code::display_slot_number(id, create_provider)
                .map(|(code, _)| code)
                .or_else(|| identity.map(|(code, _)| code))
        {
            vm.set("name", name.as_str());
            self.env.sync_slot_display_name(id, create_provider, &name);
        }
        let require_proxy = body.get("require_proxy") == Some(&JsValue::Bool(true));
        let want_proxy = body.get("auto_allocate_proxy") == Some(&JsValue::Bool(true))
            || start_now
            || !picked.is_empty()
            || require_proxy;
        let machine_id = generated
            .as_ref()
            .and_then(|g| g.get("guest_machine_id"))
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
        let explicit_geo = if host_codex_create {
            if matches!(body.get("geo"), Some(JsValue::Object(_))) {
                body.get("geo").cloned()
            } else if !tz.is_empty() {
                let mut g = JsObject::new();
                g.set("timezone", tz.as_str());
                g.set("locale", locale.as_str());
                Some(JsValue::Object(g))
            } else {
                None
            }
        } else {
            None
        };
        pin_guard.disarm();
        computer_guard.env = None;
        Ok(BuiltRecord {
            record: vm,
            machine_id,
            start_now,
            want_proxy,
            require_proxy,
            picked_proxy: (!picked.is_empty()).then_some(picked),
            crag_selected,
            preinstall_both,
            bind_subscription: self.caller.bind_subscription,
            activate: body.get("activate") == Some(&JsValue::Bool(true)),
            display_name: display,
            host_codex: host_codex_create,
            explicit_geo,
            fresh_slot_dir: !slot_dir_existed,
        })
    }

    fn discard_built(&self, id: &str, built: &BuiltRecord) {
        if !built.host_codex {
            self.env.discard_computer(id, !built.fresh_slot_dir);
        }
        self.env
            .release_slot(id, SlotLifecycle::provider_of(&built.record));
    }
}
