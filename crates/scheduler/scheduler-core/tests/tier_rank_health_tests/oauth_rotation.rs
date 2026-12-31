use super::fixtures::{member, node_cfg, req};
use compact_str::CompactString;
use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
use scheduler_proto::*;
use std::sync::Arc;

const T0: u64 = 1_800_000_000_000;
const ROTATED_AT: u64 = T0 + 1_000;
const NODE: &str = "claude_vm:n1";

fn engine(clock: Arc<ManualClock>) -> Arc<SchedulerEngine> {
    let eng = Arc::new(SchedulerEngine::with_clock(EngineOptions::default(), clock));
    eng.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep1"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("p1"),
                members: vec![member(NODE, "n1", MemberRole::Active, 1)],
                ..Default::default()
            }],
            nodes: vec![node_cfg(NODE, "n1", 9, 10, 2, 2)],
            ..Default::default()
        },
        ..Default::default()
    });
    eng
}

fn rotation(eng: &SchedulerEngine, source: TelemetrySource, rotated_at_ms: u64) {
    eng.update_telemetry_from(
        source,
        TelemetryBatchRequest {
            source,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new(NODE),
                credential_rotated_at_ms: Some(rotated_at_ms),
                ..Default::default()
            }],
        },
    );
}

fn auth_dead(
    eng: &SchedulerEngine,
    source: TelemetrySource,
    reason: &str,
    attempt_started_at_ms: Option<u64>,
) {
    eng.update_telemetry_from(
        source,
        TelemetryBatchRequest {
            source,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new(NODE),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::from(reason))),
                attempt_started_at_ms,
                ..Default::default()
            }],
        },
    );
}

fn node_state(eng: &SchedulerEngine) -> (bool, Option<String>) {
    let live = eng.live_snapshot();
    let node = live
        .nodes
        .iter()
        .find(|n| n.node_key == NODE)
        .expect("node in live snapshot");
    (
        node.schedulable,
        node.unschedulable_reason.as_deref().map(str::to_owned),
    )
}

const LOCKED: (bool, Option<&str>) = (false, Some("auth_dead"));
const OPEN: (bool, Option<&str>) = (true, None);

pub(super) fn auth_dead_from_an_attempt_started_before_rotation_does_not_lock() {
    let clock = Arc::new(ManualClock::new(ROTATED_AT + 1_000));
    let eng = engine(clock);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
    auth_dead(
        &eng,
        TelemetrySource::DataPlane,
        "auth_dead",
        Some(ROTATED_AT - 22_000),
    );

    assert_eq!(node_state(&eng), (OPEN.0, OPEN.1.map(str::to_owned)));
}

pub(super) fn a_withheld_auth_dead_lock_still_applies_the_rest_of_the_update() {
    let clock = Arc::new(ManualClock::new(ROTATED_AT + 1_000));
    let eng = engine(clock);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
    eng.update_telemetry_from(
        TelemetrySource::DataPlane,
        TelemetryBatchRequest {
            source: TelemetrySource::DataPlane,
            nodes: vec![NodeTelemetryUpdate {
                node_key: CompactString::const_new(NODE),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("auth_dead"))),
                attempt_started_at_ms: Some(ROTATED_AT - 1),
                quota_util_5h_pct: Some(42.0),
                ..Default::default()
            }],
        },
    );

    assert_eq!(node_state(&eng), (OPEN.0, OPEN.1.map(str::to_owned)));
    let live = eng.live_snapshot();
    let node = live.nodes.iter().find(|n| n.node_key == NODE).unwrap();
    assert!((node.quota_util_5h_pct - 42.0).abs() < 0.01);
}

pub(super) fn auth_dead_from_an_attempt_started_at_or_after_rotation_locks() {
    for started_at_ms in [ROTATED_AT, ROTATED_AT + 1, ROTATED_AT + 1_000] {
        let clock = Arc::new(ManualClock::new(ROTATED_AT + 1_000));
        let eng = engine(clock);
        rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
        auth_dead(
            &eng,
            TelemetrySource::DataPlane,
            "auth_dead",
            Some(started_at_ms),
        );

        assert_eq!(
            node_state(&eng),
            (LOCKED.0, LOCKED.1.map(str::to_owned)),
            "attempt started at {started_at_ms}"
        );
    }
}

