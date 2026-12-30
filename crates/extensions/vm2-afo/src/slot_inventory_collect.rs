//! Gateway-independent slot inventory collection helpers.

use crate::slot_lifecycle_support::{
    is_active_vm_setting_key, parse_active_vm_file_id, parse_active_vm_setting_target,
};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::to_serde;
use vm2_store::Store as Vm2Store;

pub const INVENTORY_NOW_MS: &str = "(extract(epoch FROM now()) * 1000)::bigint";
pub fn inventory_tables() -> Vec<(&'static str, String)> {
    vec![
        ("vms", "SELECT id, status, email FROM vms".into()),
        ("vm_pools", "SELECT id, name, enabled FROM vm_pools".into()),
        ("vm_pool_members", "SELECT pool_id, vm_id FROM vm_pool_members".into()),
        ("scheduler_pools", "SELECT id, name, enabled FROM scheduler_pools".into()),
        (
            "scheduler_pool_members",
            "SELECT pool_id, node_type, node_id FROM scheduler_pool_members".into(),
        ),
        (
            "scheduler_node_penalties",
            "SELECT node_type, node_id FROM scheduler_node_penalties".into(),
        ),
        (
            "scheduler_sticky_bindings",
            format!(
                "SELECT node_type, node_id FROM scheduler_sticky_bindings WHERE expires_at_ms > {INVENTORY_NOW_MS}"
            ),
        ),
        (
            "sticky_sessions",
            format!(
                "SELECT vm_id FROM sticky_sessions WHERE expires_at IS NULL OR expires_at > {INVENTORY_NOW_MS}"
            ),
        ),
        ("accounts", "SELECT id, vm_id, last_used_at FROM accounts".into()),
        ("account_runtime", "SELECT account_id, vm_id FROM account_runtime".into()),
        (
            "slot_identities",
            "SELECT slot_id, raw_id, provider, slot_code, active FROM slot_identities".into(),
        ),
        ("api_key_pool_bindings", "SELECT pool_id FROM api_key_pool_bindings".into()),
        (
            "proxies",
            "SELECT id, bound_vm_id, enabled, status, owner_user_id, geo_ip, label, deleted_at, to_jsonb(p)->'retired_for' AS retired_for FROM proxies p".into(),
        ),
    ]
}
/// Node's settings read plus the scoped `active_vm:<scope>` pointers (literal prefix, never a
/// `LIKE` pattern whose `_` would match any character).
pub const INVENTORY_SETTINGS_SQL: &str = "SELECT key, value FROM settings WHERE key IN ('afo_supplier_tags','gemini_slot_prefs','active_vm') OR key LIKE 'vm_test_schedule:%' OR starts_with(key, 'active_vm:')";

/// Whole read-only collection (files, PG, CRAG, hosts, residue, Gemini, archive): well under the
/// 180 s `slot-reconciler` job deadline, which aborts the task, so a slow source leaves time to
/// publish a report and run the fixes. Each phase below has its own bound and degrades to a
/// "not read" source on timeout, so this outer bound is only a backstop.
pub const INVENTORY_COLLECT_BUDGET: Duration = Duration::from_secs(120);
/// Slot record files.
pub const INVENTORY_FILES_READ: Duration = Duration::from_secs(15);
/// The read-only PG transaction (connection acquire included).
pub const INVENTORY_DB_READ: Duration = Duration::from_secs(30);
/// Hosts, egress residue, Gemini and CRAG are read concurrently, each within its own bound;
/// this is the longest of them.
pub const INVENTORY_HOSTS_BUDGET: Duration = Duration::from_secs(50);
/// The egress residue scan (Docker networks / containers, host bridges and chains).
pub const INVENTORY_RESIDUE_SCAN: Duration = Duration::from_secs(50);
/// The Gemini host's `list`.
pub const INVENTORY_GEMINI_LIST: Duration = Duration::from_secs(30);
/// The CRAG subscription files.
pub const INVENTORY_CRAG_READ: Duration = Duration::from_secs(10);
const _: () = assert!(
    INVENTORY_FILES_READ.as_secs()
        + INVENTORY_DB_READ.as_secs()
        + INVENTORY_HOSTS_BUDGET.as_secs()
        + 15
        <= INVENTORY_COLLECT_BUDGET.as_secs()
        && INVENTORY_RESIDUE_SCAN.as_secs() <= INVENTORY_HOSTS_BUDGET.as_secs()
        && INVENTORY_GEMINI_LIST.as_secs() <= INVENTORY_HOSTS_BUDGET.as_secs()
        && INVENTORY_CRAG_READ.as_secs() <= INVENTORY_HOSTS_BUDGET.as_secs()
        && INVENTORY_COLLECT_BUDGET.as_secs() + 30 <= 180
);
/// One Docker GET of one host.
pub const INVENTORY_HOST_READ: Duration = Duration::from_secs(25);
/// Hosts listed at once.
pub const INVENTORY_HOST_PARALLELISM: usize = 4;

