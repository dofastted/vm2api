use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};

use crate::error::ClusterResult;
use crate::migration::{MigrationPlan, migration_error};
use crate::ssh::session::{SshSession, shell_quote};

pub const TRANSFER_HELPER: &str = include_str!("../assets/slot-transfer.py");
pub const RESERVE: f64 = 1024.0 * 1024.0 * 1024.0;
pub const OVERHEAD: f64 = 512.0 * 1024.0 * 1024.0;
pub const TRANSFER_LIMIT_SECS: u64 = 1800;

pub fn transfer_command(action: &str, args: &[&str]) -> String {
    let limit = if action == "send" || action == "receive" {
        TRANSFER_LIMIT_SECS
    } else {
        15
    };
    let mut parts = vec![shell_quote(action)];
    parts.extend(args.iter().map(|a| shell_quote(a)));
    format!(
        "timeout -k 5s {limit}s nice -n 19 python3 -u -c {} {}",
        shell_quote(TRANSFER_HELPER),
        parts.join(" ")
    )
}

pub fn assert_migration_proxy(proxy: &Value, ipv6_enabled: bool) -> ClusterResult<()> {
    let p = crate::js::to_js(proxy);
    let pv = (!proxy.is_null()).then_some(&p);
    if vm2_slot::naming::is_local_egress_proxy(pv) {
        return Err(migration_error(
            "migration_node_local_proxy",
            "此槽使用节点直连出口，请先绑定跨节点可用的 SOCKS 出口",
            409,
        ));
    }
    let url = vm2_slot::socks::bound_proxy_url(pv, ipv6_enabled)
        .ok()
        .filter(|u| !u.is_empty());
    let parsed = url.as_deref().and_then(|u| url::Url::parse(u).ok());
    let Some(u) = parsed else {
        return Err(migration_error(
            "migration_proxy_required",
            "请先绑定跨节点可用的 SOCKS 出口",
            409,
        ));
    };
    let host = u.host_str().unwrap_or("").to_lowercase();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host == "localhost"
        || host.ends_with(".localhost")
        || host == "::1"
        || host == "0.0.0.0"
        || host.starts_with("127.")
    {
        return Err(migration_error(
            "migration_node_local_proxy",
            "回环 SOCKS 地址属于原节点，不能直接迁移",
            409,
        ));
    }
    Ok(())
}

