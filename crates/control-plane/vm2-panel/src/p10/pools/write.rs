use super::*;

pub(super) async fn pool_create(State(state): State<PanelState>, body: Body) -> Response {
    let (p7, d) = both_or_return!(state);
    let body = read_json_body_or_empty(body, 128 * 1024).await;
    let now = state.now();
    let run = async {
        let routing = d
            .routing
            .as_ref()
            .map(|r| (*r.current()).clone())
            .unwrap_or_else(|| json!({}));
        let normalized = validate_pool_input(&body, None, &routing)?;
        let all = all_pools(&p7.store).await?;
        let norm_v = Value::Object(normalized.clone());
        let tmp_id = normalized
            .get("id")
            .map(to_js_string)
            .unwrap_or_else(|| "__new__".into());
        let mut warnings = Vec::new();
        if let Some(fb) = normalized.get("fallback_pool_id").and_then(Value::as_str) {
            warnings.extend(validate_fallback_chain(&tmp_id, Some(fb), &norm_v, &all)?);
        }
        let ctx = build_live_ctx(&d, &p7.store, now).await?;
        let mut members = None;
        let confirm_legacy = body.get("confirm_legacy_persona_switch") == Some(&Value::Bool(true));
        if body.as_object().is_some_and(|o| o.contains_key("members")) {
            let list = normalize_member_list(body.get("members"), &ctx.vm_by_id, &ctx.ep_by_id)?;
            let mut target = norm_v.clone();
            target["id"] = json!(tmp_id);
            warnings.extend(evaluate_member_conflicts(
                &target,
                &list,
                &all,
                &ctx.vm_by_id,
                &ctx.routing,
            )?);
            warnings.extend(
                evaluate_pool_risk_guards(
                    &p7,
                    None,
                    &target,
                    &list,
                    &ctx.vm_by_id,
                    &ctx.routing,
                    now,
                    confirm_legacy,
                )
                .await?,
            );
            members = Some(list);
        }
        let repo = p7.store.scheduler_pools();
        let mut created = repo
            .insert(&normalized)
            .await?
            .publish(p7.store.cache().as_ref())
            .ok_or_else(|| bad("create_pool_failed", "insert returned no row"))?;
        if let Some(list) = members {
            let maps: Vec<Map<String, Value>> =
                list.iter().filter_map(|m| m.as_object().cloned()).collect();
            match repo.set_members(&created.id, &maps).await {
                Ok(c) => {
                    if let Some(p) = c.publish(p7.store.cache().as_ref()) {
                        created = p;
                    }
                }
                Err(e) => {
                    let _ = repo.remove(&created.id).await;
                    return Err(e.into());
                }
            }
        }
        let bound = bound_by_pool(&p7.store, &created.id).await?;
        let view = enrich_pool_view(&to_value(&created), bound, &ctx, d.pool_live.as_ref());
        Ok::<_, PoolErr>((view, warnings))
    };
    match run.await {
        Ok((view, warnings)) => {
            after_write(&d, "panel_pool_create").await;
            json(
                StatusCode::CREATED,
                &ok(json!({ "pool": view, "warnings": warnings })),
            )
        }
        Err(e) => pool_failure(&e, "create_pool_failed"),
    }
}

