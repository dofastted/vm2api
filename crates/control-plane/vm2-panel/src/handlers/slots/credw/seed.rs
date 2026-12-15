//! `GET /vms/:id/seed-settings` (panel-routes.mjs:8267) and `PUT /vms/:id/seed-settings` (:8300):
//! the slot's seed policy (telemetry contract, timezone / locale) and the observed seed files.
//! `readSeedSettings` (:12229) and the unsupported-host publication run here over the slot host
//! seams; `applyNativeTelemetry` (vm/fleet-update.mjs:150), the CRAG telemetry readers and the
//! proxy timezone lookup are [`super::port::SlotCredRuntime`] calls. Credential files are rewritten
//! only through vm2-oauth's single writer.

use super::commit::CommitCtx;
use super::{commit_ctx, err, msg, ok, seg4};
use crate::body::read_json_body;
use crate::handlers::RequestMeta;
use crate::handlers::slots::js::{string_or_empty, truthy};
use crate::response::json;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use vm2_oauth::credfile::{MachineProfileSource, to_public_slot_machine_profile};
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::{from_serde, to_serde};

const SLOT_LOCALES: [&str; 4] = ["en_US.UTF-8", "zh_CN.UTF-8", "ja_JP.UTF-8", "C.UTF-8"];

/// `defaultSeedPolicy(partial)` (protocol/seed-policy.mjs:153, vm2-slot's port).
pub fn default_seed_policy(partial: &Value) -> Value {
    let p = match from_serde(partial) {
        JsValue::Object(o) => Some(o),
        _ => None,
    };
    to_serde(&JsValue::Object(
        vm2_slot::lifecycle::remove::default_seed_policy(p.as_ref()),
    ))
}

fn telemetry_enabled(policy: &Value) -> bool {
    policy.get("telemetry_disabled") == Some(&json!(false))
}

/// `seedTelemetryContract(pol, { disableNonessentialTraffic })` (protocol/seed-policy.mjs:132).
pub fn seed_telemetry_contract(policy: &Value, disable_nonessential: bool) -> Map<String, Value> {
    let enabled = telemetry_enabled(policy);
    let note_ne = if disable_nonessential {
        "NONESSENTIAL=1"
    } else {
        "NONESSENTIAL deleted"
    };
    let mut env = Map::new();
    if !enabled {
        env.insert("DISABLE_TELEMETRY".into(), json!("1"));
    }
    if disable_nonessential {
        env.insert(
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(),
            json!("1"),
        );
    }
    env.insert("CLAUDE_CODE_USE_BEDROCK".into(), json!("0"));
    env.insert("CLAUDE_CODE_USE_VERTEX".into(), json!("0"));
    let mut m = Map::new();
    m.insert("telemetry_enabled".into(), json!(enabled));
    m.insert("telemetry_disabled".into(), json!(!enabled));
    m.insert(
        "disable_nonessential_traffic".into(),
        json!(disable_nonessential),
    );
    m.insert(
        "kill_keys".into(),
        json!(["DISABLE_TELEMETRY", "DO_NOT_TRACK"]),
    );
    m.insert("required_env".into(), Value::Object(env));
    m.insert("grove_enabled".into(), json!(false));
    m.insert(
        "note".into(),
        json!(if enabled {
            format!(
                "telemetry on: kill-switch keys deleted; {note_ne}; Bedrock and Vertex forced off; grove_enabled false"
            )
        } else {
            format!(
                "telemetry off: DISABLE_TELEMETRY=1; {note_ne}; Bedrock and Vertex forced off; grove_enabled false"
            )
        }),
    );
    m
}

/// `telemetryDisableNonessentialTraffic(routing)`.
fn disable_nonessential(routing: &Value) -> bool {
    routing
        .get("telemetry")
        .and_then(|t| t.get("disable_nonessential_traffic"))
        == Some(&json!(true))
}

