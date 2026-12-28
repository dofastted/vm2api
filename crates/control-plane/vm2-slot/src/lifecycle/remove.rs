//! Delete and reset (the two operations that used to lose data).
//!
//! * delete — `DELETE /vms/:id[?force=1]` (panel-routes.mjs:7492): recycle-bin
//!   entry prepared (same filesystem proven, nothing moved) → confirmed
//!   teardown → **recycle bin** (record + whole `vms/<id>/`, all or nothing) →
//!   exit unbind → events → active pointer → **PG row delete** (persistently
//!   retried). Node removes the directory and the record outright
//!   (DIFFERENCES.md D3) and unbinds the exit before it (panel-routes.mjs:7523);
//!   here the exit is released only once the files are in the bin, so a
//!   failed move leaves the slot whole: record, directory, exit binding and PG
//!   row as they were (SLOTDEL, DIFFERENCES.md D3b).
//! * reset — `POST /vms/:id/reset { mode }` (:7601) with `recreateVmFiles` /
//!   `buildRecreatedVmRecord` / `wipeSlotHome` (vm/vm-recreate.mjs:44-377):
//!   teardown → the old tree goes to the recycle bin → a fresh `vms/<id>/`
//!   gets the KEEP_HOME files back (keep mode) → new record (same id, same
//!   `vm.proxy`; keep mode also the same machine identity) → seed → boot
//!   through the exit rule (never a new exit for a slot that has one).
//!
//! Codex records are refused (`CodexUnsupported`), Codex KEEP_HOME entries
//! dropped (user decision 12-10).

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

/// Generate a strictly unique durable generation token for slot creation and reset (`N2`).
pub fn fresh_slot_generation() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("gen-{nanos}-{}-{seq}", std::process::id())
}

use crate::exit_control::BootKind;
use crate::jscompat_local::json::{JsObject, JsValue, js_trim};
use crate::jscompat_local::path as jspath;
use crate::kind::{is_codex_vm, is_host_codex_slot, is_host_runtime, stamp_vm_kind, str_or_empty};
use crate::lifecycle::Destroy;
use crate::machine_profile::valid_timezone;
use crate::naming::has_bound_exit;
use crate::schedule_state::{apply_unschedulable, derive_schedule_fields, migrate_schedule_record};
use crate::trash::{SLOT_SUBDIR, TrashError, TrashReason};
use crate::util::iso_from_ms;
use crate::vm_file::{Patch, is_valid_vm_id};

use super::{Done, SlotLifecycle, StartOpts, StepError, pending_auto_stop};

/// `KEEP_HOME` (vm-recreate.mjs:44).
pub const KEEP_HOME: [&str; 16] = [
    "cli-home/.claude.json",
    "cli-home/.claude/.claude.json",
    "cli-home/.claude/settings.json",
    "cli-home/.claude/settings.local.json",
    "cli-home/.claude/claude.setting",
    "cli-home/.claude/kin-identity.json",
    "cli-home/.claude/telemetry",
    "cli-home/.claude/credentials.json",
    "cli-home/.claude/credentials.json.lock",
    "cli-home/.claude/.credentials.json",
    "cli-home/.codex/auth.json",
    "codex-credentials.json",
    crate::siwc::CREDENTIAL_FILE,
    "run/codex-installation-id",
    "machine-id",
    "kvm/fingerprint",
];

/// Identity generators of a traits reset (S2 identity package; random parts).
pub trait IdentitySource: Send + Sync {
    /// `assignComputerFingerprint(projectRoot, prev, { taken })` → the generated pack
    /// (hostname, guest_machine_id, device_id, session_id, sku, linux_kernel,
    /// timezone, locale, generated_at, reset_at, username?, guest_uid?, guest_gid?).
    /// `Err` = kin-computer missing / failed / collision (Node throws; the reset stops).
    fn computer_pack(&self, prev: &JsObject) -> Result<JsObject, StepError>;
    /// `regenerateMachineIdentity(machine)`: new MAC / SMBIOS / disk serial, sizing kept.
    fn regenerate_machine(&self, machine: Option<&JsObject>) -> JsObject;
    /// `projectProfileToVmFingerprint(profile, fingerprint)`.
    fn project_profile(&self, profile: &JsObject, fingerprint: &JsObject) -> JsObject;
    /// `deriveSlotMachineProfile(...)` for the rotated 3-OS profile of a traits reset.
    fn rotate_machine_profile(
        &self,
        prev: &JsObject,
        reseed_nonce: &str,
        timezone: &JsValue,
        locale: Option<&JsValue>,
    ) -> JsObject;
    /// `crypto.randomBytes(8).toString('hex')`.
    fn nonce_hex(&self) -> String;
    /// `createUnifiedComputerIdentity({ provider: "codex", platform: "linux", ... })`.
    /// Returns `Ok(Some(profile))` when unified identity was created, `Ok(None)` when
    /// `kin-computer` is absent (caller falls back to a UUIDv4 `device_id`/`installation_id`).
    /// `proxy_geo` / `proxy_ip`: `resolveProxyGeoAndIp` of the bound exit (pool row first).
    fn ensure_codex_identity(
        &self,
        _id: &str,
        _vm: &JsObject,
        _explicit_geo: Option<&JsValue>,
        _proxy_geo: Option<&JsValue>,
        _proxy_ip: Option<&str>,
    ) -> Result<Option<JsObject>, StepError> {
        Ok(None)
    }
    /// Whether [`Self::computer_pack`] can rebuild `prev`'s computer, checked before the slot is
    /// torn down: a pinned spec / corpus copy that is missing or altered, or a kin-computer that
    /// cannot take it, refuses the reset (409) while the slot still runs.
    fn preflight_rebuild(&self, _prev: &JsObject) -> Result<(), StepError> {
        Ok(())
    }
}

/// `applyGeneratedFingerprint(prev, generated)` (identity/workstation-fingerprint.mjs:88).
pub fn apply_generated_fingerprint(prev: &JsObject, generated: &JsObject) -> JsObject {
    let mut next = prev.clone();
    fn put(next: &mut JsObject, k: &str, v: Option<&JsValue>) {
        match v {
            Some(v) => next.set(k, v.clone()),
            // `undefined`: dropped by JSON.stringify.
            None => {
                next.remove(k);
            }
        }
    }
    for k in [
        "hostname",
        "guest_machine_id",
        "device_id",
        "session_id",
        "sku",
        "linux_kernel",
        "timezone",
        "locale",
    ] {
        put(&mut next, k, generated.get(k));
    }
    next.remove("macos_persona");
    next.set("source", "generated");
    put(&mut next, "generated_at", generated.get("generated_at"));
    let reset = generated
        .get("reset_at")
        .filter(|v| v.truthy())
        .or_else(|| generated.get("generated_at"));
    match reset {
        Some(v) => next.set("reset_at", v.clone()),
        None => {
            next.remove("reset_at");
        }
    }
    if let Some(u) = generated.get("username") {
        if crate::kind::is_valid_slot_username(u) {
            next.set("username", u.clone());
        }
    }
    if generated.get("kvm_custom_user") == Some(&JsValue::Bool(true)) {
        next.set("kvm_custom_user", true);
    }
    for k in ["guest_uid", "guest_gid"] {
        if let Some(JsValue::Number(n)) = generated.get(k) {
            if n.fract() == 0.0 && *n > 0.0 {
                next.set(k, *n);
            }
        }
    }
    for k in ["official_machine_id", "official_user_id", "identity_source"] {
        next.remove(k);
    }
    next
}

fn plain(v: Option<&JsValue>) -> Option<&JsObject> {
    match v {
        Some(JsValue::Object(o)) => Some(o),
        _ => None,
    }
}

fn num(v: Option<&JsValue>) -> f64 {
    crate::engine::js_number(v)
}

fn is_int_value(v: Option<&JsValue>) -> Option<f64> {
    let n = num(v);
    (n.is_finite() && n.fract() == 0.0).then_some(n)
}

fn minutes_of(v: Option<&JsValue>) -> Option<u32> {
    let s = js_trim(
        &v.filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_default(),
    )
    .to_string();
    let b = s.as_bytes();
    if b.len() != 5 || b[2] != b':' {
        return None;
    }
    let h: u32 = s[0..2].parse().ok()?;
    let m: u32 = s[3..5].parse().ok()?;
    (s[0..2].bytes().all(|c| c.is_ascii_digit())
        && s[3..5].bytes().all(|c| c.is_ascii_digit())
        && h <= 23
        && m <= 59)
        .then_some(h * 60 + m)
}

