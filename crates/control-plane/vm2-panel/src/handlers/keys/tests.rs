use super::*;
use crate::auth::{AuthContext, AuthKind};
use crate::node_headers::NodeHeaders;
use crate::services::{NoSlots, PanelData};
use http_body_util::BodyExt as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use vm2_store::time::ManualClock;

#[test]
fn p1_list_owner_filter_matches_detail_for_each_scope() {
    for (kind, role) in [
        (AuthKind::Master, "admin"),
        (AuthKind::Integration, "user"),
        (AuthKind::Session, "user"),
        (AuthKind::Session, "admin"),
    ] {
        let mut auth = session_auth("actor", role, "u1");
        auth.kind = kind;
        for owner in [None, Some(""), Some(" u1 "), Some("u2"), Some("\u{feff}")] {
            for image_only in [false, true] {
                let rec = json!({"user_id":owner,"key_mode":if image_only {"image_only"} else {"standard"}});
                assert_eq!(
                    panel_owns_key(&auth, &rec),
                    panel_owns_row(&auth, image_only, owner)
                );
            }
        }
    }
}

#[test]
fn p1_bindings_keep_order_and_key_isolation() {
    let binding = |key: &str, pool: &str| vm2_store::repos::scheduler_pools::KeyPoolBinding {
        api_key_id: key.to_owned(),
        pool_id: pool.to_owned(),
        is_default: pool == "z",
        created_at: String::new(),
    };
    let rows = [binding("k1", "z"), binding("k2", "b"), binding("k1", "a")];
    let index = index_bindings(&rows);
    assert_eq!(index["k1"], vec![&rows[0], &rows[2]]);
    assert_eq!(index["k2"], vec![&rows[1]]);
    assert!(!index.contains_key("missing"));
}

#[tokio::test]
async fn p1_peer_write_and_reconnect_invalidate_key_list() {
    let data = make_panel_data(ManualClock::new(1_760_000_000_000));
    let auth = session_auth("alice", "user", "u1");
    let meta = meta_with("", None);
    let read = || {
        list_keys_with_loader(&data, &auth, &meta, |_, _, _| async {
            Ok(key_payload("key"))
        })
    };
    assert_eq!(read_res(read().await).await.1, "miss");
    let hub = data.store.cache();
    hub.apply_remote(r#"{"origin":"peer","prefixes":["dash:other:"]}"#);
    assert_eq!(read_res(read().await).await.1, "hit");
    hub.apply_remote(r#"{"origin":"peer","prefixes":["dash:panel:"]}"#);
    assert_eq!(read_res(read().await).await.1, "miss");
    hub.clear_all_local("redis_recovered");
    assert_eq!(read_res(read().await).await.1, "miss");
}

fn make_panel_data(clock: Arc<ManualClock>) -> PanelData {
    let pool = gateway_store::build_pg_pool("postgres://localhost/unused", 2).expect("pool");
    let store = vm2_store::Store::new(
        vm2_store::pool::Db::from_pool(pool),
        clock,
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    );
    PanelData::new(store, Arc::new(NoSlots))
}

fn session_auth(user: &str, role: &str, user_id: &str) -> AuthContext {
    AuthContext {
        scope: None,
        kind: AuthKind::Session,
        user: Some(user.to_owned()),
        role: Some(role.to_owned()),
        user_id: Some(user_id.to_owned()),
        vm_create_quota: Some(0.0),
        buyer_owner: None,
        token: String::new(),
    }
}

fn meta_with(search: &str, inm: Option<&str>) -> RequestMeta {
    let mut pairs = Vec::new();
    if let Some(etag) = inm {
        pairs.push(("if-none-match", etag));
    }
    RequestMeta {
        method: "GET".to_owned(),
        path: "/api/panel/api-keys".to_owned(),
        search: search.to_owned(),
        raw_url: format!("/api/panel/api-keys{search}"),
        headers: NodeHeaders::from_pairs(pairs),
        remote_addr: Some("127.0.0.1".to_owned()),
        encrypted: false,
    }
}

async fn read_res(res: Response) -> (StatusCode, String, String, Value) {
    let status = res.status();
    let cache_status = res
        .headers()
        .get("x-snapshot-cache")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let etag = res
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, cache_status, etag, body)
}

fn key_payload(tag: &str) -> Value {
    json!({ "ok": true, "total": 1, "active": 1, "keys": [{ "id": tag, "status": "active" }] })
}

#[tokio::test]
async fn p0_keys_stale_20_concurrent_returns_immediately_and_rebuilds_once() {
    let clock = ManualClock::new(1_760_000_000_000);
    let data = make_panel_data(clock.clone());
    let auth = session_auth("alice", "user", "u1");
    let meta = meta_with("", None);

    let (st, cs, etag_v1, body) = read_res(
        list_keys_with_loader(&data, &auth, &meta, |_, _, _| async {
            Ok(key_payload("v1"))
        })
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cs, "miss");
    assert_eq!(body["keys"][0]["id"], "v1");

    clock.advance(2_000);
    let meta_304 = meta_with("", Some(&etag_v1));
    let (st_304, cs_304, etag_304, body_304) = read_res(
        list_keys_with_loader(&data, &auth, &meta_304, |_, _, _| async {
            panic!("fresh hit must not call loader");
        })
        .await,
    )
    .await;
    assert_eq!(st_304, StatusCode::NOT_MODIFIED);
    assert_eq!(cs_304, "hit");
    assert_eq!(etag_304, etag_v1);
    assert_eq!(body_304, Value::Null);

    clock.advance(6_000); // age = 8_000ms
    let gate = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));

    let mut set = tokio::task::JoinSet::new();
    for _ in 0..20 {
        let data_i = data.clone();
        let auth_i = auth.clone();
        let meta_i = meta.clone();
        let gate_i = gate.clone();
        let started_i = started.clone();
        let calls_i = calls.clone();
        set.spawn(async move {
            list_keys_with_loader(&data_i, &auth_i, &meta_i, move |_, _, _| {
                let gate = gate_i.clone();
                let started = started_i.clone();
                let calls = calls_i.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    started.notify_waiters();
                    gate.notified().await;
                    Ok(key_payload("v2"))
                }
            })
            .await
        });
    }

    let responses = tokio::time::timeout(Duration::from_millis(500), async {
        let mut out = Vec::with_capacity(20);
        while let Some(res) = set.join_next().await {
            out.push(read_res(res.expect("task panic")).await);
        }
        out
    })
    .await
    .expect("20 stale requests must return immediately without blocking on loader");

    assert_eq!(responses.len(), 20);
    for (st, cs, etag, body) in responses {
        assert_eq!(st, StatusCode::OK);
        assert_eq!(cs, "stale");
        assert_eq!(etag, etag_v1);
        assert_eq!(body["keys"][0]["id"], "v1");
    }

    if calls.load(Ordering::SeqCst) == 0 {
        tokio::time::timeout(Duration::from_millis(500), started.notified())
            .await
            .expect("background rebuild must start");
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "20 concurrent stale requests must trigger exactly 1 background rebuild"
    );

    gate.notify_waiters();
    for _ in 0..50 {
        if data.key_list_cache.refreshing_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(data.key_list_cache.refreshing_count(), 0);
    let (_, cs_next, _, body_next) = read_res(
        list_keys_with_loader(&data, &auth, &meta, |_, _, _| async {
            Ok(key_payload("unexpected"))
        })
        .await,
    )
    .await;
    assert_eq!(cs_next, "hit");
    assert_eq!(body_next["keys"][0]["id"], "v2");
}