/// `readSeedSettings(projectRoot, vm)` (panel-routes.mjs:12229).
async fn read_seed_settings(cx: &CommitCtx, vm: &Value) -> Map<String, Value> {
    let mut files = Map::new();
    for k in ["settings_json", "claude_setting", "kin_seed"] {
        files.insert(k.into(), json!("error"));
    }
    let mut seed_files = Map::new();
    seed_files.insert("ok".into(), json!(false));
    seed_files.insert("source".into(), json!(cx.rt.host_kind(vm)));
    let mut r = Map::new();
    r.insert("settings_json".into(), Value::Null);
    r.insert("claude_setting".into(), Value::Null);
    r.insert("kin_seed".into(), Value::Null);
    r.insert("cli_home".into(), Value::Null);
    match cx.rt.host_seed_files(vm).await {
        Ok(observed) => {
            match observed.get("cli_home") {
                Some(h) => {
                    r.insert("cli_home".into(), h.clone());
                }
                None => {
                    r.shift_remove("cli_home");
                }
            }
            let mut failed = false;
            for (key, name) in [
                ("settings_json", "settings.json"),
                ("claude_setting", "claude.setting"),
                ("kin_seed", "kin-seed.json"),
            ] {
                let text = observed.get("files").and_then(|f| f.get(name));
                if text == Some(&Value::Null) {
                    files.insert(key.into(), json!("missing"));
                    continue;
                }
                let parsed = match text {
                    Some(Value::String(t)) if key == "claude_setting" => {
                        let t = t.replace("\r\n", "\n").replace('\r', "\n");
                        Some(json!(t.trim_end_matches('\n')))
                    }
                    Some(Value::String(t)) => serde_json::from_str::<Value>(t)
                        .ok()
                        .filter(Value::is_object),
                    _ => None,
                };
                match parsed {
                    Some(v) => {
                        r.insert(key.into(), v);
                        files.insert(key.into(), json!("present"));
                    }
                    None => failed = true,
                }
            }
            seed_files.insert("ok".into(), json!(!failed));
            seed_files.insert("files".into(), Value::Object(files));
            if failed {
                seed_files.insert("error".into(), json!("seed_file_invalid"));
            }
        }
        Err(_) => {
            seed_files.insert("files".into(), Value::Object(files));
            seed_files.insert("error".into(), json!("seed_files_unavailable"));
        }
    }
    r.insert("seed_files".into(), Value::Object(seed_files));
    r
}

fn debug_query(search: &str) -> bool {
    url::form_urlencoded::parse(search.trim_start_matches('?').as_bytes())
        .find(|(k, _)| k == "debug")
        .is_some_and(|(_, v)| v == "1")
}

/// `GET /api/panel/vms/:id/seed-settings`.
pub async fn get_seed_settings(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let Some(vm) = super::read_existing(&cx, &id) else {
        return msg(404, "vm not found");
    };
    let observed = read_seed_settings(&cx, &vm).await;
    let policy = default_seed_policy(vm.get("seed_policy").unwrap_or(&json!({})));
    let routing = cx.rt.routing();
    let mut p = Map::new();
    p.insert("vm_id".into(), json!(id));
    p.insert("seed_policy".into(), policy.clone());
    p.extend(seed_telemetry_contract(
        &policy,
        disable_nonessential(&routing),
    ));
    p.insert(
        "upload_interval_seconds".into(),
        crate::handlers::slots::js::num(crate::routing::telemetry_upload_interval(&routing)),
    );
    p.extend(observed);
    if debug_query(&meta.search) {
        match cx.rt.telemetry_log(&vm).await {
            Ok(log) => {
                p.insert(
                    "telemetry_log".into(),
                    log.get("entries").cloned().unwrap_or(Value::Null),
                );
                if let Some(s) = log.get("status").filter(|v| truthy(Some(v))) {
                    p.insert("telemetry_runtime".into(), s.clone());
                }
            }
            Err(_) => {
                p.insert("telemetry_log".into(), json!([]));
                p.insert(
                    "telemetry_log_error".into(),
                    json!("telemetry_log_unavailable"),
                );
            }
        }
    } else if let Some(rt) = cx.rt.telemetry_runtime(&vm).await {
        p.insert("telemetry_runtime".into(), rt);
    }
    ok(Value::Object(p))
}

/// `JSON.stringify([record.node_id, record.runtime, record.seed_policy, record.timezone, record.locale])`.
fn revision(v: &Value) -> Value {
    json!([
        v.get("node_id").cloned().unwrap_or(Value::Null),
        v.get("runtime").cloned().unwrap_or(Value::Null),
        v.get("seed_policy").cloned().unwrap_or(Value::Null),
        v.get("timezone").cloned().unwrap_or(Value::Null),
        v.get("locale").cloned().unwrap_or(Value::Null),
    ])
}