/// `activeHoursOf({ policy })` (pool/active-hours.mjs:68).
pub fn active_hours_of(policy: &JsObject) -> Option<JsObject> {
    let raw = plain(policy.get("active_hours"))?;
    let start = minutes_of(raw.get("start"))?;
    let end = minutes_of(raw.get("end"))?;
    if start == end {
        return None;
    }
    let mut out = JsObject::new();
    out.set("start", format!("{:02}:{:02}", start / 60, start % 60));
    out.set("end", format!("{:02}:{:02}", end / 60, end % 60));
    let zone = valid_timezone(
        &raw.get("timezone")
            .map(JsValue::to_js_string)
            .unwrap_or_default(),
    );
    if !zone.is_empty() {
        out.set("timezone", zone);
    }
    if let Some(JsValue::Array(days)) = raw.get("days") {
        let mut seen: Vec<f64> = Vec::new();
        for d in days {
            let n = num(Some(d));
            if n.fract() == 0.0 && (0.0..=6.0).contains(&n) && !seen.contains(&n) {
                seen.push(n);
            }
        }
        if !seen.is_empty() {
            seen.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            out.set(
                "days",
                JsValue::Array(seen.into_iter().map(JsValue::from).collect()),
            );
        }
    }
    Some(out)
}

/// `manualScheduleLevelOf(vm)`.
fn manual_level(policy: &JsObject) -> Option<f64> {
    let v = policy.get("priority")?;
    if v.is_null() {
        return None;
    }
    let raw = js_trim(&v.to_js_string()).to_lowercase();
    if raw.is_empty() || raw == "auto" {
        return None;
    }
    let n = num(Some(v));
    (n.fract() == 0.0 && (1.0..=10.0).contains(&n)).then_some(n)
}

/// `pickScheduleFields(prev)` (pool/schedule-state.mjs:309).
fn pick_schedule_fields(prev: &JsObject) -> JsObject {
    let mut copy = JsObject::new();
    for k in [
        "schedulable",
        "schedule_manual",
        "schedule_disabled_reason",
        "schedule_disabled_detail",
        "schedule_updated_at",
    ] {
        if let Some(v) = prev.get(k) {
            copy.set(k, v.clone());
        }
    }
    for k in [
        "schedule_off",
        "schedule_off_reason",
        "unschedulable",
        "schedule_hold",
    ] {
        if let Some(v) = prev.get(k).filter(|v| !v.is_null()) {
            copy.set(k, v.clone());
        }
    }
    migrate_schedule_record(&mut copy);
    let mut out = JsObject::new();
    for k in [
        "schedule_off",
        "schedule_off_reason",
        "unschedulable",
        "schedule_hold",
    ] {
        if let Some(v) = copy.get(k).filter(|v| !v.is_null()) {
            out.set(k, v.clone());
        }
    }
    out
}

fn kept_claude(prev: &JsObject) -> JsObject {
    let mut c = plain(prev.get("claude")).cloned().unwrap_or_default();
    for k in [
        "access_token",
        "refresh_token",
        "accessToken",
        "refreshToken",
        "api_key",
    ] {
        c.remove(k);
    }
    c
}

fn kept_codex(prev: &JsObject) -> Option<JsObject> {
    let mut c = plain(prev.get("codex")).cloned()?;
    for k in ["access_token", "refresh_token", "id_token"] {
        c.remove(k);
    }
    Some(c)
}

fn recreated_machine(prev: &JsObject, keep: bool, ids: &dyn IdentitySource) -> Option<JsObject> {
    if is_host_runtime(&JsValue::Object(prev.clone())) {
        return None;
    }
    let machine = plain(prev.get("machine"));
    let kvm = prev
        .get("runtime")
        .and_then(|r| r.get("type"))
        .and_then(JsValue::as_str)
        == Some("kvm");
    if keep {
        if let Some(m) = machine {
            if !kvm
                || (m.get("mac").is_some_and(JsValue::truthy)
                    && m.get("disk_serial").is_some_and(JsValue::truthy))
            {
                return Some(m.clone());
            }
        }
    }
    (machine.is_some() || kvm).then(|| ids.regenerate_machine(machine))
}

