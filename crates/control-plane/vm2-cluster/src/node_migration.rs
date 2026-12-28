//! Node-backed migration steps (`slot-migration-remote.mjs` preflightMigration :68,
//! preserveMigrationContainer :208, copyMigrationTree :184, publishMigrationTree :221,
//! rollbackMigrationRuntime :227, finishMigration :261) on top of [`ClusterManager`].
//!
//! Boot and diagnosis belong to the slot lifecycle (vm2-slot `power_on` / `diagnose`), so they
//! are supplied by the caller ([`BootPort`]); the integration test supplies a node boot that
//! recreates the container from the preserved spec.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::naming::container_name;

use crate::error::{ClusterError, ClusterResult};
use crate::manager::{ClusterManager, remote_slot_dir};
use crate::migration::{BootOutcome, BoxFut, MigrationOps, MigrationPlan, migration_error};
use crate::migration_remote::{
    OVERHEAD, RESERVE, RemotePlan, assert_migration_capacity, assert_migration_proxy,
    backup_script, copy_tree, helper_call, remote_plan, summary, transfer_command,
};
use crate::placement::parse_memory_bytes;
use crate::remote_fs::run_remote;
use crate::remote_slot::{NodeSession, inspect, release_remote_egress, stop_remote_slot};
use crate::ssh::session::shell_quote;

/// Boot / diagnosis / clock of the lifecycle the migration runs inside.
pub trait BootPort: Send + Sync {
    fn power_on<'a>(
        &'a self,
        vm_id: &'a str,
        pinned_image: Option<&'a str>,
        bind_subscription: bool,
    ) -> BoxFut<'a, BootOutcome>;
    fn diagnose<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, bool>;
    /// Other slots booked on the target (`listVms` filtered), bytes incl. KVM overhead.
    fn reserved_on(&self, node_id: &str, except_vm: &str) -> f64;
    /// The image the target must hold (`slotImageSpec(...).ref` for KVM).
    fn expected_image(&self, vm: &JsObject) -> String;
    /// The pool's IPv6 switch now; a pool that stays busy counts as off.
    fn ipv6_enabled(&self) -> bool {
        false
    }
    /// `normalizeVmConfig(routing.vm).allow_tcg` (nodes without /dev/kvm).
    fn allow_tcg(&self) -> bool {
        false
    }
    /// Node architectures slot images exist for (Node: amd64 only).
    fn node_arches(&self) -> &'static [&'static str] {
        crate::preflight::AMD64
    }
}

pub struct NodeMigrationOps {
    pub mgr: Arc<ClusterManager>,
    pub boot: Arc<dyn BootPort>,
    /// `wait(ms)` (3 s polls / settle); tests shorten it.
    pub poll_scale: f64,
}

fn engine_err(e: vm2_slot::docker_engine::EngineError) -> ClusterError {
    ClusterError::new(e.status, e.code, e.message)
}

