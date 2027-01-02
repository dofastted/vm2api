use super::*;

fn parse_open_hint_from_unified(unified: &Value, key: &str, now_ms: i64) -> Option<(f64, i64)> {
    let win = unified
        .get("headers")
        .and_then(|h| h.get(key))
        .filter(|v| truthy(v))
        .or_else(|| unified.get(key).filter(|v| truthy(v)))?;
    let reset_ms = vm2_sched_helpers::dataplane::window::parse_reset_ms(win.get("reset"));
    if !reset_ms.is_finite() || (reset_ms.trunc() as i64) <= now_ms {
        return None;
    }
    let ratio = vm2_sched_helpers::dataplane::window::to_percent_used(win.get("utilization"))
        .map(|p| (p / 100.0).clamp(0.0, 1.0))
        .unwrap_or(0.0);
    Some((ratio, reset_ms.trunc() as i64))
}

fn parse_open_hint_from_codex(
    pct: Option<f64>,
    reset_at: Option<&str>,
    now_ms: i64,
) -> Option<(f64, i64)> {
    let reset_ms = parse_iso_ms_opt(reset_at)?;
    if reset_ms <= now_ms {
        return None;
    }
    let ratio = pct
        .filter(|v| v.is_finite())
        .map(|p| (p / 100.0).clamp(0.0, 1.0))
        .unwrap_or(0.0);
    Some((ratio, reset_ms))
}

fn vm_is_codex_mirror(vm: &vm2_store::repos::vms::VmMirror) -> bool {
    vm.vm.as_ref().is_some_and(|v| {
        v.get("platform")
            .and_then(Value::as_str)
            .is_some_and(|p| p.eq_ignore_ascii_case("openai"))
            || v.get("codex").is_some_and(Value::is_object)
    })
}

fn vm_is_explicitly_unbound(vm: &vm2_store::repos::vms::VmMirror, is_codex: bool) -> bool {
    let Some(doc) = vm.vm.as_ref() else {
        return false;
    };
    let section = if is_codex {
        doc.get("codex")
    } else {
        doc.get("claude")
    };
    let Some(sec) = section.and_then(Value::as_object) else {
        return false;
    };
    sec.get("has_access") == Some(&Value::Bool(false))
        && sec
            .get("access_token")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
}

fn lc_owned_by_another(row_owner: Option<&str>, slot_owner: Option<&str>) -> bool {
    let row = clean_opt(row_owner);
    row.is_some() && row != clean_opt(slot_owner)
}

/// Ignore `owner_changed` predating `vm.created_at` (belongs to a deleted slot with a reused ID).
pub(super) fn effective_owner_since_ms(
    owner_change_iso: Option<&str>,
    vm: Option<&vm2_store::repos::vms::VmMirror>,
) -> Option<i64> {
    let changed_ms = parse_iso_ms_opt(owner_change_iso)?;
    let created_ms = vm.and_then(|v| {
        parse_iso_ms_opt(v.created_at.as_deref()).or_else(|| {
            parse_iso_ms_opt(
                v.vm.as_ref()
                    .and_then(|doc| doc.get("created_at"))
                    .and_then(Value::as_str),
            )
        })
    });
    if created_ms.is_some_and(|c| changed_ms < c) {
        return None;
    }
    Some(changed_ms)
}

