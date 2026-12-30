//! Gateway-independent helpers for AFO slot lifecycle and repair.

use serde_json::{Value, json};
use vm2_store::Store as Vm2Store;

fn now_ms() -> i64 {
    vm2_jscompat::time::now_millis() as i64
}

/// Pure DB query helper for P1-J (`slot_identities` + `credential_lifecycles`), directly testable
/// against PG18.
pub async fn query_account_of_slot(store: &Vm2Store, vm_id: &str) -> Result<Option<Value>, String> {
    let c = store
        .db()
        .heavy()
        .await
        .map_err(|e| format!("account_of_slot_db_connect_failed: {e}"))?;
    let id_row = c
        .query_opt(
            "SELECT provider, email FROM slot_identities \
             WHERE slot_id = $1 ORDER BY updated_at DESC LIMIT 1",
            &[&vm_id],
        )
        .await
        .map_err(|e| format!("account_of_slot_identities_query_failed: {e}"))?;
    let lc_row = c
        .query_opt(
            "SELECT provider, email, external_account_id FROM credential_lifecycles \
             WHERE slot_id = $1 ORDER BY updated_at DESC LIMIT 1",
            &[&vm_id],
        )
        .await
        .map_err(|e| format!("account_of_slot_lifecycles_query_failed: {e}"))?;

    let id_provider: Option<String> = id_row
        .as_ref()
        .and_then(|r| r.try_get("provider").ok().flatten());
    let id_email: Option<String> = id_row
        .as_ref()
        .and_then(|r| r.try_get("email").ok().flatten())
        .map(|s: String| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let lc_provider: Option<String> = lc_row
        .as_ref()
        .and_then(|r| r.try_get("provider").ok().flatten());
    let lc_email: Option<String> = lc_row
        .as_ref()
        .and_then(|r| r.try_get("email").ok().flatten())
        .map(|s: String| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let lc_ext_id: Option<String> = lc_row
        .as_ref()
        .and_then(|r| r.try_get("external_account_id").ok().flatten())
        .map(|s: String| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let email = id_email.or(lc_email);
    let account_uuid = lc_ext_id;
    let provider = id_provider
        .or(lc_provider)
        .unwrap_or_else(|| "anthropic".into());

    if email.is_some() || account_uuid.is_some() {
        return Ok(Some(json!({
            "provider": provider,
            "email": email,
            "account_uuid": account_uuid,
            "slot_id": vm_id,
            "at": vm2_store::jscompat_local::iso_from_ms(now_ms()),
        })));
    }
    Ok(None)
}

/// Decode `UsageProbe::probe_one` response (`{ ok: true, data: { ok, rate_limited, via, source, ... } }`)
/// matching `2.0.214-slot-lifecycle/vm/slot-judge.mjs:114` (P1-E).
pub fn decode_usage_probe_response(vm_id: &str, raw: &Value) -> Value {
    let status = raw.get("status").and_then(Value::as_u64);
    let body = raw.get("body").unwrap_or(raw);
    let inner = body.get("data").filter(|v| v.is_object());
    let outer_ok = status.is_none_or(|s| (200..300).contains(&s))
        && body.get("ok").and_then(Value::as_bool) != Some(false)
        && body.get("error").is_none_or(Value::is_null);

    if let Some(data) = inner {
        let rate_limited = data
            .get("rate_limited")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let usage_scope_missing = data
            .get("usage_scope_missing")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let via = data.get("via").and_then(Value::as_str).unwrap_or("");
        let source = data.get("source").and_then(Value::as_str).unwrap_or("");
        let via_lower = via.to_ascii_lowercase();
        let src_lower = source.to_ascii_lowercase();
        let passive_or_cached = via_lower == "passive-headers"
            || via_lower.contains("passive")
            || via_lower.contains("cache")
            || src_lower.contains("passive")
            || src_lower.contains("cache");
        let inner_ok = data.get("ok").and_then(Value::as_bool);
        let inner_err = data
            .get("error")
            .filter(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));
        let code = data
            .pointer("/error/code")
            .or_else(|| data.get("code"))
            .or_else(|| body.pointer("/error/code"))
            .or_else(|| body.get("code"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let err_msg = inner_err
            .and_then(|e| {
                e.as_str()
                    .map(str::to_owned)
                    .or_else(|| e.get("message").and_then(Value::as_str).map(str::to_owned))
            })
            .or_else(|| {
                body.pointer("/error/message")
                    .or_else(|| body.get("error"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });

        // Passive headers, cached windows, rate limits, or missing usage scope cannot prove
        // credential liveness (or death) -> classify as `inconclusive` (`slot-judge.mjs:114`).
        if rate_limited || usage_scope_missing || passive_or_cached {
            let reason_code = if rate_limited {
                "rate_limited"
            } else if usage_scope_missing {
                "usage_scope_missing"
            } else {
                "passive_or_cached"
            };
            return json!({
                "ok": false,
                "inconclusive": true,
                "status": status,
                "rate_limited": rate_limited,
                "via": via,
                "source": source,
                "code": code.unwrap_or_else(|| reason_code.to_owned()),
                "error": err_msg,
                "slot_id": vm_id,
            });
        }

        let ok = outer_ok && inner_ok == Some(true) && inner_err.is_none();
        let err_lower = err_msg.as_deref().unwrap_or("").to_ascii_lowercase();
        let transient_err = err_lower.contains("timeout")
            || err_lower.contains("timed out")
            || err_lower.contains("econnreset")
            || err_lower.contains("econnrefused")
            || err_lower.contains("network")
            || err_lower.contains("rate limit")
            || err_lower.contains("429")
            || err_lower.contains("502")
            || err_lower.contains("503")
            || err_lower.contains("504");
        let inconclusive = !ok
            && (status.is_some_and(|s| s >= 500 || s == 429)
                || code.as_deref().is_some_and(|c| {
                    matches!(
                        c,
                        "timeout"
                            | "network_error"
                            | "rate_limited"
                            | "usage_probe_unwired"
                            | "transient"
                    )
                })
                || transient_err);
        return json!({
            "ok": ok,
            "inconclusive": inconclusive,
            "status": status,
            "via": via,
            "source": source,
            "code": code,
            "error": err_msg,
            "slot_id": vm_id,
        });
    }

    let code = body
        .pointer("/error/code")
        .or_else(|| body.get("code"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let err = body
        .pointer("/error/message")
        .or_else(|| body.get("error"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let inconclusive = !outer_ok
        && (status.is_some_and(|s| s >= 500 || s == 429)
            || code.as_deref().is_some_and(|c| {
                c == "timeout" || c == "network_error" || c == "usage_probe_unwired"
            }));
    json!({
        "ok": outer_ok,
        "inconclusive": inconclusive,
        "status": status,
        "code": code,
        "error": err,
        "slot_id": vm_id,
    })
}

/// Parse the target slot ID from a PG `settings` value for `active_vm` / `active_vm:*` (`P1-9 / N5`).
pub(crate) fn parse_active_vm_setting_target(raw_val: &str) -> String {
    serde_json::from_str::<Value>(raw_val)
        .ok()
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| {
                    v.get("active_vm")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .or_else(|| v.get("vm_id").and_then(Value::as_str).map(str::to_owned))
        })
        .unwrap_or_else(|| raw_val.trim_matches('"').trim().to_owned())
}

/// Parse archive retirement timestamp from BOTH Rust `retired_at_ms` AND legacy Node ISO
/// `retired_at` (`Node/slot-archive.mjs:93`, `P1-3 / P1-C`), preferring archive creation time
/// over any later resume timestamp so a post-archive replacement dir can never slip inside the window.
fn nonempty_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Extract non-empty B4 container ID & generation identities (`P1-7 / N3`) without letting
/// explicit JSON `null` or blank top-level fields mask valid nested fallbacks, and fail closed
/// when multiple sources specify conflicting identities.
pub fn extract_verified_b4_identities(
    doc: &Value,
    dr: &serde_json::Map<String, Value>,
) -> Result<(Option<String>, Option<String>), String> {
    let cid_candidates = [
        nonempty_str(dr.get("container_id")),
        nonempty_str(doc.pointer("/vm/runtime/container_id")),
        nonempty_str(doc.pointer("/vm/container_id")),
    ];
    let mut cid: Option<String> = None;
    for cand in cid_candidates.into_iter().flatten() {
        if let Some(ref existing) = cid {
            if existing != cand {
                return Err(format!(
                    "b4_archive_container_id_conflict: {existing} != {cand}"
                ));
            }
        } else {
            cid = Some(cand.to_owned());
        }
    }

    let gen_candidates = [
        nonempty_str(dr.get("slot_generation")),
        nonempty_str(doc.pointer("/vm/slot_generation")),
    ];
    let mut slot_gen: Option<String> = None;
    for cand in gen_candidates.into_iter().flatten() {
        if let Some(ref existing) = slot_gen {
            if existing != cand {
                return Err(format!(
                    "b4_archive_generation_conflict: {existing} != {cand}"
                ));
            }
        } else {
            slot_gen = Some(cand.to_owned());
        }
    }
    if slot_gen.is_none() {
        let created_candidates = [
            nonempty_str(dr.get("slot_created_at")),
            nonempty_str(doc.pointer("/vm/created_at")),
        ];
        for cand in created_candidates.into_iter().flatten() {
            if let Some(ref existing) = slot_gen {
                if existing != cand {
                    return Err(format!(
                        "b4_archive_created_at_conflict: {existing} != {cand}"
                    ));
                }
            } else {
                slot_gen = Some(cand.to_owned());
            }
        }
    }
    Ok((cid, slot_gen))
}

pub fn parse_archive_retired_at_ms(
    doc: &Value,
    dr: &serde_json::Map<String, Value>,
) -> Option<i64> {
    doc.get("retired_at_ms")
        .and_then(Value::as_i64)
        .or_else(|| doc.get("archived_at_ms").and_then(Value::as_i64))
        .or_else(|| {
            [
                nonempty_str(doc.get("retired_at")),
                nonempty_str(doc.get("archived_at")),
                nonempty_str(doc.get("at")),
                nonempty_str(dr.get("at")),
            ]
            .into_iter()
            .flatten()
            .find_map(vm2_slot::lifecycle::parse_iso_ms)
        })
}

/// Literal namespace validator for PG D3 `active_vm` settings (`P2-2 / N6`):
/// matches ONLY exact `"active_vm"` or literal prefix `"active_vm:"` (never SQL `_` wildcards
/// like `"activeXvm:default"`!).
pub(crate) fn is_active_vm_setting_key(key: &str) -> bool {
    key == "active_vm" || key.starts_with("active_vm:")
}

/// Conditional compare-and-delete for PG-backed D3 `active_vm*` settings (`P1-4 / P1-9 / N5 / P2-2`):
/// validates the literal `active_vm` / `active_vm:` namespace first, locks the setting row
/// `FOR UPDATE`, compares the live row against the **exact scanned raw value**
/// (`expected_raw_value`) AND target (`expected_vm_id`), executes
/// `DELETE FROM settings WHERE key = $1 AND value = $2` using `expected_raw_value`, checks affected
/// count == 1, commits, and invalidates `entity:setting:<key>` AFTER commit!
pub async fn d3_delete_pg_setting_if_matches(
    store: &Vm2Store,
    setting_key: &str,
    expected_vm_id: &str,
    expected_raw_value: &str,
) -> Result<bool, String> {
    if !is_active_vm_setting_key(setting_key) {
        return Err(format!("d3_invalid_setting_namespace: {setting_key}"));
    }
    let mut conn = store
        .db()
        .write()
        .await
        .map_err(|e| format!("d3_pg_connect_failed: {e}"))?;
    let tx = conn
        .transaction()
        .await
        .map_err(|e| format!("d3_pg_tx_failed: {e}"))?;
    let row = tx
        .query_opt(
            "SELECT value FROM settings WHERE key = $1 FOR UPDATE",
            &[&setting_key],
        )
        .await
        .map_err(|e| format!("d3_setting_lock_failed: {e}"))?;
    let Some(row) = row else {
        let _ = tx.rollback().await;
        return Ok(false);
    };
    let raw_val: String = row.get("value");
    if raw_val != expected_raw_value || parse_active_vm_setting_target(&raw_val) != expected_vm_id {
        let _ = tx.rollback().await;
        return Ok(false);
    }
    let affected = tx
        .execute(
            "DELETE FROM settings WHERE key = $1 AND value = $2",
            &[&setting_key, &expected_raw_value],
        )
        .await
        .map_err(|e| format!("d3_setting_delete_failed: {e}"))?;
    if affected != 1 {
        let _ = tx.rollback().await;
        return Ok(false);
    }
    tx.commit()
        .await
        .map_err(|e| format!("d3_setting_commit_failed: {e}"))?;
    let cache_key = format!("{}{setting_key}", vm2_store::cache::SETTING_PREFIX);
    store.cache().invalidate(vm2_store::cache::Invalidation {
        keys: vec![cache_key.clone()],
        prefixes: vec![cache_key],
    });
    Ok(true)
}

/// Single shared parser for `vms/active.json` used by BOTH D3 scan (`read_active_vm_file_snapshot`)
/// AND D3 locked repair (`d3_remove_active_vm_file_if_matches`) (`P2-3 / N3`), supporting both
/// canonical `active_vm` and legacy `vm_id` alias identically!
pub fn parse_active_vm_file_id(raw: &str) -> Option<String> {
    let doc: Value = serde_json::from_str(raw).ok()?;
    doc.get("active_vm")
        .or_else(|| doc.get("vm_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Atomically re-compare and remove file-backed `vms/active.json` for D3 repair (`P1-4` + `P1-5` + `P2-1` + `P2-3`):
/// holds the shared `active.json` pointer lock (`vm2_slot::vm_file::with_active_pointer_lock`)
/// shared with ALL `active.json` writers/clearers (`create`, `remove`, `retire`, `activate`,
/// `deactivate`), and INSIDE that lock rechecks:
/// 1. slot absence (`slot_exists()` must be `Ok(false)` — rejects same-ID recreation!),
/// 2. exact scanned pointer raw content (`expected_raw_value` is REQUIRED — never skips version
///    comparison!), AND
/// 3. parsed ID via the SAME [`parse_active_vm_file_id`] parser == `Some(expected_vm_id)`,
///
/// propagating any non-`NotFound` unlink error and invoking `on_cleared` while holding the lock!
pub fn d3_remove_active_vm_file_if_matches(
    project_root: &std::path::Path,
    expected_vm_id: &str,
    expected_raw_value: &str,
    slot_exists: impl FnOnce() -> Result<bool, String>,
    on_cleared: impl FnOnce(),
) -> Result<bool, String> {
    if expected_raw_value.is_empty() {
        return Err("d3_missing_raw_value_for_active_file".to_owned());
    }
    let active_path = project_root.join("vms").join("active.json");
    let active_str = active_path.to_string_lossy().into_owned();
    vm2_slot::vm_file::with_active_pointer_lock(&active_str, |locked_path| {
        if slot_exists()? {
            return Ok(false);
        }
        let live_raw = match std::fs::read_to_string(locked_path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(format!(
                    "d3_active_file_read_failed: {}: {e}",
                    locked_path.display()
                ));
            }
        };
        if live_raw != expected_raw_value {
            return Ok(false);
        }
        if parse_active_vm_file_id(&live_raw).as_deref() != Some(expected_vm_id) {
            return Ok(false);
        }
        match std::fs::remove_file(locked_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(format!(
                    "d3_active_file_remove_failed: {}: {e}",
                    locked_path.display()
                ));
            }
        }
        on_cleared();
        Ok(true)
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p1_e_decode_usage_probe_nested_failure_and_passive_cached_inconclusive() {
        let nested_fail = json!({
            "ok": true,
            "data": {
                "vm_id": "vm-1",
                "ok": false,
                "rate_limited": false,
                "via": "oauth-api",
                "source": "anthropic",
                "error": "401 account_disabled"
            }
        });
        let dec = decode_usage_probe_response("vm-1", &nested_fail);
        assert_eq!(dec["ok"], json!(false));
        assert_eq!(dec["inconclusive"], json!(false));
        assert!(
            dec["error"]
                .as_str()
                .unwrap_or("")
                .contains("account_disabled")
        );

        let passive = json!({
            "ok": true,
            "data": {
                "vm_id": "vm-1",
                "ok": true,
                "rate_limited": false,
                "via": "passive-headers",
                "source": "headers"
            }
        });
        let dec_p = decode_usage_probe_response("vm-1", &passive);
        assert_eq!(dec_p["ok"], json!(false));
        assert_eq!(dec_p["inconclusive"], json!(true));

        let rl = json!({
            "ok": true,
            "data": {
                "vm_id": "vm-1",
                "ok": true,
                "rate_limited": true,
                "via": "oauth-api",
                "source": "cached"
            }
        });
        let dec_rl = decode_usage_probe_response("vm-1", &rl);
        assert_eq!(dec_rl["ok"], json!(false));
        assert_eq!(dec_rl["inconclusive"], json!(true));

        let alive = json!({
            "ok": true,
            "data": {
                "vm_id": "vm-1",
                "ok": true,
                "rate_limited": false,
                "via": "oauth-api",
                "source": "live",
                "error": null
            }
        });
        let dec_ok = decode_usage_probe_response("vm-1", &alive);
        assert_eq!(dec_ok["ok"], json!(true));
        assert_eq!(dec_ok["inconclusive"], json!(false));
    }
}