impl NodeMigrationOps {
    async fn preflight_inner(
        &self,
        vm: &JsObject,
        target: &str,
        memory: &str,
        job_id: &str,
    ) -> ClusterResult<MigrationPlan> {
        let vm_id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
        let source_node = crate::remote_slot::vm_node_id(vm).unwrap_or_default();
        let source = NodeSession::open(&self.mgr, &source_node).await?;
        let tgt = NodeSession::open(&self.mgr, target).await?;
        if self.mgr.node_platform(&source_node).await != "linux"
            || self.mgr.node_platform(target).await != "linux"
        {
            return Err(migration_error(
                "migration_unsupported",
                "仅支持远程 Linux KVM 节点",
                409,
            ));
        }
        if source.host.uid != tgt.host.uid || source.host.gid != tgt.host.gid {
            return Err(migration_error(
                "migration_owner_mismatch",
                "两端 SSH 用户 UID/GID 必须一致",
                409,
            ));
        }
        let same = source_node == target;
        // `preflightNode(target, kvm)` and `(target, docker)`: also creates the private
        // `<root>/vms` tree the receiver stages into.
        for kvm in [true, false] {
            let check = crate::preflight::preflight_node(
                &self.mgr,
                target,
                &crate::preflight::PreflightInput {
                    runtime_kvm: kvm,
                    image_ref: Ok(self.boot.expected_image(vm)),
                    slot_memory: memory,
                    allow_tcg: self.boot.allow_tcg(),
                    arches: self.boot.node_arches(),
                },
            )
            .await;
            if check.get("ok") != Some(&Value::Bool(true)) {
                return Err(if kvm {
                    crate::preflight::preflight_failed()
                } else {
                    migration_error(
                        "migration_preflight_failed",
                        "目标节点的出口镜像尚未就绪，请先构建",
                        409,
                    )
                });
            }
        }
        if !same {
            let proxy = crate::js::to_serde(vm.get("proxy").unwrap_or(&JsValue::Null));
            let ipv6 = vm2_slot::socks::proxy_blocked_reason(vm.get("proxy"), false).is_some()
                && self.boot.ipv6_enabled();
            assert_migration_proxy(&proxy, ipv6)?;
        }
        let name = container_name(&vm_id);
        let Some(info) = inspect(&source, &name).await? else {
            return Err(migration_error(
                "migration_source_missing",
                "原节点槽容器不存在",
                409,
            ));
        };
        let running = info.pointer("/State/Running") == Some(&Value::Bool(true));
        let labels_ok = info
            .pointer("/Config/Labels/kin.vm.id")
            .and_then(Value::as_str)
            == Some(vm_id.as_str())
            && info
                .pointer("/Config/Labels/kin.vm.runtime")
                .and_then(Value::as_str)
                == Some("kvm");
        if !running || !labels_ok {
            return Err(migration_error(
                "migration_source_not_ready",
                "原节点必须是此槽的运行中 KVM 容器",
                409,
            ));
        }
        let expected = self.boot.expected_image(vm);
        let image_id = tgt
            .docker
            .image_id_or_null(&expected)
            .await
            .map_err(engine_err)?;
        let source_image = info
            .get("Image")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if image_id.as_deref() != Some(source_image.as_str()) || source_image.is_empty() {
            return Err(migration_error(
                "migration_image_mismatch",
                "两端槽镜像必须完全一致，禁止用不同基础盘启动原 qcow2",
                409,
            ));
        }
        let from = remote_slot_dir(&source.host, &vm_id);
        let to = remote_slot_dir(&tgt.host, &vm_id);
        let stage = format!("{}/vms/.migration-{vm_id}-{job_id}", tgt.host.root);
        let probe = run_remote(
            &*source.conn.session,
            &transfer_command("probe", &[&from]),
            Some(Duration::from_millis(20_000)),
            None,
        )
        .await?;
        let probe: Value = serde_json::from_str(&probe)
            .map_err(|_| ClusterError::new(502, "remote_exec_failed", "probe 输出无效"))?;
        let facts = run_remote(
            &*tgt.conn.session,
            &[
                "command -v python3 >/dev/null && command -v timeout >/dev/null && command -v nice >/dev/null".to_string(),
                "awk '/^MemTotal:|^MemAvailable:/{print $2 * 1024}' /proc/meminfo".to_string(),
                format!("df -Pk {} | awk 'NR==2{{print $4 * 1024}}'", shell_quote(&tgt.host.root)),
            ]
            .join(" && "),
            Some(Duration::from_millis(15_000)),
            None,
        )
        .await?;
        let nums: Vec<f64> = facts
            .split_whitespace()
            .map(|x| x.parse().unwrap_or(f64::NAN))
            .collect();
        let (total, available, free) = (
            nums.first().copied().unwrap_or(f64::NAN),
            nums.get(1).copied().unwrap_or(f64::NAN),
            nums.get(2).copied().unwrap_or(f64::NAN),
        );
        let requested = parse_memory_bytes(memory) + OVERHEAD;
        let reserved = self.boot.reserved_on(target, &vm_id);
        let current_mem = vm
            .get("machine")
            .and_then(|m| m.get("memory"))
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        let current = if same {
            parse_memory_bytes(&current_mem) + OVERHEAD
        } else {
            0.0
        };
        assert_migration_capacity(total, available, reserved, current, requested)?;
        let allocated = probe
            .get("allocated_bytes")
            .and_then(Value::as_f64)
            .unwrap_or(f64::NAN);
        if !same {
            if !allocated.is_finite() || free < allocated * 1.1 + RESERVE {
                return Err(migration_error(
                    "migration_disk_full",
                    "目标节点磁盘余量不足（按稀疏盘实际占用计算）",
                    409,
                ));
            }
            let net = format!("{name}-net");
            let egress = format!("{name}-egress");
            if tgt
                .docker
                .inspect_network(&net)
                .await
                .map_err(engine_err)?
                .is_some()
                || tgt
                    .docker
                    .inspect_container(&egress)
                    .await
                    .map_err(engine_err)?
                    .is_some()
            {
                return Err(migration_error(
                    "migration_target_exists",
                    "目标节点已存在此槽的出口资源，请先核对",
                    409,
                ));
            }
            if tgt
                .docker
                .inspect_container(&name)
                .await
                .map_err(engine_err)?
                .is_some()
            {
                return Err(migration_error(
                    "migration_target_exists",
                    "目标节点已存在同名容器",
                    409,
                ));
            }
            run_remote(
                &*tgt.conn.session,
                &format!(
                    "test ! -e {to} && test ! -L {to} && test ! -e {st}",
                    to = shell_quote(&to),
                    st = shell_quote(&stage)
                ),
                Some(Duration::from_millis(10_000)),
                None,
            )
            .await?;
        }
        let backup_name = format!("{name}-migration-{job_id}");
        let backup_dir = format!("{}/migration-backups/{vm_id}-{job_id}", source.host.root);
        let rp = RemotePlan {
            vm_id: vm_id.clone(),
            name: name.clone(),
            source_node: source_node.clone(),
            target_node: target.to_string(),
            source_id: info
                .get("Id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            source_restart_policy: info
                .pointer("/HostConfig/RestartPolicy")
                .cloned()
                .unwrap_or(json!({"Name": "no"})),
            from: from.clone(),
            to,
            stage,
            job_id: job_id.to_string(),
            backup_name: backup_name.clone(),
            backup_dir: backup_dir.clone(),
            source_root: source.host.root.clone(),
        };
        Ok(MigrationPlan {
            same_node: same,
            backup_name,
            backup_dir,
            from,
            source_image: Some(source_image),
            summary: summary(
                &source_node,
                target,
                memory,
                allocated,
                available,
                free,
                same,
            ),
            state: Arc::new(rp),
        })
    }

    fn rp<'a>(&self, plan: &'a MigrationPlan) -> ClusterResult<&'a RemotePlan> {
        remote_plan(plan)
            .ok_or_else(|| ClusterError::new(500, "migration_plan_invalid", "迁移计划缺失"))
    }

    async fn preserve_inner(&self, plan: &MigrationPlan) -> ClusterResult<()> {
        let rp = self.rp(plan)?;
        let s = NodeSession::open(&self.mgr, &rp.source_node).await?;
        let cur = inspect(&s, &rp.name).await?;
        let same_id = cur
            .as_ref()
            .and_then(|c| c.get("Id"))
            .and_then(Value::as_str)
            == Some(rp.source_id.as_str());
        let running =
            cur.as_ref().and_then(|c| c.pointer("/State/Running")) == Some(&Value::Bool(true));
        if !same_id || running {
            return Err(migration_error(
                "migration_source_changed",
                "原槽容器已变化或未确认停止，保持维护暂停",
                409,
            ));
        }
        let body = crate::js::to_js(&json!({"RestartPolicy": {"Name": "no"}}));
        s.docker
            .update_container(&rp.source_id, &body, Duration::from_secs(15))
            .await
            .map_err(engine_err)?;
        s.docker
            .rename_container(&rp.source_id, &rp.backup_name)
            .await
            .map_err(engine_err)?;
        Ok(())
    }

    async fn copy_inner(&self, plan: &MigrationPlan) -> ClusterResult<(f64, String)> {
        let rp = self.rp(plan)?;
        let src = self.mgr.conn(&rp.source_node)?;
        let tgt = self.mgr.conn(&rp.target_node)?;
        let r = copy_tree(&src.session, &tgt.session, &rp.from, &rp.stage, &rp.job_id).await?;
        Ok((r.copied_bytes, r.sha256))
    }

    async fn publish_inner(&self, plan: &MigrationPlan) -> ClusterResult<()> {
        let rp = self.rp(plan)?;
        if !plan.same_node {
            let tgt = self.mgr.conn(&rp.target_node)?;
            helper_call(&*tgt.session, "publish", &[&rp.stage, &rp.to, &rp.job_id]).await?;
        }
        self.mgr.drop_slot_relays(&rp.vm_id);
        Ok(())
    }

    async fn rollback_inner(&self, plan: Option<&MigrationPlan>) -> ClusterResult<()> {
        let plan = plan.ok_or_else(|| {
            migration_error(
                "migration_rollback_missing",
                "原容器不可用，已保持调度暂停",
                409,
            )
        })?;
        let rp = self.rp(plan)?;
        let tgt = NodeSession::open(&self.mgr, &rp.target_node).await?;
        // Never start the original until the replacement is conclusively gone.
        if let Some(rep) = inspect(&tgt, &rp.name).await? {
            let rid = rep
                .get("Id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if rid != rp.source_id {
                tgt.docker
                    .container_action(&rid, "stop", Some(30))
                    .await
                    .map_err(engine_err)?;
                tgt.docker
                    .remove_container(&rid, true, true)
                    .await
                    .map_err(engine_err)?;
            }
        }
        if !plan.same_node {
            let net = format!("{}-net", rp.name);
            if let Some(info) = tgt.docker.inspect_network(&net).await.map_err(engine_err)? {
                let info = crate::js::to_serde(&info);
                if info
                    .pointer("/Labels/kin.egress.vm")
                    .and_then(Value::as_str)
                    != Some(rp.vm_id.as_str())
                {
                    return Err(migration_error(
                        "migration_cleanup_owner",
                        "目标出口资源归属不符，保持暂停",
                        409,
                    ));
                }
                let released = release_remote_egress(&tgt, &net).await?;
                if released.get("released") != Some(&Value::Bool(true)) {
                    return Err(migration_error(
                        "migration_cleanup_busy",
                        "目标出口仍在使用，保持暂停",
                        409,
                    ));
                }
            }
            for dir in [&rp.stage, &rp.to] {
                helper_call(&*tgt.conn.session, "remove", &[dir, &rp.job_id]).await?;
            }
        }
        self.mgr.drop_slot_relays(&rp.vm_id);
        let src = NodeSession::open(&self.mgr, &rp.source_node).await?;
        let Some(orig) = inspect(&src, &rp.source_id).await? else {
            return Err(migration_error(
                "migration_rollback_missing",
                "原容器不可用，已保持调度暂停",
                409,
            ));
        };
        if orig.pointer("/State/Running") == Some(&Value::Bool(true)) {
            src.docker
                .container_action(&rp.source_id, "stop", Some(30))
                .await
                .map_err(engine_err)?;
        }
        if orig
            .get("Name")
            .and_then(Value::as_str)
            .map(|n| n.trim_start_matches('/'))
            != Some(rp.name.as_str())
        {
            src.docker
                .rename_container(&rp.source_id, &rp.name)
                .await
                .map_err(engine_err)?;
        }
        let body = crate::js::to_js(&json!({"RestartPolicy": rp.source_restart_policy}));
        src.docker
            .update_container(&rp.source_id, &body, Duration::from_secs(15))
            .await
            .map_err(engine_err)?;
        Ok(())
    }

    async fn finish_inner(&self, plan: &MigrationPlan) -> ClusterResult<()> {
        let rp = self.rp(plan)?;
        let src = NodeSession::open(&self.mgr, &rp.source_node).await?;
        src.docker
            .remove_container(&rp.source_id, true, true)
            .await
            .map_err(engine_err)?;
        if !plan.same_node {
            let net = format!("{}-net", rp.name);
            let _ = release_remote_egress(&src, &net).await?;
            run_remote(
                &*src.conn.session,
                &backup_script(&rp.source_root, &rp.from, &rp.backup_dir),
                Some(Duration::from_millis(20_000)),
                None,
            )
            .await?;
            let tgt = self.mgr.conn(&rp.target_node)?;
            helper_call(&*tgt.session, "unmark", &[&rp.to, &rp.job_id]).await?;
        }
        Ok(())
    }
}

