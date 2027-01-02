use super::*;

pub(super) async fn pool_presets_reset(State(state): State<PanelState>) -> Response {
    let (p7, d) = both_or_return!(state);
    let now_ms = state.now();
    let now_iso = p7.store.now_iso();
    struct PresetDef {
        id: &'static str,
        slug: &'static str,
        name: &'static str,
        sort_order: i32,
        provider_scope: &'static str,
        system_prompt_mode: &'static str,
        system_prompt_preset: &'static str,
        prompt_mask_mode: &'static str,
        description: &'static str,
    }
    const PRESETS: [PresetDef; 3] = [
        PresetDef {
            id: "preset_anthropic_official_minimal",
            slug: "anthropic-official-minimal",
            name: "官方最简提示词池",
            sort_order: 10,
            provider_scope: "anthropic",
            system_prompt_mode: "official",
            system_prompt_preset: "official",
            prompt_mask_mode: "inherit",
            description: "官方最简提示词（Config 1，仅写入 Claude Code 身份句，池级锁定不受全局子开关影响）",
        },
        PresetDef {
            id: "preset_anthropic_official_full",
            slug: "anthropic-official-full",
            name: "完整官方提示词池",
            sort_order: 20,
            provider_scope: "anthropic",
            system_prompt_mode: "official",
            system_prompt_preset: "official_full",
            prompt_mask_mode: "inherit",
            description: "完整官方提示词（Config 2，含 core_prompt + behavior_guidance + environment，按模型自动匹配 5.5 Lean / 4.x Full）",
        },
        PresetDef {
            id: "preset_anthropic_zero_inject",
            slug: "anthropic-zero-inject",
            name: "零注入池",
            sort_order: 30,
            provider_scope: "anthropic",
            system_prompt_mode: "zero_inject",
            system_prompt_preset: "official_full",
            prompt_mask_mode: "inherit",
            description: "0 注入模式（不注入系统提示词块，原样透传调用方业务 system；可搭配一键选旧模型 <5-5）",
        },
    ];
    let run = async {
        let mut created = 0u64;
        let mut restored = 0u64;
        let client = p7.store.db().write().await?;
        let existing_rows = client
            .query("SELECT id, slug, name FROM scheduler_pools", &[])
            .await
            .map_err(StoreError::from)?;
        let mut existing_ids: HashSet<String> = HashSet::new();
        let mut used_slugs: HashSet<String> = HashSet::new();
        let mut used_names: HashSet<String> = HashSet::new();
        for r in existing_rows {
            let id: String = r.get("id");
            let slug: String = r.get("slug");
            let name: String = r.get("name");
            existing_ids.insert(id);
            used_slugs.insert(slug.to_ascii_lowercase());
            used_names.insert(name.to_ascii_lowercase());
        }
        let alloc_unique = |base: &str, used: &mut HashSet<String>, suffix: &str| -> String {
            let mut cand = base.to_owned();
            if !used.contains(&cand.to_ascii_lowercase()) {
                used.insert(cand.to_ascii_lowercase());
                return cand;
            }
            cand = format!("{base}-{suffix}");
            let mut idx = 2usize;
            while used.contains(&cand.to_ascii_lowercase()) {
                cand = format!("{base}-{suffix}-{idx}");
                idx += 1;
            }
            used.insert(cand.to_ascii_lowercase());
            cand
        };
        let mut seeded_ids: Vec<String> = Vec::new();
        for p in &PRESETS {
            if !existing_ids.contains(p.id) {
                let slug = alloc_unique(p.slug, &mut used_slugs, p.id);
                let name = alloc_unique(p.name, &mut used_names, p.id);
                let n_ins = client
                    .execute(
                        "INSERT INTO scheduler_pools (
                           id, slug, name, description, enabled, provider_scope, sort_order,
                           intra_tier_strategy, system_prompt_mode, system_prompt_preset, system_prompt_text,
                           allowed_models_json, prompt_mask_mode, created_at, updated_at
                         ) VALUES ($1, $2, $3, $4, 1, $5, $6, 'inherit', $7, $8, '', '[]', $9, $10, $11)
                         ON CONFLICT (id) DO NOTHING",
                        &[
                            &p.id,
                            &slug,
                            &name,
                            &p.description,
                            &p.provider_scope,
                            &p.sort_order,
                            &p.system_prompt_mode,
                            &p.system_prompt_preset,
                            &p.prompt_mask_mode,
                            &now_iso,
                            &now_iso,
                        ],
                    )
                    .await
                    .map_err(StoreError::from)?;
                if n_ins > 0 {
                    created += 1;
                    existing_ids.insert(p.id.to_owned());
                }
            } else {
                let n_upd = client
                    .execute(
                        "UPDATE scheduler_pools SET
                           provider_scope = $1,
                           system_prompt_mode = $2,
                           system_prompt_preset = $3,
                           system_prompt_text = '',
                           enabled = 1,
                           config_version = config_version + 1,
                           updated_at = $4
                         WHERE id = $5",
                        &[
                            &p.provider_scope,
                            &p.system_prompt_mode,
                            &p.system_prompt_preset,
                            &now_iso,
                            &p.id,
                        ],
                    )
                    .await
                    .map_err(StoreError::from)?;
                if n_upd > 0 {
                    restored += 1;
                }
            }
            seeded_ids.push(p.id.to_owned());
        }
        let seed_doc = json!({ "seeded_ids": seeded_ids, "updated_at": now_iso }).to_string();
        let _ = client
            .execute(
                "INSERT INTO settings (key, value, updated_at)
                 VALUES ('scheduler_default_anthropic_pools_seeded_v1', $1, $2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                &[&seed_doc, &now_iso],
            )
            .await;
        drop(client);

        let repo = p7.store.scheduler_pools();
        let ctx = build_live_ctx(&d, &p7.store, now_ms).await?;
        let all_bound = repo.list_all_bound_key_summaries().await?;
        let mut by_pool: HashMap<String, Vec<Value>> = HashMap::new();
        for b in all_bound {
            by_pool
                .entry(b.pool_id.clone())
                .or_default()
                .push(serde_json::to_value(&b).unwrap_or(Value::Null));
        }
        let mut pools = Vec::new();
        for p in &PRESETS {
            if let Some(row) = repo.get(p.id).await? {
                let bound = by_pool.remove(p.id).unwrap_or_default();
                pools.push(enrich_pool_view(
                    &to_value(&row),
                    bound,
                    &ctx,
                    d.pool_live.as_ref(),
                ));
            }
        }
        Ok::<_, PoolErr>((created, restored, pools))
    };
    match run.await {
        Ok((created, restored, pools)) => {
            after_write(&d, "panel_pool_presets_reset").await;
            json(
                StatusCode::OK,
                &ok(json!({ "created": created, "restored": restored, "pools": pools })),
            )
        }
        Err(e) => pool_failure(&e, "reset_preset_pools_failed"),
    }
}