/// `buildRecreatedVmRecord(prev, generated, { mode })` for a Claude slot.
/// `now_ms` = `Date.now()`; `pack` = `assignComputerFingerprint(...)` (traits only).
pub fn build_recreated_vm_record(
    prev: &JsObject,
    keep: bool,
    pack_in: Option<&JsObject>,
    now_ms: i64,
    ids: &dyn IdentitySource,
) -> JsObject {
    let empty = JsObject::new();
    let policy = plain(prev.get("policy")).unwrap_or(&empty);
    let prev_fp = plain(prev.get("fingerprint")).cloned().unwrap_or_default();
    let truthy = |v: Option<&JsValue>| v.filter(|v| v.truthy()).cloned();
    let pack: JsObject = if keep {
        let mut p = prev_fp.clone();
        let tz = valid_timezone(&str_or_empty(prev.get("timezone")));
        p.set(
            "timezone",
            if tz.is_empty() {
                truthy(prev_fp.get("timezone")).unwrap_or(JsValue::Null)
            } else {
                JsValue::from(tz)
            },
        );
        match truthy(prev.get("locale")).or_else(|| prev_fp.get("locale").cloned()) {
            Some(l) => p.set("locale", l),
            None => {
                p.remove("locale");
            }
        }
        p
    } else {
        pack_in.cloned().unwrap_or_default()
    };
    let now_iso = iso_from_ms(now_ms);
    let now = if keep {
        now_iso.clone()
    } else {
        truthy(pack.get("reset_at"))
            .map(|v| v.to_js_string())
            .unwrap_or_else(|| now_iso.clone())
    };
    let max_conc = {
        let n = num(policy.get("maxConcurrency"));
        if n.is_finite() {
            n.clamp(0.0, 128.0)
        } else {
            20.0
        }
    };
    let max_rpm = {
        let n = num(policy.get("maxRpm"));
        if n.is_finite() {
            n.clamp(0.0, 1e6)
        } else {
            0.0
        }
    };
    let weight = match policy.get("weight") {
        None | Some(JsValue::Null) => 10.0,
        Some(JsValue::String(s)) if s.is_empty() => 10.0,
        v => {
            let n = num(v);
            if n.is_finite() {
                n.clamp(1.0, 100.0)
            } else {
                10.0
            }
        }
    };
    let allowed: Vec<String> = match policy.get("allowed_models") {
        Some(JsValue::Array(a)) => {
            let mut out: Vec<String> = Vec::new();
            for v in a {
                let s = js_trim(&if v.truthy() {
                    v.to_js_string()
                } else {
                    String::new()
                })
                .to_string();
                if !s.is_empty() && !out.contains(&s) {
                    out.push(s);
                }
            }
            out
        }
        _ => Vec::new(),
    };
    let prev_tz = valid_timezone(&str_or_empty(prev.get("timezone")));
    let pack_tz = valid_timezone(&str_or_empty(pack.get("timezone")));
    let timezone = if !prev_tz.is_empty() {
        JsValue::from(prev_tz)
    } else if !pack_tz.is_empty() {
        JsValue::from(pack_tz)
    } else {
        JsValue::Null
    };
    let locale: Option<JsValue> =
        truthy(prev.get("locale")).or_else(|| pack.get("locale").cloned());
    let prev_gen = is_int_value(prev.get("profile_generation"))
        .map(|n| n.max(0.0))
        .unwrap_or(0.0);
    let next_gen = if keep { prev_gen } else { prev_gen + 1.0 };
    let prev_epoch = is_int_value(prev.get("slot_epoch"))
        .map(|n| n.max(0.0))
        .unwrap_or(0.0);
    let next_epoch = if keep { prev_epoch } else { prev_epoch + 1.0 };
    let prev_val = JsValue::Object(prev.clone());
    let is_codex = is_codex_vm(&prev_val);
    let host_runtime = is_host_runtime(&prev_val);
    let had_3os = !is_codex
        && (plain(prev.get("machine_profile")).is_some()
            || prev.get("machine_profile_opt_in") == Some(&JsValue::Bool(true))
            || prev.get("machine_profile_mode").and_then(JsValue::as_str) == Some("3os"));
    let reseed: Option<String> = if keep {
        prev.get("profile_reseed_nonce")
            .and_then(JsValue::as_str)
            .map(|s| js_trim(s).to_string())
            .filter(|s| !s.is_empty())
    } else if had_3os {
        Some(format!("gen-{next_gen}-{}", ids.nonce_hex()))
    } else {
        None
    };
    let rotated = (!keep && had_3os).then(|| {
        ids.rotate_machine_profile(
            prev,
            reseed.as_deref().unwrap_or(""),
            &timezone,
            locale.as_ref(),
        )
    });

    let mut next = JsObject::new();
    next.set("id", prev.get("id").cloned().unwrap_or(JsValue::Null));
    if let Some(n) = prev.get("name") {
        next.set("name", n.clone());
    }
    next.set("status", "stopped");
    if host_runtime {
        if let Some(k) = truthy(prev.get("kernel")) {
            next.set("kernel", k);
        }
    } else {
        next.set(
            "kernel",
            truthy(prev.get("kernel")).unwrap_or_else(|| JsValue::from("ubuntu-24.04")),
        );
    }
    next.set("timezone", timezone.clone());
    next.set(
        "timezone_source",
        truthy(prev.get("timezone_source")).unwrap_or_else(|| JsValue::from("auto")),
    );
    if let Some(l) = &locale {
        next.set("locale", l.clone());
    }
    next.set(
        "region",
        truthy(prev.get("region")).unwrap_or(JsValue::Null),
    );
    next.set("note", truthy(prev.get("note")).unwrap_or(JsValue::Null));
    next.set("proxy", truthy(prev.get("proxy")).unwrap_or(JsValue::Null));
    let mut pol = JsObject::new();
    pol.set("maxConcurrency", max_conc);
    pol.set("maxRpm", max_rpm);
    if policy.get("rpmOverride") == Some(&JsValue::Bool(true)) {
        pol.set("rpmOverride", true);
    }
    pol.set("weight", weight);
    if policy.get("weightPinned") == Some(&JsValue::Bool(true)) {
        pol.set("weightPinned", true);
    }
    if let Some(p) = manual_level(policy) {
        pol.set("priority", p);
    }
    pol.set("inflight", 0.0);
    if !allowed.is_empty() {
        pol.set(
            "allowed_models",
            JsValue::Array(allowed.into_iter().map(JsValue::from).collect()),
        );
    }
    if let Some(q @ (JsValue::Object(_) | JsValue::Array(_))) = policy.get("quota") {
        pol.set("quota", q.clone());
    }
    if let Some(ah) = active_hours_of(policy) {
        pol.set("active_hours", ah);
    }
    next.set("policy", pol);
    next.set(
        "claude",
        if keep {
            kept_claude(prev)
        } else {
            JsObject::new()
        },
    );
    if had_3os {
        next.set("machine_profile_opt_in", true);
    }
    if !is_codex && (had_3os || prev.contains_key("machine_profile_mode")) {
        next.set("machine_profile_mode", "linux");
    }
    if next_gen > 0.0 {
        next.set("profile_generation", next_gen);
    }
    if let Some(r) = &reseed {
        next.set("profile_reseed_nonce", r.clone());
    }
    if next_epoch > 0.0 {
        next.set("slot_epoch", next_epoch);
    }
    let prev_id = prev
        .get("id")
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    let kept_mp = (keep && !is_codex)
        .then(|| plain(prev.get("machine_profile")))
        .flatten()
        .map(|mp| crate::machine_profile::coerce_legacy_profile_to_linux(mp, &prev_id));
    if let Some(mp) = &kept_mp {
        next.set("machine_profile", mp.clone());
    } else if let Some(mp) = &rotated {
        next.set("machine_profile", mp.clone());
    }
    let fingerprint = if !keep {
        let mut g = pack.clone();
        g.set("timezone", timezone.clone());
        match &locale {
            Some(l) => g.set("locale", l.clone()),
            None => {
                g.remove("locale");
            }
        }
        g.set("reset_at", now.clone());
        let fresh = apply_generated_fingerprint(&JsObject::new(), &g);
        match &rotated {
            Some(mp) => ids.project_profile(mp, &fresh),
            None => fresh,
        }
    } else {
        let mut base = pack.clone();
        base.set("timezone", timezone.clone());
        match &locale {
            Some(l) => base.set("locale", l.clone()),
            None => {
                base.remove("locale");
            }
        }
        let mut projected = match &kept_mp {
            Some(mp) => ids.project_profile(mp, &base),
            None => base,
        };
        projected.remove("macos_persona");
        if let Some(g) = prev_fp.get("guest_machine_id").filter(|v| v.truthy()) {
            projected.set("guest_machine_id", g.clone());
        }
        projected
    };
    if !is_host_codex_slot(&prev_val) {
        next.set("fingerprint", fingerprint);
    }
    next.set(
        "stats",
        if keep {
            plain(prev.get("stats")).cloned().unwrap_or_default()
        } else {
            JsObject::new()
        },
    );
    next.set(
        "created_at",
        truthy(prev.get("created_at")).unwrap_or_else(|| JsValue::from(now.clone())),
    );
    next.set("updated_at", now.clone());
    // N2: Always rotate `slot_generation` on reset/recreation so B4 deferred cleanup can
    // unambiguously distinguish the rebuilt remote directory from any prior archived slot.
    next.set("slot_generation", fresh_slot_generation());
    next.set("proxy_cli_enabled", has_bound_exit(prev.get("proxy")));
    next.set(
        "seed_policy",
        default_seed_policy(plain(prev.get("seed_policy").filter(|v| v.truthy()))),
    );
    let mut rt = JsObject::new();
    if host_runtime {
        rt.set("type", "host");
    } else {
        rt.set(
            "type",
            if prev
                .get("runtime")
                .and_then(|r| r.get("type"))
                .and_then(JsValue::as_str)
                == Some("kvm")
            {
                "kvm"
            } else {
                "docker"
            },
        );
        if let Some(a) = prev
            .get("runtime")
            .and_then(|r| r.get("arch"))
            .filter(|v| v.truthy())
        {
            rt.set("arch", a.clone());
        }
    }
    next.set("runtime", rt);
    if let Some(m) = recreated_machine(prev, keep, ids) {
        next.set("machine", m);
    }
    if let Some(v) = prev.get("proxy_required") {
        next.set("proxy_required", v.clone());
    }
    for k in [
        "inference_engine",
        "dataplane",
        "crag_kernel_version",
        "persona_preset",
        // A slot built from a hand-filled spec / user corpus rebuilds from its pinned copy.
        "computer_source",
        "computer_spec_id",
        "computer_db_id",
        "computer_spec_snapshot",
        "node_id",
        "owner_user_id",
        "origin",
    ] {
        if let Some(v) = prev.get(k).filter(|v| v.truthy()) {
            next.set(k, v.clone());
        }
    }
    if !is_codex {
        for k in ["computer_os", "target_computer_os"] {
            if let Some(os) = crate::machine_spec::coerce_legacy_computer_os(
                prev.get(k).and_then(JsValue::as_str),
            ) {
                next.set(k, os);
            }
        }
    }
    if keep {
        if let Some(v) = prev.get("subscription_expires_at").filter(|v| v.truthy()) {
            next.set("subscription_expires_at", v.clone());
            if let Some(a) = prev
                .get("subscription_expires_account")
                .filter(|v| v.truthy())
            {
                next.set("subscription_expires_account", a.clone());
            }
        }
    }
    let has_kept = if is_codex {
        prev.get("codex")
            .and_then(|c| c.get("has_access"))
            .is_some_and(JsValue::truthy)
            || prev
                .get("codex")
                .and_then(|c| c.get("has_refresh"))
                .is_some_and(JsValue::truthy)
            || prev.get("has_token").is_some_and(JsValue::truthy)
    } else {
        prev.get("claude")
            .and_then(|c| c.get("has_access"))
            .is_some_and(JsValue::truthy)
    };
    if keep && has_kept {
        next.assign(&pick_schedule_fields(prev));
    } else {
        let _ = apply_unschedulable(&mut next, "no_credential", None, now_ms);
    }
    derive_schedule_fields(&mut next, true);
    stamp_vm_kind(&mut next, &prev_val);
    if keep && is_codex {
        if let Some(c) = kept_codex(prev) {
            next.set("codex", c);
        }
        if let Some(d) = prev.get("device_id").filter(|v| v.truthy()) {
            next.set("device_id", d.clone());
        }
    }
    next
}

/// `defaultSeedPolicy(partial)` (protocol/seed-policy.mjs:153).
pub fn default_seed_policy(partial: Option<&JsObject>) -> JsObject {
    let empty = JsObject::new();
    let p = partial.unwrap_or(&empty);
    let disabled = p.get("telemetry_disabled") != Some(&JsValue::Bool(false));
    let mut o = JsObject::new();
    o.set("telemetry_disabled", disabled);
    o.set("disable_nonessential_traffic", !disabled);
    o.set("grove_enabled", false);
    o.set("do_not_track", disabled);
    o.set(
        "reject_client_settings",
        p.get("reject_client_settings") != Some(&JsValue::Bool(false)),
    );
    o.set(
        "reject_client_metadata_identity",
        p.get("reject_client_metadata_identity") != Some(&JsValue::Bool(false)),
    );
    o.set(
        "theme",
        p.get("theme")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| JsValue::from("dark")),
    );
    o.set(
        "extra_env",
        match p.get("extra_env") {
            Some(v @ (JsValue::Object(_) | JsValue::Array(_))) => v.clone(),
            _ => JsValue::Object(JsObject::new()),
        },
    );
    o.set(
        "claude_setting",
        match p.get("claude_setting") {
            Some(JsValue::String(s)) => {
                let t = s.replace("\r\n", "\n").replace('\r', "\n");
                JsValue::from(t.trim_end_matches('\n').to_string())
            }
            _ => JsValue::from("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1"),
        },
    );
    o.set(
        "settings_json_override",
        match p.get("settings_json_override") {
            Some(v @ (JsValue::Object(_) | JsValue::Array(_))) => v.clone(),
            _ => JsValue::Null,
        },
    );
    o
}

/// A recycle-bin failure as the route's error (`slot_trash_failed`, 500). The message says
/// whether the slot is untouched.
fn trash_failed(e: &TrashError) -> StepError {
    StepError::new(500, "slot_trash_failed", &e.to_string())
}

