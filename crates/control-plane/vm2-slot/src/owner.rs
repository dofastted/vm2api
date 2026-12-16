//! Host-side slot uid/gid (compat point 4) — ports of
//! `oauth/oauth-credentials.mjs:693-759` (`slotRuntimeOwner`, `runtimeFileOwner`,
//! `slotUidGidFromHomeDir`) and `vm/vm-runtime.mjs:237-256,324-327,785-806`
//! (`parseVmIndex`, `padVm`, `nextNumericIndex`, `officialCcUidGid`,
//! `socksUidFor`, `runtimeUser`).
//!
//! `uid = KIN_VM_UID_BASE (10000) + n`, `n` from `^vm-(\d+)$`(i) or `^0*(\d+)$`
//! on the id, then on the name, else 1 — every non-numeric id shares 10001 and
//! `n = 0` also falls back (JS `||`). `gid = KIN_VM_GID (987)`. The arithmetic is
//! done in doubles like Node (a 25-digit id gives `1e+24`-style text).

use crate::env::SlotEnv;
use crate::jscompat_local::json::{JsValue, js_number_to_string, js_string_to_number};
use crate::kind::str_or_empty;
use crate::util::{current_gid, running_as_root};

/// `parseVmIndex` / `slotIndexFromText`: `Number(m[1])` or `None`.
pub fn parse_vm_index(value: &str) -> Option<f64> {
    let digits = match value.get(..3) {
        Some(prefix) if prefix.eq_ignore_ascii_case("vm-") => {
            let rest = &value[3..];
            (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())).then_some(rest)
        }
        _ => None,
    };
    let digits = digits.or_else(|| {
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // /^0*(\d+)$/: the greedy 0* leaves at least one digit.
        let trimmed = value.trim_start_matches('0');
        Some(if trimmed.is_empty() {
            &value[value.len() - 1..]
        } else {
            trimmed
        })
    })?;
    Some(js_string_to_number(digits))
}

fn index_of(v: Option<&JsValue>) -> Option<f64> {
    parse_vm_index(&str_or_empty(v))
}

/// JS `a || b` on an optional number (0 and NaN are falsy).
fn or_number(a: Option<f64>, b: impl FnOnce() -> Option<f64>) -> Option<f64> {
    match a {
        Some(n) if n != 0.0 && !n.is_nan() => Some(n),
        _ => b(),
    }
}

/// The slot index used for uid derivation: id, then name, else 1.
pub fn slot_index(vm: &JsValue) -> f64 {
    or_number(index_of(vm.get("id")), || index_of(vm.get("name")))
        .filter(|n| *n != 0.0 && !n.is_nan())
        .unwrap_or(1.0)
}

/// `{ uid, gid }` as doubles (Node arithmetic).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlotOwner {
    pub uid: f64,
    pub gid: f64,
}

impl SlotOwner {
    /// The numeric ids for chown; `None` when Node would have produced an
    /// unusable value (chown then fails and is ignored, as in Node).
    pub fn ids(&self) -> Option<(u32, u32)> {
        let ok = |x: f64| {
            (x.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&x)).then_some(x as u32)
        };
        Some((ok(self.uid)?, ok(self.gid)?))
    }
}

fn env_number(env: &SlotEnv, key: &str, fallback: f64) -> f64 {
    match env.get(key) {
        Some(v) if !v.is_empty() => js_string_to_number(v),
        _ => fallback,
    }
}

/// `slotRuntimeOwner(vm)` — container `--user`, owner of run/ files.
pub fn slot_runtime_owner(vm: &JsValue, env: &SlotEnv) -> SlotOwner {
    let n = slot_index(vm);
    let base = env_number(env, "KIN_VM_UID_BASE", 10000.0);
    let gid = env_number(env, "KIN_VM_GID", 987.0);
    SlotOwner {
        uid: if base.is_finite() { base } else { 10000.0 } + n,
        gid: if gid.is_finite() { gid } else { 987.0 },
    }
}

/// Owner for files the control plane writes into a slot's run/home.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FileOwner {
    /// Root control plane: chown to the slot uid:gid.
    Slot(SlotOwner),
    /// Non-root: uid stays the slot uid (or -1 without an id), gid = our gid.
    NonRoot { uid: Option<f64>, gid: u32 },
}