fn telemetry_unsupported() -> Response {
    err(409, "telemetry_unsupported", "此槽不支持 VM 原生遥测")
}

enum Persisted {
    Missing,
    Unsupported,
    Saved {
        vm: Value,
        next: Value,
        unsupported: bool,
    },
}

/// `PUT /api/panel/vms/:id/seed-settings`.
pub async fn put_seed_settings(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    if !vm2_slot::vm_file::is_valid_vm_id(&id) || !cx.lc.deps.store.exists(&id) {
        return msg(404, "vm not found");
    }
    let body = match read_json_body(body, 256 * 1024).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let Some(mut vm) = super::read_existing(&cx, &id) else {
        return msg(404, "vm not found");
    };
    let mut patch = body
        .get("seed_policy")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let has = |k: &str| body.as_object().is_some_and(|m| m.contains_key(k));
    for k in [
        "telemetry_disabled",
        "reject_client_settings",
        "reject_client_metadata_identity",
        "theme",
        "extra_env",
        "settings_json_override",
        "claude_setting",
    ] {
        if has(k) {
            patch.insert(k.into(), body[k].clone());
        }
    }
    if has("claude.setting") {
        patch.insert("claude_setting".into(), body["claude.setting"].clone());
    }
    let merged = |rec: &Value| {
        let mut m = rec
            .get("seed_policy")
            .filter(|v| truthy(Some(v)))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (k, v) in &patch {
            m.insert(k.clone(), v.clone());
        }
        default_seed_policy(&Value::Object(m))
    };
    let codex = |rec: &Value| vm2_slot::kind::is_codex_vm(&from_serde(rec));
    if codex(&vm) || (cx.rt.host_native(&vm) && telemetry_enabled(&merged(&vm))) {
        return telemetry_unsupported();
    }
    let follow = body.get("timezone_follow_proxy") == Some(&json!(true))
        || body.get("timezoneFollowProxy") == Some(&json!(true));
    let has_tz = has("timezone");
    let has_locale = has("locale");
    let mut locale: Option<String> = None;
    let mut timezone: Option<String> = None;
    if has_locale {
        let l = match body.get("locale") {
            None | Some(Value::Null) => "en_US.UTF-8".to_owned(),
            Some(Value::String(s)) if s.is_empty() => "en_US.UTF-8".to_owned(),
            Some(v) => string_or_empty(Some(v)),
        };
        if !SLOT_LOCALES.contains(&l.as_str()) {
            return err(
                400,
                "invalid_locale",
                &format!("语言必须是 {}", SLOT_LOCALES.join("、")),
            );
        }
        locale = Some(l);
    }
    if has_tz {
        match crate::handlers::slots::summary::valid_timezone(body.get("timezone")) {
            Some(tz) => timezone = Some(tz),
            None => {
                return json(
                    http::StatusCode::BAD_REQUEST,
                    &json!({ "ok": false, "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_timezone",
                        "message": "时区必须是有效的 IANA 名称，如 Asia/Tokyo",
                        "param": "timezone",
                    }}),
                );
            }
        }
    } else if follow {
        let route = json!([vm.get("node_id"), vm.get("proxy")]);
        let synced = cx.rt.timezone_from_proxy(&id).await;
        if !truthy(synced.get("ok")) {
            let code = synced
                .get("reason")
                .filter(|v| truthy(Some(v)))
                .map(|v| string_or_empty(Some(v)))
                .unwrap_or_else(|| "proxy_timezone_unknown".into());
            return json(
                http::StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": {
                    "type": "invalid_request_error",
                    "code": code,
                    "message": "未能从代理节点取到时区，请先检测代理地理位置",
                }}),
            );
        }
        let Some(fresh) = super::read_existing(&cx, &id) else {
            return msg(404, "vm not found");
        };
        vm = fresh;
        if route != json!([vm.get("node_id"), vm.get("proxy")]) {
            return err(
                409,
                "proxy_binding_changed",
                "代理绑定已变化，请重新保存时区设置",
            );
        }
        timezone = Some(string_or_empty(synced.get("timezone")));
    }
    // Only owned fields on the latest record, on the slot queue.
    let (cx2, id2, tz2, loc2) = (cx.clone(), id.clone(), timezone.clone(), locale.clone());
    let patch2 = patch.clone();
    let persisted = cx
        .lc
        .exec
        .run(&id, move || async move {
            let cx = cx2;
            let Some(mut latest) = cx.read(&id2) else {
                return Persisted::Missing;
            };
            let mut m = latest
                .get("seed_policy")
                .filter(|v| truthy(Some(v)))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (k, v) in &patch2 {
                m.insert(k.clone(), v.clone());
            }
            let next = default_seed_policy(&Value::Object(m));
            let codex = vm2_slot::kind::is_codex_vm(&from_serde(&latest));
            let unsupported = cx.rt.host_native(&latest) || codex;
            if codex || (unsupported && telemetry_enabled(&next)) {
                return Persisted::Unsupported;
            }
            let rec = latest.as_object_mut().expect("record object");
            if let Some(tz) = tz2.filter(|t| !t.is_empty()) {
                rec.insert("timezone".into(), json!(tz));
                rec.insert(
                    "timezone_source".into(),
                    json!(if has_tz { "manual" } else { "proxy_geo" }),
                );
                if let Some(Value::Object(fp)) = rec.get_mut("fingerprint") {
                    fp.insert("timezone".into(), json!(tz));
                }
                if let Some(Value::Object(mp)) = rec.get_mut("machine_profile") {
                    mp.insert("timezone".into(), json!(tz));
                }
            }
            if let Some(l) = loc2 {
                rec.insert("locale".into(), json!(l));
                if let Some(Value::Object(fp)) = rec.get_mut("fingerprint") {
                    fp.insert("locale".into(), json!(l));
                }
                if let Some(Value::Object(mp)) = rec.get_mut("machine_profile") {
                    mp.insert("locale".into(), json!(l));
                }
            }
            rec.insert("seed_policy".into(), next.clone());
            rec.insert(
                "updated_at".into(),
                json!(vm2_slot::util::iso_from_ms(cx.now())),
            );
            cx.write(&id2, &latest);
            Persisted::Saved {
                vm: latest,
                next,
                unsupported,
            }
        })
        .await;
    let (vm, next, unsupported) = match persisted {
        Err(e) => return err(409, "migration_busy", &e.to_string()),
        Ok(Persisted::Missing) => return msg(404, "vm not found"),
        Ok(Persisted::Unsupported) => return telemetry_unsupported(),
        Ok(Persisted::Saved {
            vm,
            next,
            unsupported,
        }) => (vm, next, unsupported),
    };
    let tz_or_locale = timezone.as_deref().is_some_and(|t| !t.is_empty()) || locale.is_some();
    let slot_dir = cx.slot_dir(&id);
    if tz_or_locale && !codex(&vm) && vm.get("machine_profile").is_some_and(Value::is_object) {
        let supports = cx.rt.kernel_supports_machine_profile(&vm, None);
        if let Some(mut live) =
            vm2_oauth::credfile::read_worker_credential_file(&cx.home_dir(&id)).filter(|_| supports)
        {
            let mp = vm["machine_profile"].clone();
            live["machineProfile"] = to_public_slot_machine_profile(&mp);
            if cx
                .write_credential(&id, &live, MachineProfileSource::Explicit(mp))
                .await
                .unwrap_or(false)
            {
                let _ = cx.rt.host_sync_credentials(&vm).await;
            }
        }
        if !cx.rt.host_native(&vm) && slot_dir.join("run").join("kernel.json").exists() {
            cx.rt.write_kernel_config(&vm, true, None);
        }
    }
    if !cx.rt.custom_kvm_slot(&vm) {
        cx.rt
            .sync_identity_timezone(&vm, Some(telemetry_enabled(&next)))
            .await;
    }
    let replace_env = has("extra_env") || has("settings_json_override");
    let service = if unsupported {
        publish_unsupported(&cx, &id, &vm, replace_env).await
    } else {
        cx.rt.apply_native_telemetry(&vm, replace_env).await
    };
    let mut public = service.as_object().cloned().unwrap_or_default();
    let written = public.shift_remove("seed");
    let pick = |k: &str| {
        written
            .as_ref()
            .and_then(|w| w.get(k))
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let mut data = Map::new();
    data.insert("vm_id".into(), json!(id));
    data.insert("seed_policy".into(), next.clone());
    data.extend(seed_telemetry_contract(
        &next,
        disable_nonessential(&cx.rt.routing()),
    ));
    data.insert("saved".into(), json!(true));
    data.insert(
        "published".into(),
        json!(service.get("published") == Some(&json!(true))),
    );
    data.insert(
        "applied".into(),
        json!(service.get("applied") == Some(&json!(true))),
    );
    data.insert("settings_json".into(), pick("settings"));
    data.insert(
        "claude_setting".into(),
        written
            .as_ref()
            .and_then(|w| w.get("claude_setting"))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null),
    );
    data.insert("kin_seed".into(), pick("kin_seed"));
    data.insert("service".into(), Value::Object(public));
    if !truthy(service.get("ok")) {
        let mut e = Map::new();
        e.insert(
            "code".into(),
            service
                .get("code")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!("telemetry_not_applied")),
        );
        e.insert(
            "message".into(),
            service
                .get("error")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!("VM 原生配置尚未生效")),
        );
        for k in ["reason", "upstream_message"] {
            if let Some(v) = service.get(k).filter(|v| truthy(Some(v))) {
                e.insert(k.into(), v.clone());
            }
        }
        return json(
            http::StatusCode::BAD_GATEWAY,
            &json!({ "ok": false, "error": e, "data": data }),
        );
    }
    ok(Value::Object(data))
}