/// Copy one kept entry, keeping modes and owners (`copyKept`).
fn copy_kept(src: &Path, dest: &Path) -> std::io::Result<()> {
    let st = fs::symlink_metadata(src)?;
    if st.file_type().is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(src)?, dest)?;
        let _ = std::os::unix::fs::lchown(dest, Some(st.uid()), Some(st.gid()));
        return Ok(());
    }
    if st.is_dir() {
        fs::create_dir_all(dest)?;
        let mut names: Vec<_> = fs::read_dir(src)?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .collect();
        names.sort();
        for n in names {
            copy_kept(&src.join(&n), &dest.join(&n))?;
        }
    } else {
        fs::copy(src, dest)?;
    }
    fs::set_permissions(dest, fs::Permissions::from_mode(st.mode() & 0o777))?;
    let _ = std::os::unix::fs::chown(dest, Some(st.uid()), Some(st.gid()));
    Ok(())
}

impl SlotLifecycle {
    /// `DELETE /vms/:id[?force=1]`.
    pub(crate) async fn delete_route(
        &self,
        id: &str,
        force: bool,
        actor: &str,
    ) -> Result<Done, StepError> {
        if !is_valid_vm_id(id) {
            return Err(StepError::new(400, "invalid_vm_id", "invalid vm id"));
        }
        let vm = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        let active = self.active_vm_id();
        if active.as_deref() == Some(id) && self.other_slot_exists(id) {
            return Err(StepError::new(
                409,
                "active_vm",
                "cannot delete active VM, switch active first",
            ));
        }
        if force && vm.get("node_id").is_none_or(|v| !v.truthy()) {
            return Err(StepError::new(
                400,
                "force_delete_local_slot",
                "本机槽位不能强制删除",
            ));
        }
        // SLOTDEL: the recycle-bin entry first. It proves the slot's files can be renamed into
        // the bin (same filesystem) before anything irreversible happens; a refusal here leaves
        // the container, the exit binding, the record and the PG row exactly as they were.
        let prepared = self
            .deps
            .trash
            .prepare(id, TrashReason::Delete, actor)
            .map_err(|e| trash_failed(&e))?;
        let (gone, node_state) = if force {
            // `forgetNodeSlot`: the cluster manager must confirm the node is unreachable; then
            // only local relays go, the node's container is never touched, and the slot is
            // forgotten as if the node had confirmed the teardown (DIFFERENCES.md S6-10).
            let Some(cluster) = &self.deps.cluster else {
                self.deps.trash.abandon(prepared);
                return Err(StepError::new(503, "cluster_unavailable", "集群未初始化"));
            };
            let node_id = vm
                .get("node_id")
                .map(JsValue::to_js_string)
                .unwrap_or_default();
            let state = match cluster.confirm_node_unreachable(&node_id).await {
                Ok(s) => s,
                Err(e) => {
                    self.deps.trash.abandon(prepared);
                    return Err(e);
                }
            };
            cluster.drop_slot_relays(id);
            (
                Destroy {
                    ok: true,
                    action: "skipped".into(),
                    ..Default::default()
                },
                Some(state),
            )
        } else {
            let gone = self.deps.runtime.destroy(&vm, true).await;
            if !gone.ok {
                self.deps.trash.abandon(prepared);
                return Err(StepError::new(
                    gone.http_status.unwrap_or(409),
                    gone.code.as_deref().unwrap_or("vm_destroy_failed"),
                    gone.error.as_deref().unwrap_or("VM teardown failed"),
                ));
            }
            (gone, None)
        };
        // Record + vms/<id>/ into the bin (24 h), all or nothing. A failure here (after a
        // confirmed teardown) leaves the slot a stopped slot with its exit, record and PG row;
        // deleting it again finishes the job.
        let entry = self.commit_after_teardown(prepared, &vm, !force).await?;
        self.forget_after_trash(id, &vm, entry, gone, node_state)
            .await
    }

    /// Everything after the slot's files are in the recycle bin: exit, trackers, active pointer,
    /// PG row. `node_state` marks a forced delete of a node slot.
    async fn forget_after_trash(
        &self,
        id: &str,
        vm: &JsObject,
        entry: crate::trash::TrashEntry,
        gone: Destroy,
        node_state: Option<String>,
    ) -> Result<Done, StepError> {
        let vm = vm.clone();
        let actor = entry.actor.clone();
        let actor = actor.as_str();
        // Only this slot leaves its exit row (`unbindVm(id)`); other slots on the same SOCKS5
        // keep theirs. Done only now that the record is gone: no path re-binds a slot without
        // a record, so this cannot be undone by a failure further down.
        self.deps.exit.slot_deleted(id);
        let provider = Self::provider_of(&vm);
        if let Some(p) = pending_auto_stop(&vm) {
            self.auto_close_cancelled(&vm, id, &p, "vm_deleted", actor);
        }
        let mut ev = JsObject::new();
        ev.set("slotId", id);
        ev.set("provider", provider);
        ev.set("status", "deleted");
        ev.set("reason", "vm_deleted");
        ev.set("actor", actor);
        self.deps.events.credential_ended(ev);
        self.deps.scheduler.mark_slot_inactive(id, provider);
        self.deps.panel.supplier_tag_remove(id);
        self.deps.panel.test_schedule_remove(id);
        // P1-5 + P2-2 (N3): Serialize `active.json` clear through the shared pointer lock,
        // emit `active_cleared()` ONLY after confirmed removal on disk, and record any lock/unlink
        // error in the response metadata so disk and runtime never silently disagree!
        let active_path = jspath::join(&[&self.deps.project_root, "vms", "active.json"]);
        let active_pointer_error = crate::vm_file::clear_active_pointer_if_matches(
            &active_path,
            id,
            || self.active_vm_id(),
            || self.deps.panel.active_cleared(),
        )
        .err();
        // Second half of the double delete: the PG mirror row. A failure is
        // queued by the mirror (persistent) and reported, never ignored.
        let pg = self.deps.mirror.delete(id).await;
        let chat = jspath::join(&[&self.deps.project_root, "vms", &format!("{id}-chat.json")]);
        let _ = fs::remove_file(chat);
        if is_codex_vm(&JsValue::Object(vm.clone())) {
            let computer_dir = jspath::join(&[&self.deps.project_root, "data", "computers", id]);
            let _ = fs::remove_dir_all(computer_dir);
        }
        let mut extra = JsObject::new();
        extra.set("deleted", id);
        extra.set("trash_entry", entry.entry.clone());
        extra.set("trash_expires_at_ms", entry.expires_at_ms as f64);
        if let Some(err) = active_pointer_error {
            extra.set("active_pointer_error", err);
        }
        if gone.reclaim_pending {
            extra.set("reclaim_pending", true);
        }
        if let Some(state) = node_state {
            extra.set("remote_teardown", "skipped");
            extra.set("node_state", state);
        }
        if let Err(e) = pg {
            extra.set("pg_delete_pending", e);
        }
        Ok(Done {
            vm: None,
            extra,
            status: 200,
        })
    }

    fn active_vm_id(&self) -> Option<String> {
        let p = jspath::join(&[&self.deps.project_root, "vms", "active.json"]);
        let v = crate::jscompat_local::json::parse(&fs::read_to_string(p).ok()?).ok()?;
        v.get("active_vm")
            .filter(|v| !v.is_null())
            .map(JsValue::to_js_string)
    }

    fn other_slot_exists(&self, id: &str) -> bool {
        crate::vm_file::list_vm_record_files(&self.deps.store.vms_dir())
            .iter()
            .any(|f| f.trim_end_matches(".json") != id)
    }

    async fn commit_after_teardown(
        &self,
        prepared: crate::trash::Prepared,
        prev: &JsObject,
        destroyed: bool,
    ) -> Result<crate::trash::TrashEntry, StepError> {
        match self.deps.trash.commit(prepared) {
            Ok(entry) => Ok(entry),
            Err(e) => {
                let err = trash_failed(&e);
                // A failed bin move leaves the live record in place after remote teardown.
                // Reuse reset recovery so the new generation also reaches the PG mirror.
                if destroyed && prev.get("node_id").is_some_and(JsValue::truthy) {
                    return Err(self.roll_back_reset(prev, None, err).await);
                }
                Err(err)
            }
        }
    }

    /// `recreateVmFiles(projectRoot, prev, { mode })` with the recycle bin. `prepared` is the
    /// bin entry [`Self::reset_route`] made before the teardown (`None`: no `vms/<id>/`).
    /// Returns the rebuilt record and the bin entry holding the old tree: the caller keeps it
    /// as the backup until the slot is up again ([`Self::roll_back_reset`] on any failure).
    async fn recreate_files(
        &self,
        prev: &JsObject,
        keep: bool,
        prepared: Option<crate::trash::Prepared>,
    ) -> Result<(JsObject, Option<crate::trash::TrashEntry>), StepError> {
        let id = str_or_empty(prev.get("id"));
        let slot_dir = Path::new(&self.deps.project_root).join("vms").join(&id);
        let entry = match prepared {
            Some(p) => Some(self.commit_after_teardown(p, prev, true).await?),
            None => None,
        };
        match self
            .rebuild_files(prev, keep, entry.as_ref(), &slot_dir)
            .await
        {
            Ok(vm) => Ok((vm, entry)),
            Err(e) => Err(self.roll_back_reset(prev, entry.as_ref(), e).await),
        }
    }