pub(super) fn build_claude_seal_target(
    acc: &vm2_store::repos::accounts::AccountRecord,
    vm: Option<&vm2_store::repos::vms::VmMirror>,
    lc: Option<&vm2_store::repos::credential_lifecycles::Lifecycle>,
    owner_since_ms: Option<i64>,
    now_ms: i64,
) -> Option<WindowSealTarget> {
    let slot_id = clean_opt(acc.vm_id.as_deref())?;
    let scoped = vm2_sched_helpers::claude::scoped_identity(&acc.account_id);
    let base_uuid = scoped.map(|(u, _)| u).unwrap_or(acc.account_id.as_str());
    let acc_org = clean_opt(acc.org_uuid.as_deref()).or_else(|| scoped.map(|(_, o)| o.to_owned()));
    let acc_email = clean_opt(acc.email.as_deref());
    let vm_acct = vm.and_then(|v| {
        clean_opt(v.account_uuid.as_deref()).or_else(|| {
            clean_opt(
                v.vm.as_ref()
                    .and_then(|doc| doc.pointer("/claude/account_uuid"))
                    .and_then(Value::as_str),
            )
        })
    });
    let vm_org = vm.and_then(|v| {
        clean_opt(v.org_uuid.as_deref()).or_else(|| {
            clean_opt(
                v.vm.as_ref()
                    .and_then(|doc| doc.pointer("/claude/org_uuid"))
                    .and_then(Value::as_str),
            )
        })
    });
    let vm_email = vm.and_then(|v| {
        clean_opt(
            v.vm.as_ref()
                .and_then(|doc| doc.pointer("/claude/email"))
                .and_then(Value::as_str),
        )
        .or_else(|| clean_opt(v.email.as_deref()))
    });
    if let Some(vm) = vm {
        if vm_is_codex_mirror(vm) || vm_is_explicitly_unbound(vm, false) {
            return None;
        }
        if let Some(ref expected) = vm_acct
            && base_uuid != expected.as_str()
            && acc.account_id != expected.as_str()
        {
            return None;
        }
        if let (Some(expected_org), Some(actual_org)) = (vm_org.as_deref(), acc_org.as_deref())
            && expected_org != actual_org
        {
            return None;
        }
        if vm_acct.is_none()
            && let (Some(expected_email), Some(actual_email)) =
                (vm_email.as_deref(), acc_email.as_deref())
            && !expected_email.eq_ignore_ascii_case(actual_email)
        {
            return None;
        }
    }
    let vm_owner = vm.and_then(|v| v.owner_user_id.as_deref());
    let active_lc = lc.filter(|l| {
        l.provider == "anthropic"
            && (vm.is_none() || !lc_owned_by_another(l.owner_user_id.as_deref(), vm_owner))
    });
    // Cross-check `active_lc` even when `vm` is present so a lagged `vms` mirror never seals
    // a stale account under a newly swapped credential's `credential_key`.
    if let Some(l) = active_lc {
        if let Some(ext) = clean_opt(l.external_account_id.as_deref())
            && base_uuid != ext.as_str()
            && acc.account_id != ext.as_str()
        {
            return None;
        }
        if let (Some(lc_email), Some(actual_email)) =
            (clean_opt(l.email.as_deref()), acc_email.as_deref())
            && !lc_email.eq_ignore_ascii_case(actual_email)
        {
            return None;
        }
    }
    let open_5h = parse_open_hint_from_unified(&acc.unified, "5h", now_ms);
    let open_7d = parse_open_hint_from_unified(&acc.unified, "7d", now_ms);
    let has_history = acc
        .window_history
        .as_object()
        .is_some_and(|m| !m.is_empty());
    if !has_history && open_5h.is_none() && open_7d.is_none() {
        return None;
    }
    let credential_key = active_lc
        .and_then(|l| clean_opt(Some(&l.credential_key)))
        .or_else(|| {
            vm_acct.as_deref().map(|u| {
                let u_base = vm2_sched_helpers::claude::scoped_identity(u)
                    .map(|(b, _)| b)
                    .unwrap_or(u);
                format!("anthropic:{u_base}")
            })
        })
        .or_else(|| {
            (!base_uuid.is_empty() && base_uuid != slot_id)
                .then(|| format!("anthropic:{base_uuid}"))
        })
        .or_else(|| {
            vm_email
                .as_ref()
                .or(acc_email.as_ref())
                .map(|e| format!("anthropic:email:{}", e.to_ascii_lowercase()))
        })
        .unwrap_or_else(|| format!("anthropic:slot:{slot_id}"));
    let owner_user_id = vm
        .and_then(|v| clean_opt(v.owner_user_id.as_deref()))
        .or_else(|| active_lc.and_then(|l| clean_opt(l.owner_user_id.as_deref())));
    let query_account_id = clean_opt(Some(base_uuid));
    Some(WindowSealTarget {
        slot_id,
        account_id: query_account_id,
        credential_key,
        provider: "anthropic".to_owned(),
        owner_user_id,
        lifecycle_id: active_lc.map(|l| l.lifecycle_id.clone()),
        loaded_at_ms: active_lc.and_then(|l| parse_iso_ms_opt(Some(&l.loaded_at))),
        owner_since_ms,
        window_history: acc.window_history.clone(),
        open_5h,
        open_7d,
    })
}