/// `readDb`: one READ ONLY transaction with short lock/statement timeouts; each read behind a
/// savepoint, so a failed table comes back `null` (listed in `errors`) and the rest go on.
pub async fn inventory_read_db(store: &Vm2Store) -> Result<Value, String> {
    let mut conn = store.db().heavy().await.map_err(|e| e.to_string())?;
    let tx = conn
        .build_transaction()
        .read_only(true)
        .start()
        .await
        .map_err(|e| e.to_string())?;
    tx.batch_execute("SET LOCAL lock_timeout = '2s'; SET LOCAL statement_timeout = '30s'")
        .await
        .map_err(|e| e.to_string())?;
    let mut out = Map::new();
    let mut errors = Map::new();
    let mut reads: Vec<(&str, String)> = inventory_tables();
    reads.push(("settings", INVENTORY_SETTINGS_SQL.to_owned()));
    for (name, sql) in reads {
        tx.batch_execute("SAVEPOINT inv")
            .await
            .map_err(|e| e.to_string())?;
        let wrapped = format!("SELECT coalesce(json_agg(t), '[]'::json) AS rows FROM ({sql}) t");
        let rows = match tx.query_one(wrapped.as_str(), &[]).await {
            Ok(row) => {
                tx.batch_execute("RELEASE SAVEPOINT inv")
                    .await
                    .map_err(|e| e.to_string())?;
                Some(row.get::<_, Value>("rows"))
            }
            Err(e) => {
                let _ = tx.batch_execute("ROLLBACK TO SAVEPOINT inv").await;
                errors.insert(name.to_owned(), json!(e.to_string()));
                None
            }
        };
        if name == "settings" {
            let settings = rows.map(|r| {
                Value::Object(
                    r.as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|row| {
                            Some((
                                row.get("key")?.as_str()?.to_owned(),
                                row.get("value").cloned().unwrap_or(Value::Null),
                            ))
                        })
                        .collect(),
                )
            });
            out.insert("settings".into(), settings.unwrap_or(Value::Null));
        } else {
            out.insert(name.to_owned(), rows.unwrap_or(Value::Null));
        }
    }
    let _ = tx.rollback().await;
    out.insert("errors".into(), Value::Object(errors));
    Ok(Value::Object(out))
}

/// `parseJson(v, fallback)`: objects as they are, JSON text parsed, anything else the fallback.
pub fn inventory_parse_json(v: Option<&Value>, fallback: Value) -> Value {
    match v {
        None | Some(Value::Null) => fallback,
        Some(Value::String(t)) => serde_json::from_str(t).unwrap_or(fallback),
        Some(other) => other.clone(),
    }
}