    /// Undo a reset that failed after the teardown (rebuild, exit boot or start): whatever was
    /// rebuilt goes, the old tree comes back from the bin entry, the old record is written back,
    /// and only then is the entry removed. Returns the error to answer with: `err` itself, or
    /// `reset_rollback_failed` when the old tree or record could not be put back — the bin entry
    /// is then kept with its `record.json` and `computer-spec/` backups (Codex round 3 P1-5).
    async fn roll_back_reset(
        &self,
        prev: &JsObject,
        entry: Option<&crate::trash::TrashEntry>,
        err: StepError,
    ) -> StepError {
        let id = str_or_empty(prev.get("id"));
        let slot_dir = Path::new(&self.deps.project_root).join("vms").join(&id);
        if let Some(entry) = entry {
            if !self.put_back_reset_tree(&slot_dir, entry) {
                return StepError::new(
                    500,
                    "reset_rollback_failed",
                    &format!(
                        "{}；旧槽位目录未能放回，回收站条目 {} 已保留",
                        err.message, entry.entry
                    ),
                );
            }
        }
        let mut restored = prev.clone();
        if prev.get("node_id").is_some_and(JsValue::truthy) {
            // Remote teardown retired this directory generation even when rebuilding failed.
            restored.set("slot_generation", fresh_slot_generation());
        }
        if self.read(&id).as_ref() != Some(&restored) {
            if let Err(w) = self.write(&id, &restored).await {
                let kept = entry.map_or(String::new(), |e| {
                    format!("，回收站条目 {} 已保留", e.entry)
                });
                return StepError::new(
                    500,
                    "reset_rollback_failed",
                    &format!("{}；旧槽位记录写回失败：{}{kept}", err.message, w.message),
                );
            }
        }
        if let Some(entry) = entry {
            let _ = fs::remove_dir_all(Path::new(&self.deps.trash.trash_dir()).join(&entry.entry));
        }
        err
    }