pub(super) fn build_codex_seal_target(
    rec: &vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord,
    vm: Option<&vm2_store::repos::vms::VmMirror>,
    lc: Option<&vm2_store::repos::credential_lifecycles::Lifecycle>,
    owner_since_ms: Option<i64>,
    now_ms: i64,
) -> Option<WindowSealTarget> {
    let slot_id = clean_opt(Some(&rec.vm_id))?;
    let rec_org = clean_opt(rec.chatgpt_account_id.as_deref());
    let rec_email = clean_opt(rec.email.as_deref());
    let vm_org = vm.and_then(|v| {
        clean_opt(
            v.vm.as_ref()
                .and_then(|doc| doc.pointer("/codex/chatgpt_account_id"))
                .and_then(Value::as_str),
        )
        .or_else(|| {
            clean_opt(
                v.vm.as_ref()
                    .and_then(|doc| doc.pointer("/codex/account_id"))
                    .and_then(Value::as_str),
            )
        })
        .or_else(|| clean_opt(v.org_uuid.as_deref()))
    });
    let vm_email = vm.and_then(|v| {
        clean_opt(
            v.vm.as_ref()
                .and_then(|doc| doc.pointer("/codex/email"))
                .and_then(Value::as_str),
        )
        .or_else(|| clean_opt(v.email.as_deref()))
    });
    if let Some(vm) = vm {
        if !vm_is_codex_mirror(vm) || vm_is_explicitly_unbound(vm, true) {
            return None;
        }
        if let (Some(expected_org), Some(actual_org)) = (vm_org.as_deref(), rec_org.as_deref())
            && expected_org != actual_org
        {
            return None;
        }
        if let (Some(expected_email), Some(actual_email)) =
            (vm_email.as_deref(), rec_email.as_deref())
            && !expected_email.eq_ignore_ascii_case(actual_email)
        {
            return None;
        }
    }
    let vm_owner = vm.and_then(|v| v.owner_user_id.as_deref());
    let active_lc = lc.filter(|l| {
        l.provider == "openai"
            && (vm.is_none() || !lc_owned_by_another(l.owner_user_id.as_deref(), vm_owner))
    });
    if let Some(l) = active_lc {
        if let (Some(lc_ext), Some(actual_org)) = (
            clean_opt(l.external_account_id.as_deref()),
            rec_org.as_deref(),
        ) && lc_ext != actual_org
        {
            return None;
        }
        if let (Some(lc_email), Some(actual_email)) =
            (clean_opt(l.email.as_deref()), rec_email.as_deref())
            && !lc_email.eq_ignore_ascii_case(actual_email)
        {
            return None;
        }
    }
    let open_5h = parse_open_hint_from_codex(rec.used_5h_pct, rec.reset_5h_at.as_deref(), now_ms);
    let open_7d = parse_open_hint_from_codex(rec.used_7d_pct, rec.reset_7d_at.as_deref(), now_ms);
    let window_history = rec.window_history.clone().unwrap_or(Value::Null);
    let has_history = window_history.as_object().is_some_and(|m| !m.is_empty());
    if !has_history && open_5h.is_none() && open_7d.is_none() {
        return None;
    }
    let org_id = rec_org.or(vm_org);
    let email = rec_email.or(vm_email);
    let credential_key = active_lc
        .and_then(|l| clean_opt(Some(&l.credential_key)))
        .or_else(|| org_id.as_ref().map(|o| format!("openai:{o}")))
        .or_else(|| {
            email
                .as_ref()
                .map(|e| format!("openai:email:{}", e.to_ascii_lowercase()))
        })
        .unwrap_or_else(|| format!("openai:slot:{slot_id}"));
    let owner_user_id = vm
        .and_then(|v| clean_opt(v.owner_user_id.as_deref()))
        .or_else(|| active_lc.and_then(|l| clean_opt(l.owner_user_id.as_deref())));
    Some(WindowSealTarget {
        slot_id,
        account_id: org_id,
        credential_key,
        provider: "openai".to_owned(),
        owner_user_id,
        lifecycle_id: active_lc.map(|l| l.lifecycle_id.clone()),
        loaded_at_ms: active_lc.and_then(|l| parse_iso_ms_opt(Some(&l.loaded_at))),
        owner_since_ms,
        window_history,
        open_5h,
        open_7d,
    })
}