/// `readSlotFiles(root)`: slot records, slot dirs, chat files, the `active.json` pointer.
///
/// Records go through the same strict [`vm2_slot::vm_file::scan_vm_records`] as every other slot
/// reader: an unreadable or non-object file, one without an id, or one whose id differs from its
/// name is an `errors` entry (never a slot, never silently dropped), and so is any directory entry
/// that cannot be enumerated. A non-empty `errors` makes the scan unsafe for fixes.
pub fn inventory_read_slot_files(root: &std::path::Path) -> Value {
    let dir = root.join("vms");
    let entries = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) => {
            return json!({
                "vms": null, "vmDirs": null, "chatFiles": [], "active": null,
                "errors": [format!("cannot read {}: {e}", dir.display())],
            });
        }
    };
    let mut errors = Vec::new();
    let mut vm_dirs = Vec::new();
    let mut chat_files = Vec::new();
    let mut record_names: HashSet<String> = HashSet::new();
    for e in entries {
        let e = match e {
            Ok(e) => e,
            Err(err) => {
                errors.push(json!(format!("{}: {err}", dir.display())));
                continue;
            }
        };
        let Ok(name) = e.file_name().into_string() else {
            continue;
        };
        if vm2_slot::vm_file::is_vm_record_file(&name) {
            record_names.insert(name.clone());
        }
        let ft = match e.file_type() {
            Ok(ft) => ft,
            Err(err) => {
                errors.push(json!(format!("{name}: {err}")));
                continue;
            }
        };
        if ft.is_dir()
            && !name.starts_with('.')
            && !vm2_slot::vm_file::is_reserved_vm_id(&name)
            && name != "run"
        {
            vm_dirs.push(json!(name));
        } else if ft.is_file()
            && let Some(id) = name.strip_suffix("-chat.json")
        {
            chat_files.push(json!(id));
        }
    }
    let (records, skipped) = vm2_slot::vm_file::scan_vm_records(&dir.to_string_lossy());
    let vms: Vec<Value> = records
        .into_iter()
        .map(|(_, o)| to_serde(&JsValue::Object(o)))
        .collect();
    // `scan_vm_records` enumerates the directory again: a record this listing saw that the scan
    // neither returned nor skipped (an entry error there) is an error, never a missing slot.
    for v in &vms {
        if let Some(id) = v.get("id").and_then(Value::as_str) {
            record_names.remove(&format!("{id}.json"));
        }
    }
    for sk in &skipped {
        use vm2_slot::vm_file::SkippedRecord;
        match sk {
            SkippedRecord::DirectoryRead => continue,
            SkippedRecord::Unreadable(f) | SkippedRecord::NoId(f) => record_names.remove(f),
            SkippedRecord::IdMismatch { file, .. } => record_names.remove(file),
        };
    }
    let mut unlisted: Vec<String> = record_names.into_iter().collect();
    unlisted.sort();
    for name in unlisted {
        errors.push(json!(format!("{name}: not read by the record scan")));
    }
    for sk in skipped {
        use vm2_slot::vm_file::SkippedRecord;
        errors.push(json!(match sk {
            SkippedRecord::DirectoryRead => "incomplete VM directory scan".to_owned(),
            SkippedRecord::Unreadable(f) => format!("{f}: unreadable or not a JSON object"),
            SkippedRecord::NoId(f) => format!("{f}: no id"),
            SkippedRecord::IdMismatch { file, id } => {
                format!("{file}: id {id:?} differs from the file name")
            }
        }));
    }
    let active_raw = std::fs::read_to_string(dir.join("active.json")).ok();
    // The same parser as the D3 repair (`active_vm` or the legacy `vm_id` alias).
    let active = active_raw
        .as_deref()
        .and_then(parse_active_vm_file_id)
        .map_or(Value::Null, Value::String);
    json!({
        "vms": vms, "vmDirs": vm_dirs, "chatFiles": chat_files, "active": active,
        "active_raw": active_raw, "errors": errors,
    })
}

/// The slot target of an `active_vm` / `active_vm:<scope>` setting value as the D3 repair reads
/// it ([`parse_active_vm_setting_target`]: JSON string, `{active_vm}` / `{vm_id}` object, or the
/// raw text), or `None` when the value names no slot (`null`, numbers, objects without an id).
fn active_vm_setting_pointer(raw: &str) -> Option<String> {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        let names_slot = match &v {
            Value::String(_) | Value::Number(_) => true,
            Value::Object(o) => {
                o.get("active_vm").is_some_and(Value::is_string)
                    || o.get("vm_id").is_some_and(Value::is_string)
            }
            _ => false,
        };
        if !names_slot {
            return None;
        }
    }
    Some(parse_active_vm_setting_target(raw)).filter(|t| !t.trim().is_empty())
}