    /// The part of [`Self::recreate_files`] after the old tree is in the bin.
    async fn rebuild_files(
        &self,
        prev: &JsObject,
        keep: bool,
        entry: Option<&crate::trash::TrashEntry>,
        slot_dir: &Path,
    ) -> Result<JsObject, StepError> {
        let id = str_or_empty(prev.get("id"));
        if keep {
            if let Some(e) = entry {
                let old = Path::new(&self.deps.trash.trash_dir())
                    .join(&e.entry)
                    .join(SLOT_SUBDIR);
                for rel in KEEP_HOME {
                    let src = old.join(rel);
                    if fs::symlink_metadata(&src).is_err() {
                        continue;
                    }
                    let dest = slot_dir.join(rel);
                    if let Some(parent) = dest.parent() {
                        fs::create_dir_all(parent).map_err(|e| {
                            StepError::new(500, "reset_copy_failed", &e.to_string())
                        })?;
                    }
                    copy_kept(&src, &dest)
                        .map_err(|e| StepError::new(500, "reset_copy_failed", &e.to_string()))?;
                }
                strip_credential_email(&slot_dir.join("cli-home"));
                crate::identity::computer::scrub_retired_persona_files(
                    &slot_dir.join("kvm").join("fingerprint"),
                );
            }
        }
        let prev_val = JsValue::Object(prev.clone());
        let host_runtime = is_host_runtime(&prev_val);
        let host_codex = is_host_codex_slot(&prev_val);
        let pack = if keep || host_runtime {
            None
        } else {
            Some(self.deps.identity.computer_pack(prev)?)
        };
        let mut vm = build_recreated_vm_record(
            prev,
            keep,
            pack.as_ref(),
            self.now(),
            self.deps.identity.as_ref(),
        );
        let mut refreshed_install_id: Option<String> = None;
        if host_codex && !keep {
            let comp_dir = jspath::join(&[&self.deps.project_root, "data", "computers", &id]);
            let _ = fs::remove_dir_all(&comp_dir);
            let proxy_geo = vm.get("proxy").and_then(|p| p.get("geo")).cloned();
            let bound_ip = vm
                .get("proxy")
                .and_then(|p| {
                    p.get("exit_ip")
                        .or_else(|| p.get("ip"))
                        .or_else(|| p.get("geo").and_then(|g| g.get("ip")))
                        .or_else(|| p.get("host"))
                })
                .and_then(JsValue::as_str)
                .map(|s| js_trim(s).to_string())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
            let next_rev = vm
                .get("slot_epoch")
                .and_then(JsValue::as_f64)
                .map(|e| e + 1.0)
                .unwrap_or(2.0);
            let profile = match self.deps.identity.ensure_codex_identity(
                &id,
                &vm,
                None,
                proxy_geo.as_ref(),
                bound_ip.as_deref(),
            ) {
                Ok(Some(p)) => Some(p),
                _ => crate::identity::native::init_host_codex_computer_identity(
                    &self.deps.project_root,
                    &id,
                    bound_ip.as_deref(),
                    proxy_geo.as_ref(),
                    None,
                    next_rev,
                    &self.iso_now(),
                )
                .ok()
                .and_then(|ident| ident.get("profile").and_then(JsValue::as_object).cloned()),
            };
            let iid = profile
                .as_ref()
                .and_then(|p| p.get("device"))
                .and_then(|d| d.get("installation_id"))
                .and_then(JsValue::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(super::power::uuid_v4);
            vm.set("device_id", iid.as_str());
            let mut cx = vm
                .get("codex")
                .and_then(JsValue::as_object)
                .cloned()
                .unwrap_or_default();
            cx.set("installation_id", iid.as_str());
            vm.set("codex", cx);
            refreshed_install_id = Some(iid);
        }
        if !keep {
            let account = prev
                .get("claude")
                .and_then(|c| c.get("account_uuid"))
                .or_else(|| prev.get("codex").and_then(|c| c.get("chatgpt_account_id")))
                .or_else(|| prev.get("account_uuid"))
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string);
            self.deps.scheduler.reset_session_state(
                &id,
                account.as_deref(),
                vm.get("slot_epoch").and_then(JsValue::as_f64),
            );
        }
        self.write(&id, &vm).await?;
        if host_runtime {
            let run_dir = slot_dir.join("run");
            let _ = fs::create_dir_all(&run_dir);
            let inst_path = run_dir.join("codex-installation-id");
            let write_iid = refreshed_install_id.clone().or_else(|| {
                if keep && !inst_path.exists() {
                    vm.get("codex")
                        .and_then(|c| c.get("installation_id"))
                        .or_else(|| vm.get("device_id"))
                        .and_then(JsValue::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                } else {
                    None
                }
            });
            if let Some(ref iid) = write_iid {
                let _ = crate::vm_file::write_atomic_text(
                    &inst_path.to_string_lossy(),
                    &format!("{iid}\n"),
                    Some(0o600),
                );
            }
        } else {
            let mid_path = slot_dir.join("machine-id");
            let physical = if keep {
                prev.get("fingerprint")
                    .and_then(|f| f.get("guest_machine_id"))
                    .filter(|v| v.truthy())
                    .or_else(|| {
                        vm.get("fingerprint")
                            .and_then(|f| f.get("guest_machine_id"))
                    })
            } else {
                vm.get("fingerprint")
                    .and_then(|f| f.get("guest_machine_id"))
            }
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
            if let Some(mid) = physical {
                if !keep || !mid_path.exists() {
                    crate::protocols::write_guest_machine_id(&mid_path.to_string_lossy(), &mid)
                        .map_err(|e| {
                            StepError::new(500, "machine_id_write_failed", &e.to_string())
                        })?;
                }
            }
            self.deps.runtime.seed_fresh_home(&vm).await?;
        }
        Ok(vm)
    }

    /// Undo a reset's move into the bin: anything the rebuild left in `vms/<id>/` goes and the
    /// old tree comes back from the entry. The entry itself (old `record.json`, `computer-spec/`)
    /// stays until the old record is written back ([`Self::roll_back_reset`]).
    /// `true`: the old tree is back.
    fn put_back_reset_tree(&self, slot_dir: &Path, entry: &crate::trash::TrashEntry) -> bool {
        let from = Path::new(&self.deps.trash.trash_dir())
            .join(&entry.entry)
            .join(SLOT_SUBDIR);
        if fs::symlink_metadata(&from).is_err() {
            return false;
        }
        let _ = fs::remove_dir_all(slot_dir);
        fs::rename(&from, slot_dir).is_ok()
    }

    /// `POST /vms/:id/reset { mode }` (exclusive job).
    pub(crate) async fn reset_route(
        &self,
        id: &str,
        mode: super::ResetMode,
        actor: &str,
    ) -> Result<Done, StepError> {
        let prev = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        let prev_val = JsValue::Object(prev.clone());
        let is_codex = is_codex_vm(&prev_val);
        let keep = mode == super::ResetMode::Keep;
        let prev_account = prev
            .get("claude")
            .and_then(|c| c.get("account_uuid"))
            .or_else(|| prev.get("codex").and_then(|c| c.get("chatgpt_account_id")))
            .or_else(|| prev.get("account_uuid"))
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
        // A traits reset rebuilds the computer: everything that rebuild needs is checked while
        // the slot still runs (Codex round 1 P1-5).
        if !keep && !is_host_runtime(&prev_val) {
            self.deps.identity.preflight_rebuild(&prev)?;
        }
        // SLOTDEL: the bin entry for the old tree before the teardown, so a bin that cannot take
        // it (other filesystem) refuses the reset while the slot is still running.
        let slot_dir = Path::new(&self.deps.project_root).join("vms").join(id);
        let prepared = if slot_dir.exists() {
            Some(
                self.deps
                    .trash
                    .prepare(id, TrashReason::Reset, actor)
                    .map_err(|e| trash_failed(&e))?,
            )
        } else {
            None
        };
        let gone = self.deps.runtime.destroy(&prev, !keep).await;
        if !gone.ok {
            if let Some(p) = prepared {
                self.deps.trash.abandon(p);
            }
            return Err(StepError::new(
                500,
                gone.code.as_deref().unwrap_or("vm_destroy_failed"),
                gone.error.as_deref().unwrap_or("destroy failed"),
            ));
        }
        let (mut vm, backup) = match self.recreate_files(&prev, keep, prepared).await {
            Ok(v) => v,
            Err(err) => {
                // Container is already gone; leave the rolled-back record stopped,
                // unschedulable and carrying the destroy action (same as exit.boot / !boot.ok).
                self.patch(id, |r| {
                    r.set("status", "stopped");
                    Patch::Mutated
                })
                .await;
                let msg: String = if err.message.is_empty() {
                    err.code.as_str()
                } else {
                    err.message.as_str()
                }
                .chars()
                .take(240)
                .collect();
                let mut d = JsObject::new();
                d.set("message", msg);
                self.mark_unschedulable(id, "runtime_start_failed", Some(JsValue::Object(d)))
                    .await;
                self.note_reset_failure(id, &gone.action);
                return Err(err);
            }
        };
        if !keep {
            if let Some(p) = pending_auto_stop(&prev) {
                self.auto_close_cancelled(&prev, id, &p, "vm_reset", actor);
            }
            let mut ev = JsObject::new();
            ev.set("slotId", id);
            ev.set("provider", Self::provider_of(&prev));
            ev.set("status", "unloaded");
            ev.set("reason", "vm_reset");
            ev.set("actor", actor);
            self.deps.events.credential_ended(ev);
            self.deps
                .scheduler
                .delete_sticky(if is_codex { "codex_vm" } else { "claude_vm" }, id);
            if is_codex && !is_host_codex_slot(&prev_val) {
                let computer_dir =
                    jspath::join(&[&self.deps.project_root, "data", "computers", id]);
                let _ = fs::remove_dir_all(computer_dir);
            }
            self.deps.scheduler.reset_session_state(
                id,
                prev_account.as_deref(),
                vm.get("slot_epoch").and_then(JsValue::as_f64),
            );
        }
        self.deps.credentials.invalidate_live_cache();
        let owner = vm
            .get("owner_user_id")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
        let mut extra = JsObject::new();
        extra.set("destroyed", gone.action.clone());
        extra.set("mode", if keep { "keep" } else { "traits" });
        if let Err(e) = self
            .deps
            .exit
            .boot(id, BootKind::ResetRebuild, owner.as_deref())
        {
            let mut err = super::power::exit_error(e);
            if err.code == "proxy_required" {
                // The reset route's own wording (panel-routes.mjs:7678), not powerOnSlot's.
                err.message = "No healthy SOCKS5 is available for this VM".into();
            }
            // The old tree and record come back (Codex round 2 P1-5), then stay stopped.
            let err = self.roll_back_reset(&prev, backup.as_ref(), err).await;
            self.note_reset_failure(id, &gone.action);
            vm = self
                .patch(id, |r| {
                    r.set("status", "stopped");
                    Patch::Mutated
                })
                .await
                .unwrap_or(vm);
            // The exit controller already marked `proxy_required` for an unusable bound exit.
            if !vm
                .get("unschedulable")
                .is_some_and(|u| str_or_empty(u.get("reason")) == "proxy_required")
            {
                self.mark_unschedulable(id, "proxy_required", None).await;
            }
            let _ = vm;
            return Err(err);
        }
        let vm = self.read(id).unwrap_or(vm);
        let boot = self
            .deps
            .runtime
            .start_ready(
                &vm,
                StartOpts {
                    recreate: true,
                    bind_subscription: false,
                    by: "reset",
                    pinned_image_id: None,
                    allow_missing_credential: false,
                    use_installed_crag: false,
                },
            )
            .await;
        if !boot.ok {
            // Whatever the start left running goes, then the old tree and record come back
            // (Codex round 2 P1-5): a reset either completes or leaves the slot as it was.
            let err = StepError::new(
                500,
                boot.code.as_deref().unwrap_or("runtime_start_failed"),
                boot.error.as_deref().unwrap_or("runtime start failed"),
            );
            let undo = self.deps.runtime.destroy(&vm, false).await;
            let err = if undo.ok {
                self.roll_back_reset(&prev, backup.as_ref(), err).await
            } else {
                StepError::new(
                    500,
                    "reset_rollback_failed",
                    &format!(
                        "{}；新容器未能拆除：{}",
                        err.message,
                        undo.error.as_deref().unwrap_or("destroy failed")
                    ),
                )
            };
            self.patch(id, |r| {
                r.set("status", "stopped");
                Patch::Mutated
            })
            .await;
            let msg: String = boot
                .error
                .clone()
                .unwrap_or_else(|| "runtime start failed".into())
                .chars()
                .take(240)
                .collect();
            let mut d = JsObject::new();
            d.set("message", msg);
            self.mark_unschedulable(id, "runtime_start_failed", Some(JsValue::Object(d)))
                .await;
            self.note_reset_failure(id, &gone.action);
            return Err(err);
        }
        self.patch(id, |r| {
            r.set("status", "running");
            Patch::Mutated
        })
        .await;
        if !keep {
            self.mark_unschedulable(id, "no_credential", None).await;
        }
        // The reset is done (nothing rolls back past here): only now does the old chat go, so a
        // failed reset leaves it with the old tree (Codex round 3 P1-5).
        let chat = jspath::join(&[&self.deps.project_root, "vms", &format!("{id}-chat.json")]);
        let _ = fs::remove_file(chat);
        extra.set("recreated", true);
        Ok(Done {
            vm: self.read(id),
            extra,
            status: 200,
        })
    }
}

/// `stripWorkerCredentialEmail(cli-home)` (oauth-credentials.mjs:464): drop
/// email keys from a kept `credentials.json` (top level, `claudeAiOauth`,
/// `anthropicApiKey`) without rewriting a clean file; the mode is restored.
fn strip_credential_email(home: &Path) {
    let file = home.join(".claude").join("credentials.json");
    let Ok(st) = fs::symlink_metadata(&file) else {
        return;
    };
    if !st.is_file() {
        return;
    }
    let Ok(text) = fs::read_to_string(&file) else {
        return;
    };
    let Ok(JsValue::Object(mut doc)) = crate::jscompat_local::json::parse(&text) else {
        return;
    };
    let strip = |o: &mut JsObject| -> bool {
        let mut c = false;
        for k in ["email", "emailAddress", "email_address"] {
            c |= o.remove(k).is_some();
        }
        c
    };
    let mut changed = strip(&mut doc);
    for nested in ["claudeAiOauth", "anthropicApiKey"] {
        if let Some(JsValue::Object(o)) = doc.get(nested).cloned() {
            let mut o = o;
            if strip(&mut o) {
                doc.set(nested, o);
                changed = true;
            }
        }
    }
    if !changed {
        return;
    }
    let prev_mode = st.mode() & 0o777;
    let body = format!(
        "{}\n",
        crate::jscompat_local::json::stringify_pretty(&JsValue::Object(doc))
    );
    let _ = fs::set_permissions(&file, fs::Permissions::from_mode(0o600));
    if crate::vm_file::write_atomic_text(&file.to_string_lossy(), &body, Some(0o600)).is_ok() {
        let _ = std::os::unix::fs::chown(&file, Some(st.uid()), Some(st.gid()));
        let mode = if prev_mode == 0 { 0o444 } else { prev_mode };
        let _ = fs::set_permissions(&file, fs::Permissions::from_mode(mode));
    }
}

#[cfg(test)]
mod tests {
    use super::super::create::codex_lifecycle_tests::{
        NoopEvents, NoopPanel, NoopWatchdog, RecordingScheduler, StubCreds, StubExit,
    };
    use super::super::{
        Boot, BoxFut, Deps, Destroy, Diagnosis, Halt, Reloaded, ResetMode, SlotCmd, SlotLifecycle,
        SlotRuntime, StartOpts, StepError, VmPgMirror,
    };
    use super::IdentitySource;
    use crate::env::SlotEnv;
    use crate::jscompat_local::json::{JsObject, JsValue};
    use crate::trash::SlotTrash;
    use crate::util::SystemClock;
    use crate::vm_file::VmStore;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    struct RecreateTestRuntime {
        fail_seed: AtomicBool,
    }

