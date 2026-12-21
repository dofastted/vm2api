//! Slot codes and identities — port of `vm/slot-code.mjs` (pure helpers
//! :37-181 and the `ensureSlot` / `backfillSlots` allocation of the registry
//! :413-691 over an abstract repository), plus the Rust-only rule that a
//! slot's physical id never changes.
//!
//! Physical ids (`vm-01`, `gemini-<24hex>`) are bound into CRAG / CRAGGemini
//! permits, container names, run dirs and the host uid; `slot_code`
//! (`vm-a-01`) is only the human-facing label. The Rust control plane refuses
//! `PATCH /vms/:id {id}` with [`SLOT_ID_IMMUTABLE`] (Node renames, vm-rename.mjs:546).

use crate::jscompat_local::json::{JsValue, js_trim};
use crate::kind::{normalize_vm_kind, str_or_empty};

/// Error code for an attempted physical-id change (HTTP 400). One place to change.
pub const SLOT_ID_IMMUTABLE: &str = "slot_id_immutable";
/// Panel message for [`SLOT_ID_IMMUTABLE`].
pub const SLOT_ID_IMMUTABLE_MESSAGE: &str = "槽编号不能修改，请改显示名";
pub const SLOT_CODE_SEQ_SETTING_KEY: &str = "slot_code_seq";
/// `VM_DISPLAY_NAME_MAX` (vm-registry.mjs:1312).
pub const VM_DISPLAY_NAME_MAX: usize = 80;

/// Providers that own a code sequence.
pub const PROVIDERS: [&str; 3] = ["anthropic", "openai", "gemini"];

fn prefix(provider: &str) -> Option<&'static str> {
    match provider {
        "anthropic" => Some("vm-a-"),
        "openai" => Some("vm-c-"),
        "gemini" => Some("g-"),
        _ => None,
    }
}

/// `normalizeSlotProvider(input)` for a string.
pub fn normalize_slot_provider_str(input: &str) -> &'static str {
    let s = js_trim(input).to_lowercase();
    match s.as_str() {
        "anthropic" | "claude" => "anthropic",
        "openai" | "codex" | "chatgpt" | "gpt" => "openai",
        "gemini" | "google" | "antigravity" => "gemini",
        _ => "",
    }
}

/// `normalizeSlotProvider(input)` for any JS value (objects: VM records / Gemini envs).
pub fn normalize_slot_provider(input: &JsValue) -> &'static str {
    match input {
        JsValue::Object(_) => {
            let mut raw = String::new();
            for k in ["provider", "platform", "family", "kind"] {
                raw = str_or_empty(input.get(k));
                if !raw.is_empty() {
                    break;
                }
            }
            let raw = js_trim(&raw).to_lowercase();
            if matches!(raw.as_str(), "gemini" | "google" | "antigravity") {
                return "gemini";
            }
            let id = str_or_empty(input.get("id"));
            if id.starts_with("gemini-") || id.starts_with("gemini:") {
                return "gemini";
            }
            normalize_vm_kind(input).platform()
        }
        JsValue::Array(_) => "",
        other => {
            if !other.truthy() {
                return "";
            }
            normalize_slot_provider_str(&other.to_js_string())
        }
    }
}

/// `formatSlotCode(provider, seq)`.
pub fn format_slot_code(provider: &str, seq: f64) -> Option<String> {
    let p = normalize_slot_provider_str(provider);
    let pre = prefix(p)?;
    if !seq.is_finite() || seq < 1.0 {
        return None;
    }
    let n = crate::jscompat_local::json::js_number_to_string(seq.floor());
    Some(format!(
        "{pre}{}",
        if n.chars().count() < 2 {
            format!("0{n}")
        } else {
            n
        }
    ))
}

/// `parseSlotCode(code)` → `(provider, seq)`.
pub fn parse_slot_code(code: &str) -> Option<(&'static str, u64)> {
    let s = js_trim(code).to_lowercase();
    for (p, pre) in [
        ("anthropic", "vm-a-"),
        ("openai", "vm-c-"),
        ("gemini", "g-"),
    ] {
        if let Some(rest) = s.strip_prefix(pre) {
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let seq = parse_int_prefix(rest)?;
            return (seq >= 1).then_some((p, seq));
        }
    }
    None
}

