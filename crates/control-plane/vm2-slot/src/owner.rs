//! Host uid = `KIN_VM_UID_BASE` + slot index (non-numeric and 0 fall back to 1, sharing 10001).

use crate::env::SlotEnv;
use crate::jscompat_local::json::{JsValue, js_number_to_string, js_string_to_number};
use crate::kind::str_or_empty;
use crate::util::{current_gid, running_as_root};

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

fn or_number(a: Option<f64>, b: impl FnOnce() -> Option<f64>) -> Option<f64> {
    match a {
        Some(n) if n != 0.0 && !n.is_nan() => Some(n),
        _ => b(),
    }
}

pub fn slot_index(vm: &JsValue) -> f64 {
    or_number(index_of(vm.get("id")), || index_of(vm.get("name")))
        .filter(|n| *n != 0.0 && !n.is_nan())
        .unwrap_or(1.0)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlotOwner {
    pub uid: f64,
    pub gid: f64,
}

impl SlotOwner {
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

pub fn slot_runtime_owner(vm: &JsValue, env: &SlotEnv) -> SlotOwner {
    let n = slot_index(vm);
    let base = env_number(env, "KIN_VM_UID_BASE", 10000.0);
    let gid = env_number(env, "KIN_VM_GID", 987.0);
    SlotOwner {
        uid: if base.is_finite() { base } else { 10000.0 } + n,
        gid: if gid.is_finite() { gid } else { 987.0 },
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FileOwner {
    Slot(SlotOwner),
    NonRoot { uid: Option<f64>, gid: u32 },
}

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

pub fn runtime_file_owner(vm: &JsValue, env: &SlotEnv) -> FileOwner {
    runtime_file_owner_as(vm, env, running_as_root(), current_gid())
}

impl FileOwner {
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

pub fn socks_uid_for(vm: &JsValue, env: &SlotEnv) -> String {
    let base = env_number(env, "KIN_VM_UID_BASE", 10000.0);
    js_number_to_string(base + slot_index(vm))
}

pub fn runtime_user(vm: &JsValue, env: &SlotEnv) -> String {
    let gid = match env.get("KIN_VM_GID") {
        Some(v) if !v.is_empty() => v.to_string(),
        _ => "987".to_string(),
    };
    format!("{}:{}", socks_uid_for(vm, env), gid)
}

pub fn official_cc_uid_gid(vm_id: &str, env: &SlotEnv) -> SlotOwner {
    let n = or_number(parse_vm_index(vm_id), || Some(1.0)).unwrap_or(1.0);
    let base = env_number(env, "KIN_VM_UID_BASE", 10000.0);
    let gid = env_number(env, "KIN_VM_GID", 987.0);
    SlotOwner { uid: base + n, gid }
}

pub fn pad_vm(n: f64) -> String {
    let s = js_number_to_string(n);
    if s.chars().count() < 2 {
        format!("0{s}")
    } else {
        s
    }
}

pub fn next_numeric_index<'a>(vms: impl IntoIterator<Item = &'a JsValue>) -> u64 {
    let mut used = std::collections::BTreeSet::new();
    for v in vms {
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
