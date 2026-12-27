//! Claude quota rows, probe flights and new-session limits belong to a subscription.

use serde_json::{Map, Value};
use std::borrow::Borrow;

fn text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Accept both the raw slot and the flattened panel/scheduler summary. UUIDs contain no colon.
pub fn account_session_key_for_vm(vm: &Value) -> String {
    let field = |key: &str| text(vm["claude"].get(key)).or_else(|| text(vm.get(key)));
    let Some(account) = field("account_uuid") else {
        return text(vm.get("id")).unwrap_or_default().to_owned();
    };
    match field("org_uuid") {
        Some(org) => format!("claude:{account}:{org}"),
        None => account.to_owned(),
    }
}

pub fn scoped_identity(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix("claude:")?.split_once(':')
}

/// Untagged pre-upgrade rows can only be attributed to their original slot when one is known.
pub fn legacy_matches(row: &Map<String, Value>, org: &str, vm_id: &str) -> bool {
    let unified = row.get("unified");
    let markers = [
        text(row.get("org_uuid")),
        text(unified.and_then(|u| u.get("org_uuid"))),
        text(unified.and_then(|u| u.pointer("/subscription_profile/org_uuid"))),
    ];
    if markers.iter().any(Option::is_some) {
        return markers.into_iter().flatten().all(|saved| saved == org);
    }
    text(row.get("vm_id")).is_none_or(|id| id == vm_id)
}

/// Never let a stale VM binding or a bare UUID shadow an existing organization row.
pub fn lookup<T: Borrow<Value>>(
    key: &str,
    vm_id: &str,
    get: impl Fn(&str) -> Option<T>,
) -> Option<T> {
    get(key).or_else(|| {
        let (account, org) = scoped_identity(key)?;
        get(account).filter(|a| {
            a.borrow()
                .as_object()
                .is_some_and(|row| legacy_matches(row, org, vm_id))
        })
    })
}