fn parse_int_prefix(digits: &str) -> Option<u64> {
    // Number.parseInt on a digit string; huge values saturate (JS would go inexact).
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Some(0);
    }
    trimmed.parse::<u64>().ok().or(Some(u64::MAX))
}

/// `parseVmIndex(id)` of slot-code.mjs: `^vm-(?:[ac]-)?(\d+)$` (case-insensitive, trimmed).
pub fn parse_vm_index(id: &str) -> Option<u64> {
    let s = js_trim(id);
    let lower = s.to_lowercase();
    let rest = lower.strip_prefix("vm-")?;
    let rest = rest
        .strip_prefix("a-")
        .or_else(|| rest.strip_prefix("c-"))
        .unwrap_or(rest);
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    parse_int_prefix(rest)
}

/// `canonicalSlotId(rawId, provider)`: Gemini ids get the `gemini:` prefix once.
pub fn canonical_slot_id(raw_id: &str, provider: &str) -> String {
    let s = js_trim(raw_id);
    if s.is_empty() {
        return String::new();
    }
    if normalize_slot_provider_str(provider) == "gemini" && !s.starts_with("gemini:") {
        return format!("gemini:{s}");
    }
    s.to_string()
}

/// `rawIdFromSlotId(slotId)`.
pub fn raw_id_from_slot_id(slot_id: &str) -> String {
    let s = js_trim(slot_id);
    s.strip_prefix("gemini:").unwrap_or(s).to_string()
}

fn legacy_auto_vm_id(id: &str) -> bool {
    let s = id.to_lowercase();
    let digits = |x: &str| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit());
    if digits(&s) {
        return true;
    }
    if let Some(r) = s.strip_prefix("vm-") {
        let r = r
            .strip_prefix("a-")
            .or_else(|| r.strip_prefix("c-"))
            .or_else(|| r.strip_prefix("codex-"))
            .unwrap_or(r);
        return digits(r);
    }
    let s = s.strip_prefix("gemini:").unwrap_or(&s);
    if let Some(r) = s.strip_prefix("g-") {
        return digits(r);
    }
    if let Some(r) = s.strip_prefix("gemini-") {
        return digits(r) || (r.len() >= 12 && r.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    false
}

/// `isLegacyDefaultVmName(name, vmId)`.
pub fn is_legacy_default_vm_name(name: &str, vm_id: &str) -> bool {
    let t = js_trim(name);
    if t.is_empty() {
        return true;
    }
    let lower = t.to_lowercase();
    if lower
        .strip_prefix("vm-")
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
    {
        return true;
    }
    if t.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    let id = js_trim(vm_id);
    !id.is_empty() && legacy_auto_vm_id(id) && lower == id.to_lowercase()
}

/// `resolveMigratedVmName`: the fork never renames a slot to its code ("不要改我的名字").
pub fn resolve_migrated_vm_name(current_name: &JsValue) -> JsValue {
    current_name.clone()
}

/// `parseVmDisplayName(value)` (vm-registry.mjs:1314): trimmed, no control chars, ≤ 80 chars.
pub fn parse_vm_display_name(value: &JsValue) -> Result<String, &'static str> {
    let Some(raw) = value.as_str() else {
        return Err("名称必须是文本");
    };
    let name = js_trim(raw);
    if name.is_empty() {
        return Err("名称不能为空");
    }
    if name
        .chars()
        .any(|c| (c as u32) <= 0x1f || c == '\u{7f}' || c == '\u{2028}' || c == '\u{2029}')
    {
        return Err("名称不能包含控制字符");
    }
    if name.chars().count() > VM_DISPLAY_NAME_MAX {
        return Err("名称最长 80 个字符");
    }
    Ok(name.to_string())
}

/// Validate a `PATCH /vms/:id` body against the immutable physical id.
/// `Err(SLOT_ID_IMMUTABLE)` when it carries an `id` that differs from the slot's.
pub fn check_patch_keeps_id(current_id: &str, patch: &JsValue) -> Result<(), &'static str> {
    match patch.get("id") {
        None | Some(JsValue::Null) => Ok(()),
        Some(v) if v.to_js_string() == current_id => Ok(()),
        Some(_) => Err(SLOT_ID_IMMUTABLE),
    }
}