/// The unsupported-host seed publication (`withVmLock('seed-publication:...')` block): observe the
/// slot's seed files, write the seed on the latest record, publish it, and give up if the record
/// changed underneath (superseded).
async fn publish_unsupported(cx: &CommitCtx, id: &str, vm: &Value, replace_env: bool) -> Value {
    let mut outcome = Map::new();
    outcome.insert("ok".into(), json!(false));
    outcome.insert("wrote".into(), json!(false));
    outcome.insert("supported".into(), json!(false));
    outcome.insert("state".into(), json!("unsupported"));
    outcome.insert("published".into(), json!(false));
    outcome.insert("applied".into(), json!(false));
    let run = async {
        let existing = cx.rt.host_seed_files(vm).await?;
        let fresh = cx.read(id).ok_or_else(|| "missing".to_owned())?;
        if revision(&fresh) != revision(vm) {
            return Err("seed_publication_superseded".to_owned());
        }
        let settings = match existing.get("files").and_then(|f| f.get("settings.json")) {
            Some(Value::Null) => json!({}),
            Some(Value::String(t)) => serde_json::from_str(t).map_err(|e| e.to_string())?,
            _ => return Err("settings_unreadable".to_owned()),
        };
        let seed = cx
            .rt
            .write_seed_files(&fresh, Some(&settings), Some(replace_env));
        // panel-routes.mjs:8475: a throwing `writeSlotSeedFiles` goes straight to the catch
        // (`seed_publish_failed`); nothing is published (`{ wrote: false, error }` = that throw).
        if seed.get("error").is_some() {
            return Err("seed_write_failed".to_owned());
        }
        outcome.insert(
            "wrote".into(),
            json!(seed.get("wrote") == Some(&json!(true))),
        );
        outcome.insert("seed".into(), seed);
        let result = cx.rt.host_sync_seed(&fresh).await?;
        outcome.insert(
            "published".into(),
            json!(result.get("published") == Some(&json!(true))),
        );
        let again = cx.read(id).ok_or_else(|| "missing".to_owned())?;
        if revision(&again) != revision(&fresh) {
            return Err("seed_publication_superseded".to_owned());
        }
        Ok::<(), String>(())
    };
    match run.await {
        Ok(()) => {
            let p = outcome.get("published").cloned().unwrap_or(json!(false));
            outcome.insert("ok".into(), p);
        }
        Err(_) => {
            outcome.insert("code".into(), json!("seed_publish_failed"));
            outcome.insert("error".into(), json!("槽位种子配置尚未确认发布"));
        }
    }
    Value::Object(outcome)
}
