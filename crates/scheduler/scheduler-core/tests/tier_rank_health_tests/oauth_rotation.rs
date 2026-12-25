//! A data-plane `auth_dead` lock whose attempt began before the slot's latest OAuth rotation
//! reports the access token that rotation replaced, not the credential now in use (#4740).
//! The scheduler must not install the hard lock for it, and must keep installing it for every
//! other observation.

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

/// The control plane reports when the slot's credential last rotated.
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

/// What the gateway writes when upstream rejects the slot's credential, from an attempt that
/// began at `attempt_started_at_ms`.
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

/// The incident shape: the attempt started, the credential rotated, then the attempt's 401
/// arrived. The node stays schedulable.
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

/// Only the lock is withheld: quota readings in the same update still apply.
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

/// An attempt that began at or after the rotation carries the current credential: it locks.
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

/// A gateway that does not stamp the attempt keeps the previous behaviour.
pub(super) fn auth_dead_without_an_attempt_start_time_locks() {
    let clock = Arc::new(ManualClock::new(ROTATED_AT + 1_000));
    let eng = engine(clock);
    rotation(&eng, TelemetrySource::ControlPlane, ROTATED_AT);
    auth_dead(&eng, TelemetrySource::DataPlane, "auth_dead", None);

    assert_eq!(node_state(&eng), (LOCKED.0, LOCKED.1.map(str::to_owned)));
}

/// A rotation the control plane never reported cannot excuse a lock.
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

/// The data plane cannot vouch for a rotation itself.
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

/// A rotation timestamp ahead of the scheduler clock is not trusted.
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

/// Only `auth_dead` is about the token; every other hard reason still locks.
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

/// The exemption is for the data plane's observation only.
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

/// A withheld observation never lifts a lock that is already installed.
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

/// A stale attempt in flight never shields the current credential: each 401 is judged by its
/// own attempt's start time, so the next attempt's 401 locks the node.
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

/// What the gateway reports when a lease's attempt ends with a 401 whose body says the access
/// token was revoked: the same text the incident carried, which classifies as a permanent ban.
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

/// The release path of the incident: the lease began before the rotation, so its 401 must not
/// ban the node.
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

/// A lease that began at or after the rotation carries the current credential: it bans.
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

/// Without a reported rotation there is nothing to compare against: the 401 bans.
pub(super) async fn release_401_without_a_reported_rotation_bans() {
    let clock = Arc::new(ManualClock::new(T0));
    let eng = engine(clock.clone());
    let lease = eng.acquire(req("r1", "p1", "m", "s1")).await.unwrap();
    clock.set(ROTATED_AT + 1_000);
    release_revoked_401(&eng, &lease.lease_id);

    assert!(permanently_banned(&eng));
}

/// A stale lease in flight never shields the current credential: each 401 is judged by its own
/// lease, so the later lease's 401 bans the node.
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

/// Only a 401 is about the access token. A 403 account ban from a stale lease still bans.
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