// ---------------------------------------------------------------------------
// Registry allocation (store package implements the repository on PG)

/// One `slot_identities` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotIdentity {
    pub slot_id: String,
    pub raw_id: String,
    pub provider: String,
    pub slot_seq: u64,
    pub slot_code: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub active: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// What `ensureSlot` needs from storage (`SlotIdentitiesRepo` + `SettingsRepo`).
pub trait SlotIdentityRepo {
    fn get(&self, slot_id: &str) -> Option<SlotIdentity>;
    fn get_by_raw_id(&self, raw_id: &str) -> Option<SlotIdentity>;
    fn get_by_code(&self, code: &str, active_only: bool) -> Option<SlotIdentity>;
    fn upsert(&mut self, row: SlotIdentity) -> SlotIdentity;
    fn mark_inactive(&mut self, slot_id: &str, now_iso: &str) -> bool;
    /// `settings.slot_code_seq` (raw counters per provider).
    fn saved_counters(&self) -> [f64; 3];
    /// `MAX(slot_seq)` per provider over the table.
    fn max_seq_by_provider(&self) -> [f64; 3];
    fn write_counters(&mut self, counters: [u64; 3]);
}

fn provider_index(p: &str) -> usize {
    PROVIDERS.iter().position(|x| *x == p).unwrap_or(0)
}