#[tokio::test]
async fn p0_keys_stale_background_cannot_overwrite_mutation_bypass_or_other_user() {
    let clock = ManualClock::new(1_760_000_000_000);
    let data = make_panel_data(clock.clone());
    let user_a = session_auth("alice", "user", "u-a");
    let user_b = session_auth("bob", "user", "u-b");
    let admin = session_auth("admin", "admin", "u-admin");
    let delegated = AuthContext::integration();
    let master = AuthContext::master();
    let meta = meta_with("", None);
    let meta_bypass = meta_with("?refresh=1", None);

    let _ = list_keys_with_loader(&data, &user_a, &meta, |_, _, _| async {
        Ok(key_payload("a-v1"))
    })
    .await;
    clock.advance(8_000); // stale

    let gate_mut = Arc::new(Notify::new());
    let started_mut = Arc::new(Notify::new());
    let finished_mut = Arc::new(Notify::new());
    let (_, cs, _, body) = {
        let g = gate_mut.clone();
        let s = started_mut.clone();
        let f = finished_mut.clone();
        read_res(
            tokio::time::timeout(
                Duration::from_millis(500),
                list_keys_with_loader(&data, &user_a, &meta, move |_, _, _| {
                    let g = g.clone();
                    let s = s.clone();
                    let f = f.clone();
                    async move {
                        s.notify_one();
                        g.notified().await;
                        f.notify_one();
                        Ok(key_payload("a-stale-old"))
                    }
                }),
            )
            .await
            .expect("stale request must not block"),
        )
        .await
    };
    assert_eq!(cs, "stale");
    assert_eq!(body["keys"][0]["id"], "a-v1");
    let _ = tokio::time::timeout(Duration::from_millis(500), started_mut.notified()).await;

    data.key_list_cache.invalidate_namespace("panel");
    let (_, cs_v2, _, body_v2) = read_res(
        list_keys_with_loader(&data, &user_a, &meta, |_, _, _| async {
            Ok(key_payload("a-v2-after-write"))
        })
        .await,
    )
    .await;
    assert_eq!(cs_v2, "miss");
    assert_eq!(body_v2["keys"][0]["id"], "a-v2-after-write");

    gate_mut.notify_waiters();
    let _ = tokio::time::timeout(Duration::from_millis(500), finished_mut.notified()).await;
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (_, cs_after, _, body_after) = read_res(
        list_keys_with_loader(&data, &user_a, &meta, |_, _, _| async {
            panic!("cached v2 should still be fresh");
        })
        .await,
    )
    .await;
    assert_eq!(cs_after, "hit");
    assert_eq!(
        body_after["keys"][0]["id"], "a-v2-after-write",
        "old background refresh must not overwrite post-mutation value"
    );

    clock.advance(8_000); // stale again
    let gate_byp = Arc::new(Notify::new());
    let started_byp = Arc::new(Notify::new());
    let finished_byp = Arc::new(Notify::new());
    let (_, cs_s2, _, _) = {
        let g = gate_byp.clone();
        let s = started_byp.clone();
        let f = finished_byp.clone();
        read_res(
            tokio::time::timeout(
                Duration::from_millis(500),
                list_keys_with_loader(&data, &user_a, &meta, move |_, _, _| {
                    let g = g.clone();
                    let s = s.clone();
                    let f = f.clone();
                    async move {
                        s.notify_one();
                        g.notified().await;
                        f.notify_one();
                        Ok(key_payload("a-stale-before-bypass"))
                    }
                }),
            )
            .await
            .expect("stale request must not block"),
        )
        .await
    };
    assert_eq!(cs_s2, "stale");
    let _ = tokio::time::timeout(Duration::from_millis(500), started_byp.notified()).await;

    let (_, cs_byp, _, body_byp) = read_res(
        list_keys_with_loader(&data, &user_a, &meta_bypass, |_, _, _| async {
            Ok(key_payload("a-v3-bypass"))
        })
        .await,
    )
    .await;
    assert_eq!(cs_byp, "bypass");
    assert_eq!(body_byp["keys"][0]["id"], "a-v3-bypass");

    gate_byp.notify_waiters();
    let _ = tokio::time::timeout(Duration::from_millis(500), finished_byp.notified()).await;
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (_, cs_post_byp, _, body_post_byp) = read_res(
        list_keys_with_loader(&data, &user_a, &meta, |_, _, _| async {
            panic!("bypassed v3 should still be fresh");
        })
        .await,
    )
    .await;
    assert_eq!(cs_post_byp, "hit");
    assert_eq!(
        body_post_byp["keys"][0]["id"], "a-v3-bypass",
        "old background refresh must not overwrite forced refresh=1 value"
    );

    clock.advance(8_000); // user_a becomes stale
    let gate_usr = Arc::new(Notify::new());
    let started_usr = Arc::new(Notify::new());
    let finished_usr = Arc::new(Notify::new());
    let _ = {
        let g = gate_usr.clone();
        let s = started_usr.clone();
        let f = finished_usr.clone();
        tokio::time::timeout(
            Duration::from_millis(500),
            list_keys_with_loader(&data, &user_a, &meta, move |_, _, _| {
                let g = g.clone();
                let s = s.clone();
                let f = f.clone();
                async move {
                    s.notify_one();
                    g.notified().await;
                    f.notify_one();
                    Ok(key_payload("a-v4-stale"))
                }
            }),
        )
        .await
        .expect("stale request must not block")
    };
    let _ = tokio::time::timeout(Duration::from_millis(500), started_usr.notified()).await;

    let (_, cs_b, _, body_b) = read_res(
        list_keys_with_loader(&data, &user_b, &meta, |_, _, _| async {
            Ok(key_payload("b-v1"))
        })
        .await,
    )
    .await;
    assert_eq!(cs_b, "miss");
    assert_eq!(body_b["keys"][0]["id"], "b-v1");

    let meta_owner = meta_with("?owner_id=u-b", None);
    let (_, cs_adm_f, _, body_adm_f) = read_res(
        list_keys_with_loader(&data, &admin, &meta_owner, |_, _, f| async move {
            assert_eq!(f.as_deref(), Some("u-b"));
            Ok(key_payload("admin-filter-ub"))
        })
        .await,
    )
    .await;
    assert_eq!(cs_adm_f, "miss");
    assert_eq!(body_adm_f["keys"][0]["id"], "admin-filter-ub");

    let (_, cs_del, _, body_del) = read_res(
        list_keys_with_loader(&data, &delegated, &meta, |_, _, _| async {
            Ok(key_payload("delegated-all"))
        })
        .await,
    )
    .await;
    assert_eq!(cs_del, "miss");
    assert_eq!(body_del["keys"][0]["id"], "delegated-all");

    let (_, cs_mas, _, body_mas) = read_res(
        list_keys_with_loader(&data, &master, &meta, |_, _, _| async {
            Ok(key_payload("master-unowned"))
        })
        .await,
    )
    .await;
    assert_eq!(cs_mas, "miss");
    assert_eq!(body_mas["keys"][0]["id"], "master-unowned");

    gate_usr.notify_waiters();
    let _ = tokio::time::timeout(Duration::from_millis(500), finished_usr.notified()).await;
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (_, cs_b2, _, body_b2) = read_res(
        list_keys_with_loader(&data, &user_b, &meta, |_, _, _| async {
            panic!("user_b entry must stay cached and isolated");
        })
        .await,
    )
    .await;
    assert_eq!(cs_b2, "hit");
    assert_eq!(body_b2["keys"][0]["id"], "b-v1");
}

mod pg;
