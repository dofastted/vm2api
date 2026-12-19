use super::*;

fn boot(limit: u32) -> BootstrapRequest {
    let key = "claude_vm:A";
    BootstrapRequest {
        controller_epoch: "ep-1".into(),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            pools: vec![seat_test_pool("p", key, "A", 30, 60)],
            nodes: vec![seat_test_node(key, "A", 8, limit, Some(limit), Some(3))],
            ..Default::default()
        },
        ..Default::default()
    }
}

fn request(caller: &str, session: &str, parent: Option<&str>) -> AcquireRequest {
    let mut req = minimal_acquire_req("p", "claude-sonnet-4-6");
    req.api_key_scope.api_key_id = caller.into();
    req.request_id = format!("{caller}-{session}").into();
    req.session_id = session.into();
    req.parent_session_id = parent.map(Into::into);
    req
}

#[tokio::test]
async fn nonexistent_or_foreign_parent_cannot_share_a_seat() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(boot(1));
    engine
        .acquire(request("A", "R1", Some("Shared")))
        .await
        .unwrap();
    assert!(
        engine
            .acquire(request("A", "R2", Some("Shared")))
            .await
            .is_err()
    );
    assert!(engine.acquire(request("B", "C", Some("R1"))).await.is_err());
    let node = &engine.live_snapshot().nodes[0];
    assert_eq!((node.online_sessions, node.in_flight), (1, 1));
    assert!(node.sessions[0].is_primary);
    assert_eq!(node.sessions[0].subagents_running, 0);
}

#[tokio::test]
async fn grandchildren_charge_the_original_root() {
    for limit in [3, 1] {
        let engine = SchedulerEngine::new(EngineOptions::default());
        engine.bootstrap(boot(limit));
        let parent = engine.acquire(request("A", "P", None)).await.unwrap();
        if limit == 1 {
            engine.commit(scheduler_proto::CommitRequest { lease_id: parent.lease_id });
        }
        engine.acquire(request("A", "C", Some("P"))).await.unwrap();
        engine.acquire(request("A", "G", Some("C"))).await.unwrap();
        let node = &engine.live_snapshot().nodes[0];
        assert_eq!((node.online_sessions, node.in_flight), (1, 3));
        let root = node.sessions.iter().find(|s| s.is_primary).unwrap();
        assert_eq!((root.session_id.as_str(), root.subagents_running), ("P", 2));
    }
}

async fn turn(engine: &SchedulerEngine, req: AcquireRequest, outcome: ReleaseOutcome) -> NodeKey {
    let lease = engine.acquire(req).await.unwrap();
    assert!(engine.commit(scheduler_proto::CommitRequest { lease_id: lease.lease_id.clone() }).committed);
    assert!(engine.release(ReleaseRequest { lease_id: lease.lease_id, outcome, ..Default::default() }).released);
    lease.selected_node.node_key
}

fn restart(engine: &SchedulerEngine, mut boot: BootstrapRequest) -> SchedulerEngine {
    boot.active_sticky_bindings = engine.drain_persistence(DrainRequest::default()).unwrap().sticky_upserts;
    let next = SchedulerEngine::new(EngineOptions::default());
    next.bootstrap(boot);
    next
}

#[tokio::test]
async fn same_name_callers_drain_and_restart_independently() {
    for (outcome, held) in [(ReleaseOutcome::Ok, 2), (ReleaseOutcome::Aborted, 1)] {
        let engine = SchedulerEngine::new(EngineOptions::default());
        engine.bootstrap(boot(3));
        turn(&engine, request("A", "P", None), ReleaseOutcome::Ok).await;
        turn(&engine, request("B", "P", None), outcome).await;
        assert_eq!(engine.live_snapshot().nodes[0].held_sessions, held);
        assert_eq!(restart(&engine, boot(3)).live_snapshot().nodes[0].held_sessions, held);
    }
}

#[tokio::test]
async fn overloaded_turn_unbinds_only_its_caller() {
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(boot(3));
    for (caller, sid) in [("A", "Q"), ("A", "P"), ("B", "P")] {
        turn(&engine, request(caller, sid, None), ReleaseOutcome::Ok).await;
    }
    assert_eq!(engine.live_snapshot().nodes[0].held_sessions, 3);
    let mut req = request("B", "P", None);
    req.request_id = "overload".into();
    let lease = engine.acquire(req).await.unwrap();
    engine.release(ReleaseRequest {
        lease_id: lease.lease_id, outcome: ReleaseOutcome::Error, http_status: Some(529),
        error_class: Some(scheduler_proto::ErrorClass::Overloaded529), ..Default::default()
    });
    assert_eq!(engine.live_snapshot().nodes[0].held_sessions, 2);
    assert_eq!(restart(&engine, boot(3)).live_snapshot().nodes[0].held_sessions, 2);
}