impl MigrationOps for NodeMigrationOps {
    fn preflight<'a>(
        &'a self,
        vm: &'a JsObject,
        target: &'a str,
        memory: &'a str,
        job_id: &'a str,
    ) -> BoxFut<'a, Result<MigrationPlan, ClusterError>> {
        Box::pin(self.preflight_inner(vm, target, memory, job_id))
    }
    fn stop<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, bool> {
        Box::pin(async move {
            stop_remote_slot(&self.mgr, vm).await.get("ok") == Some(&Value::Bool(true))
        })
    }
    fn preserve<'a>(&'a self, plan: &'a MigrationPlan) -> BoxFut<'a, Result<(), ClusterError>> {
        Box::pin(self.preserve_inner(plan))
    }
    fn copy<'a>(
        &'a self,
        plan: &'a MigrationPlan,
    ) -> BoxFut<'a, Result<(f64, String), ClusterError>> {
        Box::pin(self.copy_inner(plan))
    }
    fn publish<'a>(&'a self, plan: &'a MigrationPlan) -> BoxFut<'a, Result<(), ClusterError>> {
        Box::pin(self.publish_inner(plan))
    }
    fn power_on<'a>(
        &'a self,
        vm_id: &'a str,
        pinned: Option<&'a str>,
        bind: bool,
    ) -> BoxFut<'a, BootOutcome> {
        self.boot.power_on(vm_id, pinned, bind)
    }
    fn diagnose<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, bool> {
        self.boot.diagnose(vm_id)
    }
    fn rollback<'a>(
        &'a self,
        plan: Option<&'a MigrationPlan>,
    ) -> BoxFut<'a, Result<(), ClusterError>> {
        Box::pin(self.rollback_inner(plan))
    }
    fn finish<'a>(&'a self, plan: &'a MigrationPlan) -> BoxFut<'a, Result<(), ClusterError>> {
        Box::pin(self.finish_inner(plan))
    }
    fn wait(&self, ms: u64) -> BoxFut<'_, ()> {
        let d = Duration::from_millis((ms as f64 * self.poll_scale) as u64);
        Box::pin(tokio::time::sleep(d))
    }
    fn now_ms(&self) -> i64 {
        vm2_slot::util::Clock::now_ms(&vm2_slot::util::SystemClock)
    }
}