/// `snap.activeVm`: the `active.json` pointer and the global `active_vm` setting, each parsed
/// by the helper the D3 repair uses, so a raw (non-JSON) id or an object setting is judged by
/// its slot id, never dropped or stringified.
pub fn inventory_active_vm(files: &Value, settings: Option<&Value>) -> Value {
    let mut out = Map::new();
    out.insert("file".into(), files["active"].clone());
    if let Some(st) = settings {
        let target = st
            .get("active_vm")
            .and_then(Value::as_str)
            .and_then(active_vm_setting_pointer);
        out.insert("settings".into(), target.map_or(Value::Null, Value::String));
    }
    Value::Object(out)
}

/// D3 for the scoped `active_vm:<scope>` settings (the global key is `buildInventory`'s
/// `active_vm:settings`): one item per pointer to a slot that has no record, carrying the exact
/// key and raw value the compare-and-delete repair needs. `None` slot list: not judged.
pub fn scoped_active_vm_items(settings: &Value, vms: Option<&Vec<Value>>) -> Vec<Value> {
    let (Some(st), Some(vms)) = (settings.as_object(), vms) else {
        return Vec::new();
    };
    let live: HashSet<&str> = vms
        .iter()
        .filter_map(|v| v.get("id").and_then(Value::as_str))
        .collect();
    let mut out = Vec::new();
    for (key, raw) in st {
        if key == "active_vm" || !is_active_vm_setting_key(key) {
            continue;
        }
        let Some(raw) = raw.as_str() else { continue };
        let Some(target) = active_vm_setting_pointer(raw) else {
            continue;
        };
        if live.contains(target.as_str())
            || target.starts_with("gemini-")
            || target.starts_with("gemini:")
        {
            continue;
        }
        out.push(json!({
            "check": "D3",
            "id": target,
            "kind": "active_vm_setting",
            "source": "pg_setting",
            "setting_key": key,
            "raw_value": raw,
        }));
    }
    out
}

/// `snap.egressResidue`: the residue scan against the complete live set, within `limit`. A
/// partial slot list is not scanned (`unavailable: [slot_files]`), and a scan that does not
/// finish in time is `unavailable: [timed_out]` (partial A2_full coverage, no items).
pub async fn residue_phase<F, Fut>(
    files: &Value,
    proxies: &[Value],
    scan: F,
    limit: Duration,
) -> Value
where
    F: FnOnce(vm2_slot::egress::residue::LiveSet) -> Fut,
    Fut: std::future::Future<Output = vm2_slot::egress::residue::Scan>,
{
    let live = match egress_live_set(files, proxies) {
        Ok(live) => live,
        // A partial slot list would make every exit of an unread slot look orphaned.
        Err(source) => return json!({ "items": [], "unavailable": [source] }),
    };
    match tokio::time::timeout(limit, scan(live)).await {
        Ok(scan) => {
            let items: Vec<Value> = vm2_slot::egress::residue::residue_items(&scan, true)
                .into_iter()
                .map(|it| json!({ "kind": it.kind, "name": it.name, "reason": it.reason }))
                .collect();
            json!({ "items": items, "unavailable": scan.unavailable })
        }
        Err(_) => json!({ "items": [], "unavailable": ["timed_out"] }),
    }
}

/// The egress residue live set: complete only when every slot record was read. `Err` names the
/// source that was not (the scan is then reported unavailable rather than run on a partial set,
/// where every exit of an unread slot would look orphaned).
pub fn egress_live_set(
    files: &Value,
    proxies: &[Value],
) -> Result<vm2_slot::egress::residue::LiveSet, &'static str> {
    let files_ok = files["errors"].as_array().is_none_or(Vec::is_empty);
    let Some(vms) = files["vms"].as_array().filter(|_| files_ok) else {
        return Err("slot_files");
    };
    Ok(vm2_slot::egress::residue::LiveSet {
        proxy_ids: proxies
            .iter()
            .filter_map(|p| p.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect(),
        vm_ids: vms
            .iter()
            .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect(),
        complete: true,
        reason: String::new(),
    })
}