pub(super) async fn pool_patch(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let (p7, d) = both_or_return!(state);
    let Some(id) = seg(&meta, 4) else {
        return crate::response::internal_error();
    };
    let repo = p7.store.scheduler_pools();
    let existing = match repo.get(&id).await {
        Ok(Some(p)) => to_value(&p),
        Ok(None) => return pool_not_found(),
        Err(_) => return crate::response::internal_error(),
    };
    let body = read_json_body_or_empty(body, 128 * 1024).await;
    let now = state.now();
    let run = async {
        let next = validate_pool_input(&body, Some(&existing), &json!({}))?;
        let next_v = Value::Object(next.clone());
        let all = all_pools(&p7.store).await?;
        let changed = |k: &str| next_v.get(k) != existing.get(k);
        let mut warnings = Vec::new();
        if changed("fallback_pool_id")
            || changed("system_prompt_mode")
            || changed("allow_cross_prompt_fallback")
            || changed("provider_scope")
        {
            warnings.extend(validate_fallback_chain(
                &id,
                next.get("fallback_pool_id").and_then(Value::as_str),
                &next_v,
                &all,
            )?);
        }
        let ctx = build_live_ctx(&d, &p7.store, now).await?;
        // PATCH with members replaces the full list; validate conflicts and risk against the new list.
        let member_list = body
            .get("members")
            .map(|raw| normalize_member_list(Some(raw), &ctx.vm_by_id, &ctx.ep_by_id))
            .transpose()?;
        let confirm_legacy = body.get("confirm_legacy_persona_switch") == Some(&Value::Bool(true));
        if member_list.is_some()
            || changed("exclusive_members")
            || changed("system_prompt_mode")
            || changed("provider_scope")
            || changed("enabled")
            || changed("session_overflow_policy")
        {
            let members = member_list
                .as_ref()
                .or_else(|| existing.get("members").and_then(Value::as_array))
                .map(Vec::as_slice)
                .unwrap_or_default();
            let mut target = next_v.clone();
            target["id"] = json!(id);
            warnings.extend(evaluate_member_conflicts(
                &target,
                members,
                &all,
                &ctx.vm_by_id,
                &ctx.routing,
            )?);
            warnings.extend(
                evaluate_pool_risk_guards(
                    &p7,
                    Some(&existing),
                    &target,
                    members,
                    &ctx.vm_by_id,
                    &ctx.routing,
                    now,
                    confirm_legacy,
                )
                .await?,
            );
        }
        let updated = repo
            .update(&id, &next)
            .await?
            .publish(p7.store.cache().as_ref())
            .ok_or_else(|| PoolErr {
                status: None,
                code: "pool_not_found".into(),
                message: "分组池不存在".into(),
                conflicting_pools: None,
            })?;
        let mut updated = updated;
        if let Some(list) = member_list {
            let maps: Vec<Map<String, Value>> =
                list.iter().filter_map(|m| m.as_object().cloned()).collect();
            match repo.set_members(&id, &maps).await {
                Ok(c) => {
                    if let Some(p) = c.publish(p7.store.cache().as_ref()) {
                        updated = p;
                    }
                }
                Err(e) => {
                    // Roll back pool config if set_members fails.
                    let rollback = existing.as_object().cloned().unwrap_or_default();
                    let _ = repo.update(&id, &rollback).await;
                    return Err(e.into());
                }
            }
        }
        if let Ok(c) = p7.store.db().write().await {
            let _ = c
                .execute(
                    "UPDATE vm_pools SET name = $1, enabled = $2, updated_at = $3 WHERE id = $4",
                    &[
                        &updated.name,
                        &(updated.enabled as i32),
                        &updated.updated_at,
                        &id,
                    ],
                )
                .await;
        }
        let bound = bound_by_pool(&p7.store, &id).await?;
        let view = enrich_pool_view(&to_value(&updated), bound, &ctx, d.pool_live.as_ref());
        Ok::<_, PoolErr>((view, warnings))
    };
    match run.await {
        Ok((view, warnings)) => {
            after_write(&d, "panel_pool_update").await;
            json(
                StatusCode::OK,
                &ok(json!({ "pool": view, "warnings": warnings })),
            )
        }
        Err(e) => pool_failure(&e, "update_pool_failed"),
    }
}

pub(super) async fn pool_members(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let (p7, d) = both_or_return!(state);
    let Some(id) = seg(&meta, 4) else {
        return crate::response::internal_error();
    };
    let repo = p7.store.scheduler_pools();
    let existing = match repo.get(&id).await {
        Ok(Some(p)) => to_value(&p),
        Ok(None) => return pool_not_found(),
        Err(_) => return crate::response::internal_error(),
    };
    let body = read_json_body_or_empty(body, 256 * 1024).await;
    let now = state.now();
    let run = async {
        let ctx = build_live_ctx(&d, &p7.store, now).await?;
        let raw = if body.is_array() {
            Some(&body)
        } else {
            body.get("members")
        };
        let members = normalize_member_list(raw, &ctx.vm_by_id, &ctx.ep_by_id)?;
        let all = all_pools(&p7.store).await?;
        let confirm_legacy = body.get("confirm_legacy_persona_switch") == Some(&Value::Bool(true));
        let mut warnings =
            evaluate_member_conflicts(&existing, &members, &all, &ctx.vm_by_id, &ctx.routing)?;
        warnings.extend(
            evaluate_pool_risk_guards(
                &p7,
                Some(&existing),
                &existing,
                &members,
                &ctx.vm_by_id,
                &ctx.routing,
                now,
                confirm_legacy,
            )
            .await?,
        );
        let maps: Vec<Map<String, Value>> = members
            .iter()
            .filter_map(|m| m.as_object().cloned())
            .collect();
        let updated = repo
            .set_members(&id, &maps)
            .await?
            .publish(p7.store.cache().as_ref())
            .ok_or_else(|| PoolErr {
                status: None,
                code: "pool_not_found".into(),
                message: "分组池不存在".into(),
                conflicting_pools: None,
            })?;
        let bound = bound_by_pool(&p7.store, &id).await?;
        let view = enrich_pool_view(&to_value(&updated), bound, &ctx, d.pool_live.as_ref());
        Ok::<_, PoolErr>((view, warnings))
    };
    match run.await {
        Ok((view, warnings)) => {
            after_write(&d, "panel_pool_update").await;
            json(
                StatusCode::OK,
                &ok(json!({ "pool": view, "warnings": warnings })),
            )
        }
        Err(e) => pool_failure(&e, "update_members_failed"),
    }
}
