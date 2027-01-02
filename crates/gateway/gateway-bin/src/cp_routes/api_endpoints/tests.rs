use super::*;
use crate::cp_routes::integration_v1::tests::{dispatch_store, test_pg_url};

#[tokio::test]
async fn max_concurrency_accepts_only_integers_in_range() {
    assert_eq!(parse_max_concurrency(&json!({})).unwrap(), None);
    for ok in [1, 2, 20, 1024] {
        let body = json!({ "max_concurrency": ok });
        assert_eq!(parse_max_concurrency(&body).unwrap(), Some(ok));
    }
    for bad in [
        json!(0),
        json!(-1),
        json!(1025),
        json!(i64::MAX),
        json!(2.5),
        json!("5"),
        json!(true),
        Value::Null,
    ] {
        let res = parse_max_concurrency(&json!({ "max_concurrency": bad })).unwrap_err();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{bad}");
        let bytes = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "invalid_max_concurrency", "{bad}");
    }
}

#[test]
fn channel_key_view_hides_proxy_credentials() {
    for (raw, want) in [
        ("http://u:p@h:1", "http://h:1"),
        ("socks5://u:p/w@h:1/x?y", "socks5://h:1"),
        ("u:p@h:1", "h:1"),
        ("http://h:1", "http://h:1"),
        ("", ""),
    ] {
        assert_eq!(redact_proxy_url(raw), want);
    }
    let echoed = "Incorrect API key provided: sk-fake-12345".to_owned();
    assert_eq!(
        hide_key(echoed, "sk-fake-12345"),
        "Incorrect API key provided: ••••"
    );
}

#[tokio::test]
async fn max_concurrency_round_trips_through_the_store_and_public_view() {
    let Some(url) = test_pg_url() else { return };
    let (store, pool, cleanup) = dispatch_store(&url, "ep_cap").await;
    pool.get()
            .await
            .unwrap()
            .batch_execute(
                "INSERT INTO api_endpoints (id, name, base_url) VALUES ('ep_old', 'old', 'http://a.test')",
            )
            .await
            .unwrap();
    let repo = store.api_endpoints();
    let old = repo.get_hydrated("ep_old").await.unwrap().unwrap();
    assert_eq!(public_endpoint_view(&old, false)["max_concurrency"], 20);

    let mut rec = ApiEndpointRecord {
        id: "ep_new".into(),
        max_concurrency: 7,
        ..old
    };
    let created = repo.insert_endpoint(&rec).await.unwrap();
    assert_eq!(created.value().max_concurrency, 7);
    rec.max_concurrency = 9;
    let _ = repo.update_endpoint(&rec).await.unwrap();
    let mut saved = repo.get_hydrated("ep_new").await.unwrap().unwrap();
    assert_eq!(public_endpoint_view(&saved, false)["max_concurrency"], 9);
    saved.name = "renamed".into();
    let _ = repo.update_endpoint(&saved).await.unwrap();
    let caps: Vec<(String, i32)> = repo
        .list_hydrated()
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.name, e.max_concurrency))
        .collect();
    assert!(caps.contains(&("renamed".into(), 9)), "{caps:?}");
    assert!(caps.contains(&("old".into(), 20)), "{caps:?}");
    cleanup.await;
}

