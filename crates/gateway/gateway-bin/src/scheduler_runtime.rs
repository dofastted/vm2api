//! Process-level duties of the embedded scheduler: publishing the internal token and reaping
//! expired leases.

use scheduler_core::SchedulerEngine;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

/// Reap expired leases and sticky bindings until the returned task is aborted.
pub fn spawn_lease_reaper(
    engine: Arc<SchedulerEngine>,
    reap_interval_ms: u64,
) -> tokio::task::JoinHandle<()> {
    let reap_interval = Duration::from_millis(reap_interval_ms.max(250));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(reap_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let _ = engine.reap_expired();
        }
    })
}

/// Drop the socket and capability file an older image's scheduler left in `run_dir`, for this
/// colour and the colourless name only. A socket that still accepts belongs to a running
/// controller, so it stays. `scheduler*.token` is still in use.
#[cfg(unix)]
pub fn remove_stale_scheduler_files(run_dir: &Path, color: Option<&str>) {
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    let own = color.filter(|c| matches!(*c, "blue" | "green"));
    let stems =
        std::iter::once("scheduler".to_owned()).chain(own.map(|c| format!("scheduler-{c}")));
    for stem in stems {
        let sock = run_dir.join(format!("{stem}.sock"));
        match std::os::unix::net::UnixStream::connect(&sock) {
            Err(e) if matches!(e.kind(), ConnectionRefused | NotFound) => {}
            _ => continue,
        }
        for file in [sock, run_dir.join(format!("{stem}.cap.json"))] {
            if let Err(e) = fs::remove_file(&file)
                && e.kind() != NotFound
            {
                warn!(error = %e, file = %file.display(), "failed to remove stale scheduler file");
            }
        }
    }
}

#[cfg(unix)]
fn set_mode_0600(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let perms = fs::Permissions::from_mode(0o600);
    fs::set_permissions(path, perms)
        .map_err(|e| format!("failed to chmod 0600 '{}': {e}", path.display()))
}

#[cfg(unix)]
pub fn write_secret_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create dir '{}': {e}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, content.as_bytes())
        .map_err(|e| format!("failed to write '{}': {e}", tmp.display()))?;
    set_mode_0600(&tmp)?;
    if let Err(e) = fs::rename(&tmp, path) {
        warn!(error = %e, "atomic secret rename failed; writing directly");
        fs::write(path, content.as_bytes())
            .map_err(|e2| format!("failed to write '{}': {e2}", path.display()))?;
        set_mode_0600(path)?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use scheduler_core::EngineOptions;
    use scheduler_proto::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn secret_file_is_written_owner_only_and_replaced() {
        let dir = std::env::temp_dir().join(format!("kin-gw-secret-{}", std::process::id()));
        let file = dir.join("run").join("scheduler.token");
        write_secret_file(&file, "first").unwrap();
        write_secret_file(&file, "second").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "second");
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    fn run_dir_with_scheduler_files(case: &str) -> (std::path::PathBuf, Vec<String>) {
        let dir = std::env::temp_dir().join(format!("kin-stale-{}-{case}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let names = ["scheduler", "scheduler-blue", "scheduler-green"]
            .iter()
            .flat_map(|stem| ["sock", "cap.json", "token"].map(|ext| format!("{stem}.{ext}")))
            .collect::<Vec<_>>();
        for name in &names {
            fs::write(dir.join(name), "placeholder").unwrap();
        }
        (dir, names)
    }

    #[test]
    fn stale_scheduler_files_of_the_other_colour_and_tokens_are_kept() {
        let cases: [(Option<&str>, &[&str]); 3] = [
            (Some("blue"), &["scheduler", "scheduler-blue"]),
            (Some("green"), &["scheduler", "scheduler-green"]),
            (None, &["scheduler"]),
        ];
        for (color, cleaned) in cases {
            let (dir, names) = run_dir_with_scheduler_files(color.unwrap_or("none"));
            remove_stale_scheduler_files(&dir, color);
            for name in &names {
                let (stem, ext) = name.split_once('.').unwrap();
                let removed = ext != "token" && cleaned.contains(&stem);
                assert_eq!(dir.join(name).exists(), !removed, "{color:?}: {name}");
            }
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// Blue/green installs older than `KIN_BG_COLOR` share the bare name across colours.
    #[test]
    fn scheduler_socket_with_a_listener_is_kept_with_its_capability_file() {
        let (dir, _) = run_dir_with_scheduler_files("live");
        let sock = dir.join("scheduler.sock");
        fs::remove_file(&sock).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        remove_stale_scheduler_files(&dir, Some("blue"));
        assert!(sock.exists() && dir.join("scheduler.cap.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn lease_reaper_reclaims_an_expired_lease() {
        let engine = Arc::new(SchedulerEngine::new(EngineOptions {
            lease_ttl_ms: 120,
            ..Default::default()
        }));
        engine.bootstrap(BootstrapRequest {
            controller_epoch: "ep1".into(),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![BackendNodeConfig {
                    node_key: "claude_vm:vm1".into(),
                    node_type: NodeType::ClaudeVm,
                    node_id: "vm1".into(),
                    provider: Provider::Anthropic,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 8,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 1,
                        max_sessions: 1,
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: None,
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                }],
                pools: vec![PoolConfig {
                    id: "pool_main".into(),
                    members: vec![PoolMemberConfig {
                        node_key: "claude_vm:vm1".into(),
                        node_type: NodeType::ClaudeVm,
                        node_id: "vm1".into(),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        // Acquire and never release.
        engine
            .acquire(AcquireRequest {
                request_id: "leak1".into(),
                attempt_no: 1,
                controller_epoch: "ep1".into(),
                min_config_version: 1,
                origin_pool_id: "pool_main".into(),
                api_key_scope: ApiKeyScope {
                    allowed_pool_ids: vec!["pool_main".into()],
                    ..Default::default()
                },
                model: "claude-sonnet-4".into(),
                session_id: "s_leak".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(engine.health().active_leases, 1);

        let reaper = spawn_lease_reaper(Arc::clone(&engine), 250);
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.health().active_leases > 0 {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the reaper should reclaim the expired lease");
        reaper.abort();
    }
}