/// vm2-slot's [`vm2_slot::lifecycle::ClusterPort`] over the manager.
pub struct ManagerClusterPort(pub Arc<ClusterManager>);

fn step_err(e: ClusterError) -> vm2_slot::lifecycle::StepError {
    vm2_slot::lifecycle::StepError::new(e.status, &e.code, &e.message)
}

impl vm2_slot::lifecycle::ClusterPort for ManagerClusterPort {
    fn ensure_link_ready<'a>(
        &'a self,
        node_id: &'a str,
    ) -> vm2_slot::lifecycle::BoxFut<'a, Result<(), vm2_slot::lifecycle::StepError>> {
        Box::pin(async move {
            self.0
                .ensure_link_ready(node_id, Duration::from_millis(20_000))
                .await
                .map_err(step_err)
        })
    }
    fn heal_slot_bridges<'a>(
        &'a self,
        node_id: &'a str,
        vm_id: &'a str,
    ) -> vm2_slot::lifecycle::BoxFut<'a, Result<Vec<String>, vm2_slot::lifecycle::StepError>> {
        Box::pin(async move {
            self.0
                .heal_slot_bridges(node_id, vm_id, true)
                .await
                .map(|v| v.into_iter().map(str::to_string).collect())
                .map_err(step_err)
        })
    }
    fn confirm_node_unreachable<'a>(
        &'a self,
        node_id: &'a str,
    ) -> vm2_slot::lifecycle::BoxFut<'a, Result<String, vm2_slot::lifecycle::StepError>> {
        Box::pin(async move {
            self.0
                .confirm_node_unreachable(
                    node_id,
                    Duration::from_millis(crate::manager::NODE_GONE_CHECK_MS),
                )
                .await
                .map(|g| g.state)
                .map_err(step_err)
        })
    }
    fn drop_slot_relays(&self, vm_id: &str) {
        self.0.drop_slot_relays(vm_id);
    }
    fn preflight_create<'a>(
        &'a self,
        node_id: &'a str,
        codex_create: bool,
        crag_selected: bool,
        runtime: &'a str,
        _kernel: Option<&'a str>,
    ) -> vm2_slot::lifecycle::BoxFut<'a, Result<bool, vm2_slot::lifecycle::StepError>> {
        Box::pin(async move {
            let native = self.0.node_platform(node_id).await == "darwin";
            if crag_selected && native {
                return Err(vm2_slot::lifecycle::StepError::new(
                    409,
                    "crag_v2_unsupported_placement",
                    "此机器不支持 CRAG，只安装标准内核",
                ));
            }
            // SLOT_CAPS_NODE = Set(['codex']) (placement.mjs:70): Linux Docker/KVM node slots
            // support Codex (kernel runs on the control plane); macOS native or host runtime do not.
            if codex_create && (native || runtime == "host") {
                return Err(vm2_slot::lifecycle::StepError::new(
                    400,
                    "remote_unsupported",
                    "集群节点上的虚拟机暂不支持此操作",
                ));
            }
            self.0
                .ensure_link_ready(node_id, Duration::from_millis(20_000))
                .await
                .map_err(step_err)?;
            let preflight = crate::preflight::preflight_node(
                &self.0,
                node_id,
                &crate::preflight::PreflightInput {
                    runtime_kvm: runtime == "kvm",
                    image_ref: Ok(String::new()),
                    slot_memory: "1g",
                    allow_tcg: false,
                    arches: crate::preflight::AMD64,
                },
            )
            .await;
            let arch_ok = preflight
                .get("checks")
                .and_then(|c| c.as_array())
                .and_then(|arr| {
                    arr.iter()
                        .find(|c| c.get("id").and_then(|v| v.as_str()) == Some("arch"))
                })
                .and_then(|c| c.get("ok"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if crag_selected && !arch_ok {
                return Err(vm2_slot::lifecycle::StepError::new(
                    409,
                    "crag_v2_unsupported_placement",
                    "此机器不支持 CRAG，只安装标准内核",
                ));
            }
            if preflight.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                return Err(vm2_slot::lifecycle::StepError::new(
                    409,
                    "placement_preflight_failed",
                    "目标节点预检未通过",
                ));
            }
            Ok(!native && arch_ok)
        })
    }
}
