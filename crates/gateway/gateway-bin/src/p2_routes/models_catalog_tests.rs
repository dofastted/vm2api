use super::*;
use std::collections::BTreeMap;

fn make_endpoint(
    id: &str,
    base_url: &str,
    protocol: &str,
    prefix: Option<&str>,
    aliases: &[&str],
) -> Arc<gateway_store::ApiEndpointRecord> {
    let mut model_map = BTreeMap::new();
    let mut model_aliases = BTreeMap::new();
    for a in aliases {
        model_map.insert((*a).to_owned(), (*a).to_owned());
        model_aliases.insert((*a).to_owned(), vec![(*a).to_owned()]);
    }
    Arc::new(gateway_store::ApiEndpointRecord {
        id: CompactString::from(id),
        node_key: CompactString::from(format!("api_endpoint:{id}")),
        base_url: base_url.to_owned(),
        api_key: "sk-test".to_owned(),
        protocol: CompactString::from(protocol),
        proxy_url: None,
        headers: BTreeMap::new(),
        body_policy: None,
        model_map,
        enabled: true,
        api_key_entries: Vec::new(),
        disable_cooling: false,
        prefix: prefix.map(str::to_owned),
        model_aliases,
        max_concurrency: None,
    })
}

#[test]
fn api_endpoints_catalog_respects_prefix_force_prefix_and_official_only_expansion() {
    let gpt_policy = json!({
        "models": {
            "gpt-5.4": {
                "id": "gpt-5.4",
                "display_name": "GPT-5.4",
                "family": "codex",
                "enabled": true,
                "sort": 10,
                "expose_fast": true,
                "catalog": { "service_tiers": [{ "id": "priority", "name": "Priority" }] }
            },
            "gpt-5.4-mini": {
                "id": "gpt-5.4-mini",
                "display_name": "GPT-5.4 Mini",
                "family": "codex",
                "enabled": true,
                "sort": 20,
                "expose_fast": false
            }
        }
    });
    let (gpt_public, gpt_images) = build_gpt_public_and_image_models(&gpt_policy, &[]);
    let gpt_ids: Vec<&str> = gpt_public.iter().filter_map(|m| m["id"].as_str()).collect();
    assert_eq!(gpt_ids, vec!["gpt-5.4", "gpt-5.4-mini", "gpt-5.4-fast"]);
    assert!(gpt_images.iter().any(|m| m["id"] == "gpt-image-2.6-flare"));

    let claude = vec![json!({ "id": "claude-sonnet-4-6" })];
    let gemini = vec![json!({ "id": "gemini-2.5-flash" })];

    // Third-party OpenAI-protocol endpoint MUST NOT expand full GPT public models.
    let third_party = make_endpoint(
        "relay-1",
        "https://relay.example.com/v1",
        "openai",
        Some("acme"),
        &["deepseek-v3"],
    );
    let ids_unforced =
        model_ids_for_api_endpoint(&third_party, &claude, &gpt_public, &gemini, false);
    assert_eq!(ids_unforced, vec!["deepseek-v3", "acme/deepseek-v3"]);

    let ids_forced = model_ids_for_api_endpoint(&third_party, &claude, &gpt_public, &gemini, true);
    assert_eq!(ids_forced, vec!["acme/deepseek-v3"]);

    // Official OpenAI endpoint DOES expand full GPT public models (including -fast) with prefix.
    let official_openai = make_endpoint(
        "official-oai",
        "https://api.openai.com/v1",
        "openai",
        Some("oai"),
        &["o3-custom"],
    );
    let official_ids_forced =
        model_ids_for_api_endpoint(&official_openai, &claude, &gpt_public, &gemini, true);
    assert_eq!(
        official_ids_forced,
        vec![
            "oai/o3-custom",
            "oai/gpt-5.4",
            "oai/gpt-5.4-mini",
            "oai/gpt-5.4-fast",
        ]
    );

    // `build_api_endpoints_catalog` honors endpoint pins & merges for `backend === 'all'`.
    let eps = vec![third_party, official_openai];
    let pin = vec![CompactString::const_new("api_endpoint:relay-1")];
    let pinned_cat = build_api_endpoints_catalog(
        &eps,
        "all",
        Some(&pin),
        &claude,
        &gpt_public,
        &gemini,
        false,
    );
    let pinned_ids: Vec<&str> = pinned_cat.iter().filter_map(|m| m["id"].as_str()).collect();
    assert_eq!(pinned_ids, vec!["deepseek-v3", "acme/deepseek-v3"]);
}

#[test]
fn gpt_fast_alias_skips_codex_model_mapping_collisions() {
    let gpt_policy = json!({
        "models": {
            "gpt-5.4": {
                "id": "gpt-5.4",
                "display_name": "GPT-5.4",
                "family": "codex",
                "enabled": true,
                "sort": 10,
                "expose_fast": true,
                "catalog": { "service_tiers": [{ "id": "priority", "name": "Priority" }] }
            }
        }
    });
    let mappings = vec!["gpt-5.4-fast".to_owned()];
    let (gpt_public, _) = build_gpt_public_and_image_models(&gpt_policy, &mappings);
    let ids: Vec<&str> = gpt_public.iter().filter_map(|m| m["id"].as_str()).collect();
    assert_eq!(ids, vec!["gpt-5.4"]);
}

#[test]
fn default_claude_seed_models_advertise_image_and_multimodal_capabilities() {
    let models = super::models_catalog::default_claude_seed_models();
    for id in ["claude-opus-5-5", "claude-opus-5-6", "claude-sonnet-5-6"] {
        let row = models
            .iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("missing {id}"));
        assert_eq!(
            row["capabilities"]["image_input"]["supported"], true,
            "{id}"
        );
        assert_eq!(row["capabilities"]["pdf_input"]["supported"], true, "{id}");
        assert_eq!(
            row["capabilities"]["structured_outputs"]["supported"], true,
            "{id}"
        );
        assert_eq!(
            row["capabilities"]["context_management"]["supported"], true,
            "{id}"
        );
    }
    let haiku45 = models
        .iter()
        .find(|m| m["id"] == "claude-haiku-4-5")
        .expect("missing claude-haiku-4-5");
    assert_eq!(haiku45["capabilities"]["image_input"]["supported"], true);
    assert_eq!(
        haiku45["capabilities"]["context_management"]["supported"],
        false
    );
}