fn clean(v: Option<&str>) -> Option<String> {
    v.map(js_trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// Inputs of `ensureSlot`.
#[derive(Clone, Debug, Default)]
pub struct EnsureSlot {
    pub raw_id: Option<String>,
    pub slot_id: Option<String>,
    pub provider: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub preferred_seq: Option<f64>,
    pub carry_from_slot_id: Option<String>,
    pub created_at: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SlotCodeError {
    #[error("Invalid slot provider: {0}")]
    Provider(String),
    #[error("rawId or slotId is required")]
    MissingId,
}

/// `ensureSlot(...)`: existing rows are reactivated/updated, new rows take the
/// carried code, a free preferred sequence, or the next counter value.
pub fn ensure_slot(
    repo: &mut dyn SlotIdentityRepo,
    args: &EnsureSlot,
    now_iso: &str,
) -> Result<SlotIdentity, SlotCodeError> {
    ensure_slot_inner(repo, args, now_iso, false)
}

/// An explicit create may reuse an id that an older release left marked active.
/// Reuse its stable code but never copy the previous occupant's contact details.
pub fn ensure_created_slot(
    repo: &mut dyn SlotIdentityRepo,
    args: &EnsureSlot,
    now_iso: &str,
) -> Result<SlotIdentity, SlotCodeError> {
    ensure_slot_inner(repo, args, now_iso, true)
}

fn ensure_slot_inner(
    repo: &mut dyn SlotIdentityRepo,
    args: &EnsureSlot,
    now_iso: &str,
    fresh: bool,
) -> Result<SlotIdentity, SlotCodeError> {
    let p = normalize_slot_provider_str(&args.provider);
    if p.is_empty() {
        return Err(SlotCodeError::Provider(args.provider.clone()));
    }
    let raw = clean(args.raw_id.as_deref())
        .unwrap_or_else(|| raw_id_from_slot_id(args.slot_id.as_deref().unwrap_or("")));
    let slot_id = clean(args.slot_id.as_deref()).unwrap_or_else(|| canonical_slot_id(&raw, p));
    if slot_id.is_empty() || raw.is_empty() {
        return Err(SlotCodeError::MissingId);
    }
    let email = clean(args.email.as_deref());
    let display = clean(args.display_name.as_deref());
    if let Some(existing) = repo.get(&slot_id) {
        let (email, display_name) = if fresh || !existing.active {
            (email, display)
        } else {
            (
                email.or_else(|| existing.email.clone()),
                display.or_else(|| existing.display_name.clone()),
            )
        };
        if existing.active && existing.email == email && existing.display_name == display_name {
            return Ok(existing);
        }
        let row = SlotIdentity {
            raw_id: raw,
            email,
            display_name,
            active: true,
            updated_at: now_iso.to_string(),
            ..existing
        };
        return Ok(repo.upsert(row));
    }
    let mut seq: Option<u64> = None;
    let mut code: Option<String> = None;
    if let Some(carry) = clean(args.carry_from_slot_id.as_deref()) {
        if let Some(prev) = repo.get(&carry).or_else(|| repo.get_by_raw_id(&carry)) {
            if prev.provider == p {
                seq = Some(prev.slot_seq);
                code = Some(prev.slot_code.clone());
                if prev.slot_id != slot_id {
                    repo.mark_inactive(&prev.slot_id, now_iso);
                }
            }
        }
    }
    let saved = repo.saved_counters();
    let db_max = repo.max_seq_by_provider();
    let norm = |x: f64| {
        if x.is_finite() && x > 0.0 {
            x.floor()
        } else {
            0.0
        }
    };
    let mut counters = [0u64; 3];
    for i in 0..3 {
        counters[i] = norm(saved[i]).max(norm(db_max[i])) as u64;
    }
    let pi = provider_index(p);
    let mut changed = false;
    if seq.is_none() {
        if let Some(pref) = args.preferred_seq.filter(|x| x.is_finite() && *x >= 1.0) {
            let pref = pref.floor() as u64;
            let pref_code = format_slot_code(p, pref as f64).unwrap_or_default();
            if repo.get_by_code(&pref_code, true).is_none() {
                seq = Some(pref);
                code = Some(pref_code);
                if pref > counters[pi] {
                    counters[pi] = pref;
                    changed = true;
                }
            }
        }
    }
    if seq.is_none() {
        let next = counters[pi] + 1;
        seq = Some(next);
        code = format_slot_code(p, next as f64);
        counters[pi] = next;
        changed = true;
    }
    if changed {
        repo.write_counters(counters);
    }
    let row = SlotIdentity {
        slot_id,
        raw_id: raw,
        provider: p.to_string(),
        slot_seq: seq.unwrap_or(0),
        slot_code: code.unwrap_or_default(),
        email,
        display_name: display,
        active: true,
        created_at: clean(args.created_at.as_deref()).unwrap_or_else(|| now_iso.to_string()),
        updated_at: now_iso.to_string(),
    };
    Ok(repo.upsert(row))
}

/// In-memory repository (tests, and the shape the store package mirrors).
#[derive(Clone, Debug, Default)]
pub struct MemoryRepo {
    pub rows: Vec<SlotIdentity>,
    pub counters: Option<[f64; 3]>,
}

impl SlotIdentityRepo for MemoryRepo {
    fn get(&self, slot_id: &str) -> Option<SlotIdentity> {
        self.rows.iter().find(|r| r.slot_id == slot_id).cloned()
    }
    fn get_by_raw_id(&self, raw_id: &str) -> Option<SlotIdentity> {
        let mut matches: Vec<&SlotIdentity> =
            self.rows.iter().filter(|r| r.raw_id == raw_id).collect();
        matches.sort_by(|a, b| {
            b.active
                .cmp(&a.active)
                .then(b.updated_at.cmp(&a.updated_at))
        });
        matches.first().map(|r| (*r).clone())
    }
    fn get_by_code(&self, code: &str, active_only: bool) -> Option<SlotIdentity> {
        self.rows
            .iter()
            .find(|r| r.slot_code == code && (!active_only || r.active))
            .cloned()
    }
    fn upsert(&mut self, row: SlotIdentity) -> SlotIdentity {
        match self.rows.iter_mut().find(|r| r.slot_id == row.slot_id) {
            Some(r) => *r = row.clone(),
            None => self.rows.push(row.clone()),
        }
        row
    }
    fn mark_inactive(&mut self, slot_id: &str, now_iso: &str) -> bool {
        match self.rows.iter_mut().find(|r| r.slot_id == slot_id) {
            Some(r) => {
                r.active = false;
                r.updated_at = now_iso.to_string();
                true
            }
            None => false,
        }
    }
    fn saved_counters(&self) -> [f64; 3] {
        self.counters.unwrap_or([0.0; 3])
    }
    fn max_seq_by_provider(&self) -> [f64; 3] {
        let mut out = [0.0f64; 3];
        for r in &self.rows {
            let i = provider_index(&r.provider);
            out[i] = out[i].max(r.slot_seq as f64);
        }
        out
    }
    fn write_counters(&mut self, counters: [u64; 3]) {
        self.counters = Some(counters.map(|c| c as f64));
    }
}

/// A slot or Gemini environment to backfill (`backfillSlots({ vms, geminiEnvs })`).
#[derive(Clone, Debug, Default)]
pub struct BackfillItem {
    pub id: String,
    /// Gemini: `env.slot`; ignored for VMs.
    pub slot: Option<f64>,
    pub created_at: String,
    /// Persisted `slot_code` / `slot_seq` (`extractPersistedSlotSeq`).
    pub persisted_seq: Option<u64>,
    pub email: Option<String>,
    pub display_name: Option<String>,
}

fn persisted_seq(item: &JsValue, provider: &str) -> Option<u64> {
    if let Some((p, seq)) = item
        .get("slot_code")
        .and_then(JsValue::as_str)
        .and_then(parse_slot_code)
    {
        if p == provider {
            return Some(seq);
        }
    }
    match item.get("slot_seq") {
        Some(JsValue::Number(n)) if n.fract() == 0.0 && *n >= 1.0 => Some(*n as u64),
        _ => None,
    }
}

fn clean_value(v: Option<&JsValue>) -> Option<String> {
    v.filter(|x| !x.is_null())
        .map(|x| js_trim(&x.to_js_string()).to_string())
        .filter(|s| !s.is_empty())
}

/// `extractVmEmail(vm)`.
pub fn vm_email(vm: &JsValue) -> Option<String> {
    clean_value(vm.get("email"))
        .or_else(|| clean_value(vm.get("claude").and_then(|c| c.get("email"))))
        .or_else(|| clean_value(vm.get("codex").and_then(|c| c.get("email"))))
        .or_else(|| clean_value(vm.get("account").and_then(|c| c.get("email"))))
}

/// `backfillSlots({ vms, geminiEnvs })`: persisted codes first, then the rest in
/// order (index, created_at, id), per provider. Returns the rows per provider.
pub fn backfill_slots(
    repo: &mut dyn SlotIdentityRepo,
    vms: &[JsValue],
    gemini_envs: &[JsValue],
    now_iso: &str,
) -> Result<Vec<(String, Vec<SlotIdentity>)>, SlotCodeError> {
    let mut anthropic: Vec<&JsValue> = Vec::new();
    let mut openai: Vec<&JsValue> = Vec::new();
    for vm in vms {
        if !vm.get("id").is_some_and(JsValue::truthy) {
            continue;
        }
        match normalize_slot_provider(vm) {
            "openai" => openai.push(vm),
            "anthropic" => anthropic.push(vm),
            _ => {}
        }
    }
    let id_of = |v: &JsValue| str_or_empty(v.get("id"));
    let created = |v: &JsValue| str_or_empty(v.get("created_at"));
    let vm_key = |v: &JsValue| parse_vm_index(&id_of(v)).map_or(f64::INFINITY, |n| n as f64);
    let cmp_vm = |a: &&JsValue, b: &&JsValue| {
        vm_key(a)
            .partial_cmp(&vm_key(b))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| created(a).cmp(&created(b)))
            .then_with(|| id_of(a).cmp(&id_of(b)))
    };
    anthropic.sort_by(cmp_vm);
    openai.sort_by(cmp_vm);
    let mut gemini: Vec<&JsValue> = gemini_envs
        .iter()
        .filter(|e| e.get("id").is_some_and(JsValue::truthy))
        .collect();
    let gkey = |e: &JsValue| match e.get("slot") {
        Some(v) if !v.is_null() => {
            let n = match v {
                JsValue::Number(n) => *n,
                JsValue::String(s) => crate::jscompat_local::json::js_string_to_number(s),
                _ => f64::NAN,
            };
            if n.is_finite() { n } else { f64::INFINITY }
        }
        _ => f64::INFINITY,
    };
    gemini.sort_by(|a, b| {
        gkey(a)
            .partial_cmp(&gkey(b))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| created(a).cmp(&created(b)))
            .then_with(|| id_of(a).cmp(&id_of(b)))
    });
    let mut out = Vec::new();
    for (provider, items) in [
        ("anthropic", anthropic),
        ("openai", openai),
        ("gemini", gemini),
    ] {
        let args = |item: &JsValue| {
            let (email, display) = if provider == "gemini" {
                let email = clean_value(item.get("email"))
                    .or_else(|| clean_value(item.get("account").and_then(|a| a.get("email"))))
                    .or_else(|| {
                        clean_value(item.get("account").and_then(|a| a.get("principal_email")))
                    })
                    .or_else(|| {
                        clean_value(
                            item.get("computer_profile")
                                .and_then(|c| c.get("account"))
                                .and_then(|a| a.get("principal_email")),
                        )
                    });
                let display = clean_value(
                    item.get("display_name")
                        .filter(|v| v.truthy())
                        .or_else(|| item.get("name")),
                );
                (email, display)
            } else {
                (vm_email(item), clean_value(item.get("name")))
            };
            EnsureSlot {
                raw_id: Some(id_of(item)),
                provider: provider.to_string(),
                email,
                display_name: display,
                created_at: item
                    .get("created_at")
                    .filter(|v| v.truthy())
                    .map(|v| v.to_js_string()),
                ..Default::default()
            }
        };
        let mut by_id: Vec<(String, SlotIdentity)> = Vec::new();
        let (with, without): (Vec<&JsValue>, Vec<&JsValue>) = items
            .iter()
            .copied()
            .partition(|i| persisted_seq(i, provider).is_some());
        for item in with {
            let mut a = args(item);
            a.preferred_seq = persisted_seq(item, provider).map(|s| s as f64);
            by_id.push((id_of(item), ensure_slot(repo, &a, now_iso)?));
        }
        for item in without {
            by_id.push((id_of(item), ensure_slot(repo, &args(item), now_iso)?));
        }
        let rows: Vec<SlotIdentity> = items
            .iter()
            .filter_map(|i| {
                by_id
                    .iter()
                    .rev()
                    .find(|(id, _)| *id == id_of(i))
                    .map(|(_, r)| r.clone())
            })
            .collect();
        out.push((provider.to_string(), rows));
    }
    Ok(out)
}

#[cfg(test)]
mod slot_reuse_tests {
    use super::*;

    fn seed() -> (MemoryRepo, EnsureSlot, SlotIdentity) {
        let mut repo = MemoryRepo::default();
        let mut args = EnsureSlot {
            raw_id: Some("vm-test".into()),
            provider: "openai".into(),
            email: Some("old@example.invalid".into()),
            display_name: Some("old".into()),
            ..Default::default()
        };
        let row = ensure_slot(&mut repo, &args, "t0").unwrap();
        args.email = None;
        args.display_name = None;
        (repo, args, row)
    }

    #[test]
    fn reactivation_keeps_the_code_not_the_old_occupant() {
        let (mut repo, args, old) = seed();
        assert!(repo.mark_inactive(&old.slot_id, "t1"));
        let new = ensure_slot(&mut repo, &args, "t2").unwrap();
        assert!(new.active);
        assert_eq!(new.slot_code, old.slot_code);
        assert_eq!(new.slot_seq, old.slot_seq);
        assert_eq!((new.email, new.display_name), (None, None));
        assert_eq!(repo.rows.len(), 1);
    }

    #[test]
    fn explicit_create_replaces_stale_active_metadata_but_refresh_merges() {
        let (mut repo, mut args, old) = seed();
        assert_eq!(ensure_slot(&mut repo, &args, "t1").unwrap(), old);
        args.display_name = Some("new".into());
        let updated = ensure_slot(&mut repo, &args, "t2").unwrap();
        assert_eq!(updated.email, old.email);
        let new = ensure_created_slot(&mut repo, &args, "t3").unwrap();
        assert_eq!(new.slot_code, old.slot_code);
        assert_eq!(new.display_name.as_deref(), Some("new"));
        assert_eq!(new.email, None);
        assert_eq!(repo.get(&old.slot_id).unwrap(), new);
    }
}