pub fn assert_migration_capacity(
    total: f64,
    available: f64,
    reserved: f64,
    current: f64,
    requested: f64,
) -> ClusterResult<()> {
    if ![total, available, reserved, current, requested]
        .iter()
        .all(|x| x.is_finite())
        || total <= 0.0
        || available <= 0.0
    {
        return Err(migration_error(
            "migration_capacity_unknown",
            "无法确认目标节点内存余量",
            409,
        ));
    }
    if reserved + requested + RESERVE > total || requested - current + RESERVE > available {
        return Err(migration_error(
            "migration_memory_full",
            "目标节点内存不足（包含 KVM 开销和 1GiB 系统预留）",
            409,
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Receipt {
    pub copied_bytes: f64,
    pub sha256: String,
}

/// Starts receiver before sender so sender never blocks; first failure closes both channels.
pub async fn copy_tree(
    source: &Arc<dyn SshSession>,
    target: &Arc<dyn SshSession>,
    from: &str,
    stage: &str,
    job_id: &str,
) -> ClusterResult<Receipt> {
    let fail = |msg: String| migration_error("migration_transfer_failed", &msg, 409);
    let receiver = target
        .exec(&transfer_command("receive", &[stage, job_id]))
        .await
        .map_err(|e| fail(e.message))?;
    let sender = source
        .exec(&transfer_command("send", &[from]))
        .await
        .map_err(|e| fail(e.message))?;
    let tail_of = |mut s: Box<dyn tokio::io::AsyncRead + Send + Unpin>| {
        let acc = Arc::new(parking_lot::Mutex::new(Vec::<u8>::new()));
        let a2 = acc.clone();
        let task = tokio::spawn(async move {
            let mut b = vec![0u8; 4096];
            while let Ok(n) = s.read(&mut b).await {
                if n == 0 {
                    break;
                }
                let mut g = a2.lock();
                g.extend_from_slice(&b[..n]);
                let len = g.len();
                if len > 1000 {
                    g.drain(..len - 1000);
                }
            }
        });
        (acc, task)
    };
    let (s_err, s_err_task) = tail_of(sender.stderr);
    let (r_err, r_err_task) = tail_of(receiver.stderr);
    let text = |a: &Arc<parking_lot::Mutex<Vec<u8>>>| {
        let t = String::from_utf8_lossy(&a.lock()).into_owned();
        if t.is_empty() {
            "远程传输中断".to_string()
        } else {
            t
        }
    };
    let (mut r_out, mut r_in) = tokio::io::split(receiver.io);
    let mut s_out = sender.io;
    let receipt = async move {
        let mut acc = Vec::new();
        let mut b = vec![0u8; 4096];
        while let Ok(n) = r_out.read(&mut b).await {
            if n == 0 {
                break;
            }
            acc.extend_from_slice(&b[..n]);
            if acc.len() > 4096 {
                acc.drain(..acc.len() - 4096);
            }
        }
        acc
    };
    let pipe = async move {
        let r = tokio::io::copy(&mut s_out, &mut r_in).await;
        let _ = r_in.shutdown().await;
        r
    };
    let work = async move { tokio::join!(pipe, receipt) };
    // Boxed so dropping it drops the future and both channel ends.
    let mut work = Box::pin(work);
    let mut s_exit = sender.exit;
    let mut r_exit = receiver.exit;
    let mut out = None;
    let mut s_code: Option<Option<i64>> = None;
    let mut r_code: Option<Option<i64>> = None;
    let deadline = tokio::time::sleep(Duration::from_secs(TRANSFER_LIMIT_SECS + 30));
    let mut deadline = std::pin::pin!(deadline);
    let result = loop {
        if out.is_some() && s_code.is_some() && r_code.is_some() {
            break Ok(());
        }
        tokio::select! {
            o = &mut work, if out.is_none() => {
                let (piped, _) = &o;
                if piped.is_err() {
                    break Err(fail(text(&s_err)));
                }
                out = Some(o);
            }
            c = &mut s_exit, if s_code.is_none() => {
                let c = c.ok().flatten();
                s_code = Some(c);
                if c != Some(0) {
                    break Err(fail(text(&s_err)));
                }
            }
            c = &mut r_exit, if r_code.is_none() => {
                let c = c.ok().flatten();
                r_code = Some(c);
                if c != Some(0) {
                    break Err(fail(text(&r_err)));
                }
            }
            _ = &mut deadline => break Err(fail("远程传输超时".into())),
        }
    };
    // Drop pinned work to close both channels immediately on early failure.
    drop(work);
    s_err_task.abort();
    r_err_task.abort();
    result?;
    let (_, receipt) = out.expect("work finished");
    let v: Value = serde_json::from_slice(&receipt).map_err(|_| fail("迁移回执无效".into()))?;
    Ok(Receipt {
        copied_bytes: v.get("copied_bytes").and_then(Value::as_f64).unwrap_or(0.0),
        sha256: v
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

pub struct RemotePlan {
    pub vm_id: String,
    pub name: String,
    pub source_node: String,
    pub target_node: String,
    pub source_id: String,
    pub source_restart_policy: Value,
    pub from: String,
    pub to: String,
    pub stage: String,
    pub job_id: String,
    pub backup_name: String,
    pub backup_dir: String,
    pub source_root: String,
}

pub async fn helper_call(s: &dyn SshSession, action: &str, args: &[&str]) -> ClusterResult<String> {
    crate::remote_fs::run_remote(
        s,
        &transfer_command(action, args),
        Some(Duration::from_millis(20_000)),
        None,
    )
    .await
}

pub fn backup_script(root: &str, from: &str, backup_dir: &str) -> String {
    format!(
        "umask 077; mkdir -p {} && test ! -e {} && mv -T {} {}",
        shell_quote(&format!("{root}/migration-backups")),
        shell_quote(backup_dir),
        shell_quote(from),
        shell_quote(backup_dir)
    )
}

pub fn remote_plan(plan: &MigrationPlan) -> Option<&RemotePlan> {
    plan.state.downcast_ref::<RemotePlan>()
}

pub fn summary(
    source: &str,
    target: &str,
    memory: &str,
    allocated: f64,
    available: f64,
    free: f64,
    same: bool,
) -> JsObject {
    let mut s = JsObject::new();
    s.set("source_node_id", source);
    s.set("target_node_id", target);
    s.set("memory", memory);
    s.set("allocated_bytes", JsValue::Number(allocated));
    s.set("available_memory", JsValue::Number(available));
    s.set("disk_free", JsValue::Number(free));
    s.set("same_node", same);
    s
}