/// `runtimeFileOwner(vm)` with an explicit privilege flag.
pub fn runtime_file_owner_as(vm: &JsValue, env: &SlotEnv, root: bool, own_gid: u32) -> FileOwner {
    let slot = slot_runtime_owner(vm, env);
    if root {
        return FileOwner::Slot(slot);
    }
    let has_id = vm.get("id").is_some_and(JsValue::truthy);
    FileOwner::NonRoot {
        uid: has_id.then_some(slot.uid),
        gid: own_gid,
    }
}

/// `runtimeFileOwner(vm)` for this process.
pub fn runtime_file_owner(vm: &JsValue, env: &SlotEnv) -> FileOwner {
    runtime_file_owner_as(vm, env, running_as_root(), current_gid())
}

impl FileOwner {
    /// `(uid, gid)` for `chown(2)`, `None` = leave unchanged (`-1`).
    pub fn chown_ids(&self) -> (Option<u32>, Option<u32>) {
        let conv = |x: f64| {
            (x.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&x)).then_some(x as u32)
        };
        match self {
            FileOwner::Slot(o) => (conv(o.uid), conv(o.gid)),
            FileOwner::NonRoot { uid, gid } => (uid.and_then(conv), Some(*gid)),
        }
    }
}

/// `slotUidGidFromHomeDir(homeDir)`: id from `/<id>/cli-home[/]`.
pub fn slot_owner_from_home_dir(home_dir: &str, env: &SlotEnv) -> Option<SlotOwner> {
    let norm = home_dir.replace('\\', "/");
    let lower = norm.to_lowercase();
    let stripped_len = if lower.ends_with("/cli-home/") {
        norm.len() - "/cli-home/".len()
    } else if lower.ends_with("/cli-home") {
        norm.len() - "/cli-home".len()
    } else {
        return None;
    };
    let head = &norm[..stripped_len];
    let id = &head[head.rfind('/')? + 1..];
    if id.is_empty() {
        return None;
    }
    let mut vm = crate::jscompat_local::json::JsObject::new();
    vm.set("id", id);
    Some(slot_runtime_owner(&JsValue::Object(vm), env))
}

/// `socksUidFor(vm)` — `String(UID_BASE + n)` with the module-load `UID_BASE`
/// (`Number(KIN_VM_UID_BASE || 10000)`, no finiteness fallback).
pub fn socks_uid_for(vm: &JsValue, env: &SlotEnv) -> String {
    let base = env_number(env, "KIN_VM_UID_BASE", 10000.0);
    js_number_to_string(base + slot_index(vm))
}

/// `runtimeUser(vm)` — `"<uid>:<GID>"`, GID being the raw `KIN_VM_GID || 987` text.
pub fn runtime_user(vm: &JsValue, env: &SlotEnv) -> String {
    let gid = match env.get("KIN_VM_GID") {
        Some(v) if !v.is_empty() => v.to_string(),
        _ => "987".to_string(),
    };
    format!("{}:{}", socks_uid_for(vm, env), gid)
}

/// `officialCcUidGid(vmId)` — id only, no name fallback.
pub fn official_cc_uid_gid(vm_id: &str, env: &SlotEnv) -> SlotOwner {
    let n = or_number(parse_vm_index(vm_id), || Some(1.0)).unwrap_or(1.0);
    let base = env_number(env, "KIN_VM_UID_BASE", 10000.0);
    let gid = env_number(env, "KIN_VM_GID", 987.0);
    SlotOwner { uid: base + n, gid }
}

/// `padVm(n)`.
pub fn pad_vm(n: f64) -> String {
    let s = js_number_to_string(n);
    if s.chars().count() < 2 {
        format!("0{s}")
    } else {
        s
    }
}

/// `nextNumericIndex(vms)`: lowest positive index not used by any name/id.
pub fn next_numeric_index<'a>(vms: impl IntoIterator<Item = &'a JsValue>) -> u64 {
    let mut used = std::collections::BTreeSet::new();
    for v in vms {
        // parseVmIndex(name) ?? parseVmIndex(id)
        let n = index_of(v.get("name")).or_else(|| index_of(v.get("id")));
        if let Some(n) = n {
            if n != 0.0 && !n.is_nan() && n.fract() == 0.0 && n > 0.0 && n < 1e15 {
                used.insert(n as u64);
            }
        }
    }
    let mut n = 1u64;
    while used.contains(&n) {
        n += 1;
    }
    n
}