#[tokio::test]
async fn key_proxy_writes_and_lookups_follow_the_request_rule() {
    let Some(url) = test_pg_url() else { return };
    let (store, pool, cleanup) = dispatch_store(&url, "ep_key_proxy").await;
    pool.get()
            .await
            .unwrap()
            .batch_execute(
                "INSERT INTO proxies (id, protocol, host, port, username, password, status, enabled, deleted_at) VALUES
                    ('px-a', 'http', '10.0.0.1', 8001, 'user', 'secret', 'dead', 1, NULL),
                    ('px-off', 'http', '10.0.0.2', 8002, NULL, NULL, 'healthy', 0, NULL),
                    ('px-soft', 'http', '10.0.0.3', 8003, NULL, NULL, 'healthy', 1, '2026-12-01T00:00:00Z'),
                    ('px-local', 'local', 'local', 0, NULL, NULL, 'healthy', 1, NULL)
                 ON CONFLICT (id) DO NOTHING;
                 INSERT INTO api_endpoints (id, name, base_url) VALUES ('ep_1', 'one', 'http://a.test');
                 INSERT INTO api_endpoint_keys (id, endpoint_id, api_key, proxy_url, proxy_id, created_at)
                 VALUES ('ek_1', 'ep_1', 'sk-fake-1', 'http://user:secret@10.0.0.9:9', 'px-a', '01');",
            )
            .await
            .unwrap();

    let a = "http://user:secret@10.0.0.1:8001";
    for (id, custom, want) in [
        ("px-a", "http://10.0.0.9:9", Ok(a)),
        ("px-local", "", Ok("")),
        ("", "http://10.0.0.9:9", Ok("http://10.0.0.9:9")),
        ("", "", Ok("")),
        ("px-off", "", Err("proxy_disabled")),
        ("px-soft", "", Err("proxy_not_found")),
        ("px-gone", "http://10.0.0.9:9", Err("proxy_not_found")),
    ] {
        let got = channel_proxy_url(&store, id, custom).await;
        let got = got
            .as_deref()
            .map(|u| u.trim_end_matches('/'))
            .map_err(|e| e.1);
        assert_eq!(got, want, "{id:?} {custom:?}");
    }

    let some = |id: &str, url: &str| (Some(id.to_owned()), Some(url.to_owned()));
    for (body, want) in [
        (json!({ "disabled": true }), (None, None)),
        (
            json!({ "proxy_id": "px-a" }),
            some("px-a", &format!("{a}/")),
        ),
        (json!({ "proxy_id": "" }), some("", "")),
        (json!({ "proxy_id": null }), some("", "")),
        (json!({ "proxy_url": "http://h:1" }), some("", "http://h:1")),
    ] {
        let got = key_proxy_from_body(&store, &body).await.unwrap();
        assert_eq!(got, want, "{body}");
    }
    assert!(
        key_proxy_from_body(&store, &json!({ "proxy_id": "px-gone" }))
            .await
            .is_err()
    );

    let mut ep = store
        .api_endpoints()
        .get_hydrated("ep_1")
        .await
        .unwrap()
        .unwrap();
    let view = public_endpoint_view(&ep, true);
    assert_eq!(view["api_key_entries"][0]["proxy_url"], "http://10.0.0.9:9");
    ep.models = parse_models_input(
        &ep.id,
        &[
            json!({"name":"custom", "alias":"deepseek-chat"}),
            json!({"name":"unknown"}),
        ],
    );
    let prices = gateway_upstream::PriceCatalog::new();
    prices.update_from_settings_json(
        Some(&json!({"openai/deepseek-chat":{"input":1,"output":2,"cache_read":0.1}})),
        None,
    );
    let models = |ep: &ApiEndpointRecord| {
        model_view(ep, "2026-12-26T00:00:00Z", |id| {
            let hit = prices.resolve_price(id, 0)?;
            Some(
                json!({"id":hit.id, "platform":hit.platform, "source":hit.source, "price":hit.price}),
            )
        })
    };
    let result = models(&ep);
    assert_eq!(result["available"], true);
    assert_eq!(result["models"][0]["pricing"]["effective"]["output"], 2.0);
    assert_eq!(result["models"][0]["pricing"]["source"], "override");
    assert!(result["models"][1]["pricing"].is_null());
    ep.prefix = "relay".into();
    let prefixed = models(&ep);
    assert_eq!(
        prefixed["models"][0]["pricing"],
        result["models"][0]["pricing"]
    );
    assert_eq!(prefixed["models"][0]["pricing"]["id"], "deepseek-chat");
    assert!(prefixed["models"][1]["pricing"].is_null());
    for key in ["api_key_entries", "headers", "base_url", "supplier"] {
        assert!(result.get(key).is_none());
    }
    ep.api_key_entries[0].cooldown_until = Some("2026-12-27T00:00:00Z".into());
    assert_eq!(models(&ep)["available"], false);
    ep.disable_cooling = true;
    assert_eq!(models(&ep)["available"], true);
    ep.disabled = true;
    assert_eq!(models(&ep)["available"], false);
    cleanup.await;
}