pub(super) fn auth_dead_without_an_attempt_start_time_locks() {
    let clock = Arc::new(ManualClock::new(ROTATED_AT + 1_000));
    let eng = engine(clock);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
    auth_dead(&eng, TelemetrySource::DataPlane, "auth_dead", None);

    assert_eq!(node_state(&eng), (LOCKED.0, LOCKED.1.map(str::to_owned)));
}

pub(super) fn auth_dead_without_a_reported_rotation_locks() {
    let clock = Arc::new(ManualClock::new(ROTATED_AT + 1_000));
    let eng = engine(clock);
    auth_dead(
        &eng,
        TelemetrySource::DataPlane,
        "auth_dead",
        Some(ROTATED_AT - 1),
    );

    assert_eq!(node_state(&eng), (LOCKED.0, LOCKED.1.map(str::to_owned)));
}

pub(super) fn auth_dead_with_a_data_plane_rotation_time_locks() {
    let clock = Arc::new(ManualClock::new(ROTATED_AT + 1_000));
    let eng = engine(clock);
    rotation(&eng, TelemetrySource::DataPlane, ROTATED_AT);
    auth_dead(
        &eng,
        TelemetrySource::DataPlane,
        "auth_dead",
        Some(ROTATED_AT - 1),
    );

    assert_eq!(node_state(&eng), (LOCKED.0, LOCKED.1.map(str::to_owned)));
}

pub(super) fn auth_dead_with_a_rotation_time_in_the_future_locks() {
    let clock = Arc::new(ManualClock::new(ROTATED_AT + 1_000));
    let eng = engine(clock);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT + 5_000);
    auth_dead(
        &eng,
        TelemetrySource::DataPlane,
        "auth_dead",
        Some(ROTATED_AT - 1),
    );

    assert_eq!(node_state(&eng), (LOCKED.0, LOCKED.1.map(str::to_owned)));
}

pub(super) fn a_hard_reason_other_than_auth_dead_locks() {
    let clock = Arc::new(ManualClock::new(ROTATED_AT + 1_000));
    let eng = engine(clock);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
    auth_dead(
        &eng,
        TelemetrySource::DataPlane,
        "verification_required",
        Some(ROTATED_AT - 1),
    );

    let live = eng.live_snapshot();
    let node = live.nodes.iter().find(|n| n.node_key == NODE).unwrap();
    assert!(!node.schedulable);
    assert_eq!(
        node.unschedulable_reason.as_deref(),
        Some("verification_required")
    );
}

pub(super) fn a_control_plane_auth_dead_locks() {
    let clock = Arc::new(ManualClock::new(ROTATED_AT + 1_000));
    let eng = engine(clock);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
    auth_dead(
        &eng,
        TelemetrySource::ControlPlane,
        "auth_dead",
        Some(ROTATED_AT - 1),
    );

    assert_eq!(node_state(&eng), (LOCKED.0, LOCKED.1.map(str::to_owned)));
}

pub(super) fn a_withheld_auth_dead_never_lifts_an_installed_lock() {
    let clock = Arc::new(ManualClock::new(ROTATED_AT + 1_000));
    let eng = engine(clock);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
    auth_dead(
        &eng,
        TelemetrySource::ControlPlane,
        "auth_dead",
        Some(ROTATED_AT - 1),
    );
    auth_dead(
        &eng,
        TelemetrySource::DataPlane,
        "auth_dead",
        Some(ROTATED_AT - 1),
    );

    assert_eq!(node_state(&eng), (LOCKED.0, LOCKED.1.map(str::to_owned)));
}

