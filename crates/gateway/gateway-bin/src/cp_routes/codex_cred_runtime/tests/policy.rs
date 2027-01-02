use super::*;
use crate::cp_routes::codex_catalog::IMAGE_TOOL_MODELS;

fn dummy_vm2_store() -> Vm2Store {
    let pool = gateway_store::build_pg_pool("postgres://127.0.0.1:1/nonexistent", 1)
        .expect("lazy deadpool");
    Vm2Store::new(
        vm2_store::pool::Db::from_pool(pool),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    )
}

#[tokio::test]
async fn gpt_policy_catalog_sync_keeps_cached_policy_if_pg_write_fails() {
    let store = dummy_vm2_store();
    store.db().pool(vm2_store::pool::PoolRole::Write).close();
    let (cache, _) = GptPolicyCache::from_stored(None, store, tokio::runtime::Handle::current());
    let before = cache.policy();
    let mut discovered = before.clone();
    discovered["models"]["gpt-catalog-sync-test"] = json!({ "enabled": true });
    let result = cache.persist_synced_policy(&discovered).await;
    assert!(result.is_err(), "closed PG pool must fail to write");
    assert_eq!(
        cache.policy(),
        before,
        "failed write must not replace cache"
    );
}

#[tokio::test]
async fn gpt_policy_cache_upgrades_legacy_gpt_image_1_and_preserves_gpt_image_2_toggles() {
    let legacy_only = json!({
        "version": 1,
        "seed_version": 3,
        "source": "codex",
        "platform": "openai",
        "models": {
            "gpt-5.4": { "id": "gpt-5.4", "enabled": true }
        },
        "image_tools": {
            "gpt-image-1.5": { "enabled": false },
            "gpt-image-1": { "enabled": true },
            "gpt-image-1-mini": { "enabled": false }
        }
    });
    let (cache, changed) = GptPolicyCache::from_stored(
        Some(legacy_only),
        dummy_vm2_store(),
        tokio::runtime::Handle::current(),
    );
    assert!(
        changed,
        "legacy gpt-image-1* policy must trigger normalization"
    );
    let policy = cache.policy();
    let tools_obj = policy["image_tools"].as_object().unwrap();
    assert_eq!(tools_obj.len(), IMAGE_TOOL_MODELS.len());
    assert!(!tools_obj.contains_key("gpt-image-1.5"));
    assert!(!tools_obj.contains_key("gpt-image-1"));
    assert!(!tools_obj.contains_key("gpt-image-1-mini"));
    for spec in IMAGE_TOOL_MODELS {
        assert_eq!(tools_obj[spec.id]["enabled"], json!(true));
    }
    let listed = cache.image_tools();
    let listed_arr = listed.as_array().unwrap();
    assert_eq!(listed_arr.len(), 5);
    assert_eq!(listed_arr[0]["id"], "gpt-image-2.6-flare");
    assert_eq!(listed_arr[4]["id"], "gpt-image-2");

    let partial = json!({
        "version": 1,
        "models": { "gpt-5.4": { "id": "gpt-5.4", "enabled": true } },
        "image_tools": {
            "gpt-image-1.5": { "enabled": false },
            "gpt-image-2": { "enabled": false }
        }
    });
    let (cache2, changed2) = GptPolicyCache::from_stored(
        Some(partial),
        dummy_vm2_store(),
        tokio::runtime::Handle::current(),
    );
    assert!(changed2);
    let tools2 = cache2.policy()["image_tools"].as_object().unwrap().clone();
    assert_eq!(tools2.len(), 5);
    assert_eq!(tools2["gpt-image-2"]["enabled"], json!(false));
    assert_eq!(tools2["gpt-image-2.6-flare"]["enabled"], json!(true));

    let (_, changed3) = GptPolicyCache::from_stored(
        Some(cache2.policy()),
        dummy_vm2_store(),
        tokio::runtime::Handle::current(),
    );
    assert!(!changed3);
}

#[tokio::test]
async fn gpt_policy_cache_save_policy_preserves_toggles_and_canonicalizes() {
    let (cache, _) =
        GptPolicyCache::from_stored(None, dummy_vm2_store(), tokio::runtime::Handle::current());

    let saved1 = cache.save_policy(&json!({
        "image_tools": {
            "gpt-image-2": { "enabled": false },
            "gpt-image-1.5": { "enabled": false }
        }
    }));
    let t1 = saved1["image_tools"].as_object().unwrap();
    assert_eq!(t1.len(), 5);
    assert_eq!(t1["gpt-image-2"]["enabled"], json!(false));
    assert_eq!(t1["gpt-image-2.6-flare"]["enabled"], json!(true));
    assert!(!t1.contains_key("gpt-image-1.5"));

    let saved2 = cache.save_policy(&json!({
        "image_tools": {
            "gpt-image-2.5-flare": { "enabled": false }
        }
    }));
    let t2 = saved2["image_tools"].as_object().unwrap();
    assert_eq!(t2["gpt-image-2"]["enabled"], json!(false));
    assert_eq!(t2["gpt-image-2.5-flare"]["enabled"], json!(false));
    assert_eq!(t2["gpt-image-2.6-flare"]["enabled"], json!(true));

    let saved3 = cache.save_policy(&json!({
        "models": { "gpt-5.4": { "enabled": true } }
    }));
    assert_eq!(
        saved3["image_tools"]["gpt-image-2"]["enabled"],
        json!(false)
    );
    assert_eq!(
        saved3["image_tools"]["gpt-image-2.5-flare"]["enabled"],
        json!(false)
    );

    let saved4 = cache.save_policy(&json!({
        "image_tools": {
            "gpt-image-2-2026-04-21": { "enabled": true }
        }
    }));
    let t4 = saved4["image_tools"].as_object().unwrap();
    assert_eq!(t4.len(), 5);
    assert_eq!(t4["gpt-image-2"]["enabled"], json!(true));
    assert!(!t4.contains_key("gpt-image-2-2026-04-21"));

    cache.replace_in_memory(json!({
        "version": 1,
        "source": "codex",
        "models": { "gpt-6.3-astra": { "id": "gpt-6.3-astra", "enabled": true } },
        "image_tools": { "gpt-image-1": { "enabled": false } }
    }));
    let listed = cache.image_tools();
    let arr = listed.as_array().unwrap();
    assert_eq!(arr.len(), 5);
    assert!(arr.iter().all(|item| item["enabled"] == json!(true)));
}