/// `readCragScope(base, scope)`: only vm ids and flags are kept, never permits or keys.
pub fn inventory_read_crag_scope(base: &std::path::Path, scope: &str) -> Value {
    if !base.exists() {
        return Value::Null;
    }
    let read = |p: std::path::PathBuf| {
        std::fs::read_to_string(p)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    };
    let private = base.join("private");
    let roster = read(private.join("roster.json")).filter(|v| !v.is_null());
    let deferred_file = if scope == "gemini" {
        "deferred-releases.json"
    } else {
        "deleted-slots.json"
    };
    let deferred_raw = read(private.join(deferred_file));
    let deferred: Vec<Value> = match &deferred_raw {
        Some(Value::Array(a)) => a.clone(),
        Some(v) => v
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let or_null = |v: Option<&Value>| {
        v.filter(|x| {
            !matches!(x, Value::Null | Value::Bool(false)) && x != &&json!("") && x != &&json!(0)
        })
        .cloned()
        .unwrap_or(Value::Null)
    };
    let nullish = |v: Option<&Value>| v.cloned().unwrap_or(Value::Null);
    json!({
        "roster_intent": roster.map(|r| json!({
            "vm_id": or_null(r.get("vm_id")),
            "action": or_null(r.get("action")),
            "proven": nullish(r.get("proven")),
            "reclaim": nullish(r.get("reclaim")),
        })),
        "redeem_intent": private.join("redeem.json").exists(),
        "sync_pending": base.join("public").join("sync-pending").exists(),
        "deferred_releases": deferred.iter().map(|d| json!({
            "vm_id": or_null(d.get("vm_id").filter(|v| !v.is_null() && v != &&json!("")).or_else(|| d.get("id"))),
            "proven": nullish(d.get("proven")),
            "at": or_null(d.get("at").filter(|v| !v.is_null() && v != &&json!("")).or_else(|| d.get("deleted_at"))),
        })).collect::<Vec<_>>(),
    })
}

/// Read every host with at most `parallel` in flight and all of them by `deadline`, in `ids`
/// order; a host not finished in time is `{ id, error: "timed out" }`.
pub async fn collect_hosts<F, Fut>(
    ids: Vec<String>,
    read: F,
    parallel: usize,
    deadline: tokio::time::Instant,
) -> Vec<Value>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Value>,
{
    use futures_util::StreamExt as _;
    let mut done: HashMap<usize, Value> = HashMap::new();
    let reads = futures_util::stream::iter(ids.clone().into_iter().enumerate())
        .map(|(i, id)| {
            let fut = read(id);
            async move { (i, fut.await) }
        })
        .buffer_unordered(parallel.max(1));
    {
        let mut reads = std::pin::pin!(reads);
        while let Ok(Some((i, v))) = tokio::time::timeout_at(deadline, reads.next()).await {
            done.insert(i, v);
        }
    }
    ids.into_iter()
        .enumerate()
        .map(|(i, id)| {
            done.remove(&i)
                .unwrap_or_else(|| json!({ "id": id, "error": "timed out" }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn r25_tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "r25-{tag}-{}-{}",
            std::process::id(),
            vm2_jscompat::time::now_millis()
        ));
        std::fs::create_dir_all(dir.join("vms")).unwrap();
        dir
    }

    #[test]
    fn r25_p2_3_malformed_slot_records_are_collect_errors_and_block_the_live_set() {
        let root = r25_tmp("files");
        let vms = root.join("vms");
        std::fs::write(
            vms.join("vm-ok.json"),
            r#"{"id":"vm-ok","status":"running"}"#,
        )
        .unwrap();
        std::fs::write(vms.join("vm-noid.json"), r#"{"status":"running"}"#).unwrap();
        std::fs::write(vms.join("vm-a.json"), r#"{"id":"vm-b"}"#).unwrap();
        std::fs::write(vms.join("vm-arr.json"), "[1,2]").unwrap();
        std::fs::write(vms.join("vm-bad.json"), "{not json").unwrap();
        std::fs::write(vms.join("active.json"), r#"{"vm_id":"vm-alias"}"#).unwrap();
        let files = inventory_read_slot_files(&root);
        let ids: Vec<&str> = files["vms"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["vm-ok"]);
        let errors = files["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 4, "{errors:?}");
        for name in ["vm-noid.json", "vm-a.json", "vm-arr.json", "vm-bad.json"] {
            assert!(
                errors.iter().any(|e| e.as_str().unwrap().starts_with(name)),
                "{name} not reported: {errors:?}"
            );
        }
        assert_eq!(files["active"], json!("vm-alias"));
        assert_eq!(
            egress_live_set(&files, &[json!({ "id": "px-1" })]),
            Err("slot_files")
        );
        for name in ["vm-noid.json", "vm-a.json", "vm-arr.json", "vm-bad.json"] {
            std::fs::remove_file(vms.join(name)).unwrap();
        }
        let clean = inventory_read_slot_files(&root);
        let live = egress_live_set(&clean, &[json!({ "id": "px-1" })]).expect("complete");
        assert!(live.complete);
        assert_eq!(live.vm_ids, vec!["vm-ok".to_owned()]);
        assert_eq!(live.proxy_ids, vec!["px-1".to_owned()]);

        let missing = inventory_read_slot_files(&root.join("nope"));
        assert!(missing["vms"].is_null());
        assert_eq!(egress_live_set(&missing, &[]), Err("slot_files"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn r25_p2_4_active_vm_pointers_use_the_shared_parsers() {
        for (raw, want) in [
            ("\"vm-1\"", Some("vm-1")),
            ("vm-raw", Some("vm-raw")),
            ("{\"active_vm\":\"vm-2\"}", Some("vm-2")),
            ("{\"vm_id\":\"vm-3\"}", Some("vm-3")),
            ("{\"other\":1}", None),
            ("null", None),
            ("\"\"", None),
            ("  ", None),
        ] {
            assert_eq!(active_vm_setting_pointer(raw).as_deref(), want, "{raw}");
            if let Some(w) = want {
                assert_eq!(parse_active_vm_setting_target(raw), w, "{raw}");
            }
        }
        let files = json!({ "active": "vm-file" });
        let settings = json!({ "active_vm": "{\"vm_id\":\"vm-obj\"}" });
        let av = inventory_active_vm(&files, Some(&settings));
        assert_eq!(av, json!({ "file": "vm-file", "settings": "vm-obj" }));
        assert_eq!(
            inventory_active_vm(&files, Some(&json!({ "active_vm": "raw-id" })))["settings"],
            json!("raw-id")
        );
        assert_eq!(
            inventory_active_vm(&files, None),
            json!({ "file": "vm-file" })
        );

        let snap = json!({
            "vms": [], "db": { "settings": settings },
            "activeVm": av, "testSchedules": [], "gemini": { "prefs": {} },
        });
        let report = crate::slot_inventory::build_inventory(&snap, 0, false);
        let kinds: Vec<&str> = report["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|it| it["check"] == json!("D3"))
            .filter_map(|it| it["kind"].as_str())
            .collect();
        assert!(kinds.contains(&"active_vm:file") && kinds.contains(&"active_vm:settings"));

        let scoped = scoped_active_vm_items(
            &json!({
                "active_vm": "\"vm-global\"",
                "active_vm:a": "vm-a-raw",
                "active_vm:b": "{\"active_vm\":\"vm-b\"}",
                "active_vm:c": "\"gemini-x\"",
                "active_vm:d": "{\"other\":1}",
                "vm_test_schedule:x": "{}",
            }),
            Some(&vec![]),
        );
        let keys: Vec<&str> = scoped
            .iter()
            .filter_map(|it| it["setting_key"].as_str())
            .collect();
        assert_eq!(keys, vec!["active_vm:a", "active_vm:b"]);
        assert_eq!(scoped[0]["raw_value"], json!("vm-a-raw"));
        assert_eq!(scoped[1]["raw_value"], json!("{\"active_vm\":\"vm-b\"}"));
        assert!(scoped_active_vm_items(&json!({ "active_vm:a": "x" }), None).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn r25_p2_5_slow_hosts_finish_within_the_budget_as_timed_out() {
        let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ids: Vec<String> = (0..10).map(|i| format!("node-{i}")).collect();
        let started = tokio::time::Instant::now();
        let hosts = collect_hosts(
            ids,
            |id: String| {
                let (in_flight, peak) = (Arc::clone(&in_flight), Arc::clone(&peak));
                async move {
                    use std::sync::atomic::Ordering::SeqCst;
                    let now = in_flight.fetch_add(1, SeqCst) + 1;
                    peak.fetch_max(now, SeqCst);
                    let n: u64 = id.trim_start_matches("node-").parse().unwrap();
                    if n % 4 == 1 {
                        std::future::pending::<()>().await;
                    }
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    in_flight.fetch_sub(1, SeqCst);
                    json!({ "id": id, "containers": [], "images": [] })
                }
            },
            INVENTORY_HOST_PARALLELISM,
            started + INVENTORY_HOSTS_BUDGET,
        )
        .await;
        let took = started.elapsed();
        assert!(took <= INVENTORY_HOSTS_BUDGET, "{took:?}");
        assert!(INVENTORY_COLLECT_BUDGET < Duration::from_secs(180));
        assert!(peak.load(std::sync::atomic::Ordering::SeqCst) <= INVENTORY_HOST_PARALLELISM);
        assert_eq!(hosts.len(), 10);
        for (i, h) in hosts.iter().enumerate() {
            assert_eq!(h["id"], json!(format!("node-{i}")), "order kept");
            if i % 4 == 1 {
                assert_eq!(h["error"], json!("timed out"), "{h}");
            } else {
                assert!(h["containers"].is_array(), "{h}");
            }
        }
        let snap = json!({ "vms": [], "hosts": hosts });
        let report = crate::slot_inventory::build_inventory(&snap, 0, false);
        let b1: Vec<&Value> = report["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|it| it["check"] == json!("B1"))
            .collect();
        assert_eq!(b1.len(), 3, "{b1:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn r25_p2_5_hung_residue_scan_degrades_to_unavailable_within_its_bound() {
        let files = json!({ "vms": [{ "id": "vm-1" }], "errors": [] });
        let proxies = vec![json!({ "id": "px-1" })];
        let started = tokio::time::Instant::now();
        let hung = |_live: vm2_slot::egress::residue::LiveSet| async {
            std::future::pending::<vm2_slot::egress::residue::Scan>().await
        };
        let out = residue_phase(&files, &proxies, hung, INVENTORY_RESIDUE_SCAN).await;
        assert_eq!(out, json!({ "items": [], "unavailable": ["timed_out"] }));
        assert!(started.elapsed() <= INVENTORY_RESIDUE_SCAN + Duration::from_millis(1));
        let report = crate::slot_inventory::build_inventory(
            &json!({ "vms": [], "egressResidue": out }),
            0,
            false,
        );
        assert_eq!(
            report["coverage"]["A2_full"],
            json!("partial: unreadable timed_out")
        );

        let partial = json!({ "vms": [], "errors": ["vm-x.json: no id"] });
        let never = |_live: vm2_slot::egress::residue::LiveSet| async {
            panic!("scanned a partial live set")
        };
        let out = residue_phase(&partial, &proxies, never, INVENTORY_RESIDUE_SCAN).await;
        assert_eq!(out, json!({ "items": [], "unavailable": ["slot_files"] }));

        let seen = Arc::new(parking_lot::Mutex::new(None));
        let s2 = Arc::clone(&seen);
        let ok = move |live: vm2_slot::egress::residue::LiveSet| async move {
            *s2.lock() = Some(live);
            vm2_slot::egress::residue::Scan::default()
        };
        let out = residue_phase(&files, &proxies, ok, INVENTORY_RESIDUE_SCAN).await;
        assert_eq!(out, json!({ "items": [], "unavailable": [] }));
        let live = seen.lock().clone().expect("scanned");
        assert!(live.complete);
        assert_eq!(live.vm_ids, vec!["vm-1".to_owned()]);
    }
}