    impl SlotRuntime for RecreateTestRuntime {
        fn start_ready<'a>(&'a self, _vm: &'a JsObject, _opts: StartOpts) -> BoxFut<'a, Boot> {
            Box::pin(async {
                Boot {
                    ok: true,
                    ..Boot::default()
                }
            })
        }
        fn stop<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Halt> {
            Box::pin(async {
                Halt {
                    ok: true,
                    action: "stopped".into(),
                    ..Halt::default()
                }
            })
        }
        fn reload<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
            Box::pin(async {
                Reloaded {
                    ok: true,
                    action: "reloaded".into(),
                    ..Reloaded::default()
                }
            })
        }
        fn destroy<'a>(&'a self, _vm: &'a JsObject, _reclaim: bool) -> BoxFut<'a, Destroy> {
            Box::pin(async {
                Destroy {
                    ok: true,
                    action: "removed".into(),
                    ..Destroy::default()
                }
            })
        }
        fn diagnose<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
            Box::pin(async {
                Diagnosis {
                    ok: true,
                    ..Diagnosis::default()
                }
            })
        }
        fn seed_fresh_home<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
            let fail = self.fail_seed.load(Ordering::SeqCst);
            Box::pin(async move {
                if fail {
                    Err(StepError::new(500, "seed_failed", "seed failed"))
                } else {
                    Ok(())
                }
            })
        }
        fn check_crag_license(&self, _vm: &JsObject) -> Result<(), StepError> {
            Ok(())
        }
        fn fill_timezone<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, ()> {
            Box::pin(async {})
        }
        fn wait_drained<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct RecordingMirror {
        upserts: Mutex<Vec<JsObject>>,
    }

    impl VmPgMirror for RecordingMirror {
        fn upsert<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
            self.upserts.lock().unwrap().push(vm.clone());
            Box::pin(async { Ok(()) })
        }
        fn delete<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct ToggleIdentity {
        fail_pack: AtomicBool,
    }

    impl IdentitySource for ToggleIdentity {
        fn computer_pack(&self, _prev: &JsObject) -> Result<JsObject, StepError> {
            if self.fail_pack.load(Ordering::SeqCst) {
                Err(StepError::new(
                    500,
                    "computer_create_failed",
                    "kin-computer failed",
                ))
            } else {
                Ok(JsObject::new())
            }
        }
        fn regenerate_machine(&self, _machine: Option<&JsObject>) -> JsObject {
            JsObject::new()
        }
        fn project_profile(&self, _p: &JsObject, fp: &JsObject) -> JsObject {
            fp.clone()
        }
        fn rotate_machine_profile(
            &self,
            _prev: &JsObject,
            _nonce: &str,
            _tz: &JsValue,
            _loc: Option<&JsValue>,
        ) -> JsObject {
            JsObject::new()
        }
        fn nonce_hex(&self) -> String {
            "0123456789abcdef".into()
        }
    }

    fn running_slot_record(id: &str) -> JsObject {
        let mut fp = JsObject::new();
        fp.set("hostname", "old-host");
        fp.set("guest_machine_id", "0123456789abcdef0123456789abcdef");
        let mut rt = JsObject::new();
        rt.set("type", "docker");
        let mut vm = JsObject::new();
        vm.set("id", id);
        vm.set("name", id);
        vm.set("status", "running");
        vm.set("schedulable", true);
        vm.set("runtime", rt);
        vm.set("fingerprint", fp);
        vm
    }

    #[tokio::test]
    async fn reset_recreate_failure_stops_slot_marks_unschedulable_and_notes_destroyed() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-reset-recreate-fail-{}",
            super::super::power::uuid_v4()
        ));
        let root = tmp.to_string_lossy().to_string();
        let id = "vm-reset-fail";
        let marker = tmp.join("vms").join(id).join("cli-home").join("marker");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "old tree").unwrap();

        let clock = Arc::new(SystemClock);
        let store = Arc::new(VmStore::new(root.clone(), clock.clone()));
        let trash = Arc::new(SlotTrash::new(root.clone(), clock.clone()));
        let runtime = Arc::new(RecreateTestRuntime {
            fail_seed: AtomicBool::new(false),
        });
        let mirror = Arc::new(RecordingMirror {
            upserts: Mutex::new(Vec::new()),
        });
        let identity = Arc::new(ToggleIdentity {
            fail_pack: AtomicBool::new(true),
        });
        let lc = SlotLifecycle::new(Deps {
            project_root: root,
            store: store.clone(),
            trash,
            runtime: runtime.clone(),
            exit: Arc::new(StubExit {
                store: store.clone(),
            }),
            mirror: mirror.clone(),
            events: Arc::new(NoopEvents),
            scheduler: Arc::new(RecordingScheduler {
                sticky_deleted: Mutex::new(Vec::new()),
                inactive: Mutex::new(Vec::new()),
            }),
            watchdog: Arc::new(NoopWatchdog),
            credentials: Arc::new(StubCreds),
            panel: Arc::new(NoopPanel),
            identity: identity.clone(),
            clock,
            env: SlotEnv::empty(),
            recover_settle_ms: 0,
            cluster: None,
        });

        let assert_failed_reset_state = |expected_msg: &str| {
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), "old tree");
            assert!(lc.deps.trash.list().unwrap().is_empty());

            let rec = store.read(id).unwrap().expect("slot record exists");
            assert_eq!(rec.get("status").and_then(JsValue::as_str), Some("stopped"));
            assert_eq!(rec.get("schedulable"), Some(&JsValue::Bool(false)));
            assert_eq!(
                rec.get("unschedulable")
                    .and_then(|u| u.get("reason"))
                    .and_then(JsValue::as_str),
                Some("runtime_start_failed")
            );
            assert_eq!(
                rec.get("unschedulable")
                    .and_then(|u| u.get("detail"))
                    .and_then(|d| d.get("message"))
                    .and_then(JsValue::as_str),
                Some(expected_msg)
            );
            assert_eq!(
                rec.get("fingerprint")
                    .and_then(|f| f.get("hostname"))
                    .and_then(JsValue::as_str),
                Some("old-host")
            );

            let mirrored = mirror
                .upserts
                .lock()
                .unwrap()
                .last()
                .cloned()
                .expect("mirror upsert recorded");
            assert_eq!(
                mirrored.get("status").and_then(JsValue::as_str),
                Some("stopped")
            );
            assert_eq!(mirrored.get("schedulable"), Some(&JsValue::Bool(false)));
            assert_eq!(
                mirrored
                    .get("unschedulable")
                    .and_then(|u| u.get("reason"))
                    .and_then(JsValue::as_str),
                Some("runtime_start_failed")
            );

            assert_eq!(lc.take_reset_failure(id), Some("removed".into()));
            assert_eq!(lc.take_reset_failure(id), None);
        };

        // Case 1: recreate_files fails before writing the new record (computer_pack failure).
        store.write(id, &running_slot_record(id)).unwrap();
        let err = lc
            .execute(
                id,
                SlotCmd::Reset {
                    mode: ResetMode::Traits,
                    actor: "admin".into(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(
            (err.status, err.code.as_str()),
            (500, "computer_create_failed")
        );
        assert_failed_reset_state("kin-computer failed");

        // Case 2: recreate_files fails after writing the new record (seed_fresh_home failure).
        store.write(id, &running_slot_record(id)).unwrap();
        mirror.upserts.lock().unwrap().clear();
        identity.fail_pack.store(false, Ordering::SeqCst);
        runtime.fail_seed.store(true, Ordering::SeqCst);
        let err = lc
            .execute(
                id,
                SlotCmd::Reset {
                    mode: ResetMode::Traits,
                    actor: "admin".into(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (500, "seed_failed"));
        assert_failed_reset_state("seed failed");

        // Force the move to fail after prepare, as if remote teardown already retired G1.
        let mut remote = running_slot_record(id);
        remote.set("node_id", "node");
        remote.set("slot_generation", "G1");
        store.write(id, &remote).unwrap();
        let prepared = lc
            .deps
            .trash
            .prepare(id, crate::trash::TrashReason::Reset, "test")
            .unwrap();
        let entry = lc.deps.trash.entry_path(&prepared.entry().entry).unwrap();
        std::fs::remove_dir_all(entry).unwrap();
        assert!(
            lc.recreate_files(&remote, false, Some(prepared))
                .await
                .is_err()
        );
        let restored = store.read(id).unwrap().unwrap();
        let generation = restored
            .get("slot_generation")
            .and_then(JsValue::as_str)
            .unwrap();
        assert!(!generation.is_empty() && generation != "G1");
        assert_eq!(
            mirror
                .upserts
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .get("slot_generation"),
            restored.get("slot_generation")
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "old tree");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p2_1_owning_lifecycle_restore_from_trash_races_real_maintain_atomically() {
        use crate::util::Clock;
        let tmp = std::env::temp_dir().join(format!(
            "vm2-p21-lc-trash-race-{}-{}",
            std::process::id(),
            SystemClock.now_ms()
        ));
        let vms = tmp.join("vms");
        std::fs::create_dir_all(&vms).unwrap();
        let root = tmp.to_string_lossy().to_string();
        let clock = Arc::new(SystemClock);
        let store = Arc::new(VmStore::new(root.clone(), clock.clone()));
        let trash = Arc::new(SlotTrash::new(root.clone(), clock.clone()));
        let lc = SlotLifecycle::new(Deps {
            project_root: root,
            store: store.clone(),
            trash: Arc::clone(&trash),
            runtime: Arc::new(RecreateTestRuntime {
                fail_seed: AtomicBool::new(false),
            }),
            exit: Arc::new(StubExit {
                store: store.clone(),
            }),
            mirror: Arc::new(RecordingMirror {
                upserts: Mutex::new(Vec::new()),
            }),
            events: Arc::new(NoopEvents),
            scheduler: Arc::new(RecordingScheduler {
                sticky_deleted: Mutex::new(Vec::new()),
                inactive: Mutex::new(Vec::new()),
            }),
            watchdog: Arc::new(NoopWatchdog),
            credentials: Arc::new(StubCreds),
            panel: Arc::new(NoopPanel),
            identity: Arc::new(ToggleIdentity {
                fail_pack: AtomicBool::new(false),
            }),
            clock,
            env: SlotEnv::empty(),
            recover_settle_ms: 0,
            cluster: None,
        });

        // Race owning `SlotLifecycle::restore_from_trash` against real `SlotTrash::maintain()`
        // across 8 expired entries: per-entry coordination lock + shared `SlotExecutor` ensure
        // either restore wins completely (dir + record both restored) or maintain wins completely
        // (neither dir nor record restored, zero maintenance errors).
        for i in 0..8 {
            let sid = format!("vm-race-p21-{i}");
            let ename = format!("{sid}.1000.aa{i:02x}");
            let edir = std::path::PathBuf::from(trash.trash_dir()).join(&ename);
            std::fs::create_dir_all(edir.join("slot")).unwrap();
            std::fs::write(edir.join("slot").join("keep"), "ok").unwrap();
            std::fs::write(
                edir.join("record.json"),
                format!(r#"{{"id":"{sid}","name":"r{i}"}}"#),
            )
            .unwrap();
            let meta = crate::trash::TrashEntry {
                entry: ename.clone(),
                slot_id: sid.clone(),
                reason: crate::trash::TrashReason::Delete.as_str().into(),
                trashed_at_ms: 1_000,
                expires_at_ms: 2_000,
                bytes: 16,
                had_record: true,
                had_dir: true,
                actor: "op".into(),
            };
            std::fs::write(
                edir.join("meta.json"),
                crate::jscompat_local::json::stringify_pretty(&JsValue::Object(meta.to_json())),
            )
            .unwrap();

            let lc_c = Arc::clone(&lc);
            let en_c = ename.clone();
            let t_c = Arc::clone(&trash);
            let (r_restore, r_maint) = tokio::join!(
                async move { lc_c.restore_from_trash(&en_c).await },
                tokio::task::spawn_blocking(move || t_c.maintain()),
            );
            let maint = r_maint.unwrap();
            assert!(
                maint.failed.is_empty(),
                "P2-1: maintain must not fail on concurrent restore: {:?}",
                maint.failed
            );
            let has_rec = vms.join(format!("{sid}.json")).is_file();
            let has_dir = vms.join(&sid).join("keep").is_file();
            match r_restore {
                Ok(_) => {
                    assert!(
                        has_rec && has_dir,
                        "P2-1: winning restore must leave BOTH dir and record intact for {sid}"
                    );
                }
                Err(crate::trash::TrashError::NoSuchEntry(_)) => {
                    assert!(
                        !has_rec && !has_dir,
                        "P2-1: winning maintain must leave NEITHER dir nor record for {sid}"
                    );
                }
                Err(other) => panic!("unexpected restore error for {sid}: {other:?}"),
            }
        }

        // Round 8 P1-6 (N2): Verify `fresh_slot_generation` rotates strictly on every call!
        let g1 = super::fresh_slot_generation();
        let g2 = super::fresh_slot_generation();
        assert!(!g1.is_empty() && !g2.is_empty() && g1 != g2);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn reset_keep_scrubs_retired_persona_files_while_preserving_identity_and_oauth() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-reset-keep-scrub-{}",
            super::super::power::uuid_v4()
        ));
        let root = tmp.to_string_lossy().to_string();
        let id = "vm-keep-scrub";
        let slot_dir = tmp.join("vms").join(id);
        let fp_dir = slot_dir.join("kvm").join("fingerprint");
        let cred_file = slot_dir
            .join("cli-home")
            .join(".claude")
            .join("credentials.json");
        std::fs::create_dir_all(fp_dir.join("persona/usr/local/bin")).unwrap();
        std::fs::create_dir_all(cred_file.parent().unwrap()).unwrap();
        std::fs::write(fp_dir.join("macos_persona.json"), r#"{"model":"Mac15,3"}"#).unwrap();
        std::fs::write(fp_dir.join("SystemVersion.plist"), "<plist/>").unwrap();
        std::fs::write(fp_dir.join("persona/usr/local/bin/sw_vers"), "#!/bin/sh\n").unwrap();
        std::fs::write(
            fp_dir.join("identity.json"),
            r#"{"hostname":"pc-keep","machine_id":"0123456789abcdef0123456789abcdef"}"#,
        )
        .unwrap();
        std::fs::write(fp_dir.join("qemu-smbios.args"), "-uuid\n1234\n").unwrap();
        std::fs::write(
            &cred_file,
            r#"{"claudeAiOauth":{"accessToken":"tok-keep","refreshToken":"ref-keep"}}"#,
        )
        .unwrap();

        let clock = Arc::new(SystemClock);
        let store = Arc::new(VmStore::new(root.clone(), clock.clone()));
        let trash = Arc::new(SlotTrash::new(root.clone(), clock.clone()));
        let lc = SlotLifecycle::new(Deps {
            project_root: root,
            store: store.clone(),
            trash,
            runtime: Arc::new(RecreateTestRuntime {
                fail_seed: AtomicBool::new(false),
            }),
            exit: Arc::new(StubExit {
                store: store.clone(),
            }),
            mirror: Arc::new(RecordingMirror {
                upserts: Mutex::new(Vec::new()),
            }),
            events: Arc::new(NoopEvents),
            scheduler: Arc::new(RecordingScheduler {
                sticky_deleted: Mutex::new(Vec::new()),
                inactive: Mutex::new(Vec::new()),
            }),
            watchdog: Arc::new(NoopWatchdog),
            credentials: Arc::new(StubCreds),
            panel: Arc::new(NoopPanel),
            identity: Arc::new(ToggleIdentity {
                fail_pack: AtomicBool::new(false),
            }),
            clock,
            env: SlotEnv::empty(),
            recover_settle_ms: 0,
            cluster: None,
        });

        let mut prev = running_slot_record(id);
        prev.set("computer_os", "macos");
        prev.set(
            "machine_profile",
            JsObject::new()
                .with("os_family", "darwin")
                .with("device_id", "dev-keep-123")
                .with("machine_id", "0123456789abcdef0123456789abcdef")
                .with("cwd_seed", "seed-cwd-keep"),
        );
        store.write(id, &prev).unwrap();

        let done = lc
            .reset_route(id, super::super::ResetMode::Keep, "op")
            .await
            .unwrap();
        assert_eq!(done.status, 200);
        // Retired persona artifacts are scrubbed cleanly.
        assert!(!fp_dir.join("macos_persona.json").exists());
        assert!(!fp_dir.join("SystemVersion.plist").exists());
        assert!(!fp_dir.join("persona").exists());
        // Core computer files, OAuth credentials, and identity fields remain intact.
        assert!(fp_dir.join("identity.json").is_file());
        assert!(fp_dir.join("qemu-smbios.args").is_file());
        assert!(
            std::fs::read_to_string(&cred_file)
                .unwrap()
                .contains("tok-keep")
        );
        let rec = store.read(id).unwrap().expect("record kept");
        assert_eq!(
            rec.get("computer_os").and_then(JsValue::as_str),
            Some("linux")
        );
        let mp = rec.get("machine_profile").unwrap();
        assert_eq!(mp.get("os_family").and_then(JsValue::as_str), Some("linux"));
        assert_eq!(
            mp.get("device_id").and_then(JsValue::as_str),
            Some("dev-keep-123")
        );
        assert_eq!(
            mp.get("machine_id").and_then(JsValue::as_str),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            mp.get("cwd_seed").and_then(JsValue::as_str),
            Some("seed-cwd-keep")
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