pub(super) fn auth_dead_on_the_current_credential_locks_while_a_stale_attempt_is_in_flight() {
    let clock = Arc::new(ManualClock::new(ROTATED_AT + 1_000));
    let eng = engine(clock);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
    auth_dead(
        &eng,
        TelemetrySource::DataPlane,
        "auth_dead",
        Some(ROTATED_AT - 1),
    );
    assert_eq!(node_state(&eng), (OPEN.0, OPEN.1.map(str::to_owned)));

    auth_dead(
        &eng,
        TelemetrySource::DataPlane,
        "auth_dead",
        Some(ROTATED_AT + 1),
    );
    assert_eq!(node_state(&eng), (LOCKED.0, LOCKED.1.map(str::to_owned)));
}

fn release_revoked_401(eng: &SchedulerEngine, lease_id: &str) {
    eng.release(ReleaseRequest {
        lease_id: CompactString::from(lease_id),
        outcome: ReleaseOutcome::Error,
        http_status: Some(401),
        error_class: Some(ErrorClass::PermanentBan),
        error_signature: Some("auth_dead".to_owned()),
        error_message: Some("OAuth access token has been revoked.".to_owned()),
        ..Default::default()
    });
}

fn permanently_banned(eng: &SchedulerEngine) -> bool {
    eng.node_health_snapshot(NODE).2
        || eng
            .drain_persistence(DrainRequest::default())
            .unwrap()
            .penalty_upserts
            .iter()
            .any(|p| p.permanent)
}

pub(super) async fn release_401_from_a_lease_started_before_rotation_does_not_ban() {
    let clock = Arc::new(ManualClock::new(T0));
    let eng = engine(clock.clone());
    let lease = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();

    clock.set(ROTATED_AT);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
    clock.set(ROTATED_AT + 1_000);
    release_revoked_401(&eng, &lease.lease_id);

    assert!(!permanently_banned(&eng));
    assert_eq!(node_state(&eng), (OPEN.0, OPEN.1.map(str::to_owned)));
}

pub(super) async fn release_401_from_a_lease_started_at_or_after_rotation_bans() {
    let clock = Arc::new(ManualClock::new(T0));
    let eng = engine(clock.clone());
    clock.set(ROTATED_AT);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
    clock.set(ROTATED_AT + 500);
    let lease = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    clock.set(ROTATED_AT + 1_000);
    release_revoked_401(&eng, &lease.lease_id);

    assert!(permanently_banned(&eng));
}

pub(super) async fn release_401_without_a_reported_rotation_bans() {
    let clock = Arc::new(ManualClock::new(T0));
    let eng = engine(clock.clone());
    let lease = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    clock.set(ROTATED_AT + 1_000);
    release_revoked_401(&eng, &lease.lease_id);

    assert!(permanently_banned(&eng));
}

pub(super) async fn release_401_on_the_current_credential_bans_while_a_stale_lease_is_in_flight() {
    let clock = Arc::new(ManualClock::new(T0));
    let eng = engine(clock.clone());
    let stale = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    clock.set(ROTATED_AT);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
    clock.set(ROTATED_AT + 500);
    let current = eng.acquire(req("r2", "p1", "m", "s2")).await.unwrap();
    clock.set(ROTATED_AT + 1_000);

    release_revoked_401(&eng, &stale.lease_id);
    assert!(!permanently_banned(&eng));
    release_revoked_401(&eng, &current.lease_id);
    assert!(permanently_banned(&eng));
}

pub(super) async fn release_403_from_a_stale_lease_still_bans() {
    let clock = Arc::new(ManualClock::new(T0));
    let eng = engine(clock.clone());
    let lease = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    clock.set(ROTATED_AT);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
    clock.set(ROTATED_AT + 1_000);
    eng.release(ReleaseRequest {
        lease_id: CompactString::from(lease.lease_id.as_str()),
        outcome: ReleaseOutcome::Error,
        http_status: Some(403),
        error_class: Some(ErrorClass::PermanentBan),
        error_message: Some("This account has been suspended".to_owned()),
        ..Default::default()
    });

    assert!(permanently_banned(&eng));
}
