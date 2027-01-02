use super::*;

pub(super) fn accounts(i: &ListInputs) -> &[Value] {
    i.account_snapshot
        .as_ref()
        .and_then(|s| s.get("accounts"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn is_leftover_vm_keyed_account(a: &Value, vm: &Value) -> bool {
    let uuid = or(&[
        vm.get("account_uuid"),
        path(Some(vm), &["claude", "account_uuid"]),
    ]);
    if !truthy(uuid) {
        return false;
    }
    a.get("account_id") == vm.get("id") && a.get("account_id") != uuid && !truthy(a.get("email"))
}

fn is_seed_account_row(a: &Value) -> bool {
    let u = a
        .get("unified")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let probe = or(&[a.get("last_probe"), u.get("last_probe")]);
    if truthy(probe)
        && (at(probe, "ok") == Some(&Value::Bool(true))
            || at(probe, "ok") == Some(&Value::Bool(false))
            || truthy(at(probe, "at")))
    {
        return false;
    }
    let e5 = path(Some(&u), &["headers", "5h"]);
    let e7 = path(Some(&u), &["headers", "7d"]);
    if present(at(e5, "utilization"))
        || truthy(at(e5, "status"))
        || truthy(at(e5, "reset"))
        || present(at(e7, "utilization"))
        || truthy(at(e7, "status"))
        || truthy(at(e7, "reset"))
    {
        return false;
    }
    let w5 = or(&[path(Some(&u), &["official", "5h"]), u.get("5h")]);
    let util = number_or0(at(w5, "utilization"));
    let status = string_or_empty(at(w5, "status"));
    let status = if status.is_empty() {
        "active".to_owned()
    } else {
        status.to_lowercase()
    };
    util == 0.0 && (status == "active" || !truthy(at(w5, "status"))) && !truthy(u.get("official"))
}

pub fn find_account<'a>(accs: &'a [Value], vm: &Value) -> Option<&'a Value> {
    let key = claude::account_session_key_for_vm(vm);
    if claude::scoped_identity(&key).is_some() {
        return claude::lookup(&key, vm["id"].as_str().unwrap_or_default(), |k| {
            accs.iter().find(|a| a["account_id"] == k)
        });
    }
    let uuid = or(&[
        vm.get("account_uuid"),
        path(Some(vm), &["claude", "account_uuid"]),
    ]);
    let uuid = if truthy(uuid) { uuid } else { None };
    if let Some(u) = uuid {
        if let Some(a) = accs.iter().find(|a| a.get("account_id") == Some(u)) {
            if !is_seed_account_row(a) {
                return Some(a);
            }
        }
    }
    accs.iter()
        .find(|a| {
            (a.get("vm_id") == vm.get("id") || a.get("account_id") == vm.get("id"))
                && !is_leftover_vm_keyed_account(a, vm)
                && !is_seed_account_row(a)
        })
        .or_else(|| uuid.and_then(|u| accs.iter().find(|a| a.get("account_id") == Some(u))))
}

#[derive(Clone, Debug, Default)]
pub struct AccountIndex {
    len: usize,
    by_account: HashMap<String, Vec<usize>>,
    by_vm: HashMap<String, Vec<usize>>,
}

impl AccountIndex {
    pub fn new(accs: &[Value]) -> Self {
        let mut ix = Self {
            len: accs.len(),
            ..Self::default()
        };
        for (n, a) in accs.iter().enumerate() {
            if let Some(Value::String(id)) = a.get("account_id") {
                ix.by_account.entry(id.clone()).or_default().push(n);
            }
            if let Some(Value::String(id)) = a.get("vm_id") {
                ix.by_vm.entry(id.clone()).or_default().push(n);
            }
        }
        ix
    }

    fn first_account<'a>(&self, accs: &'a [Value], id: &str) -> Option<&'a Value> {
        self.by_account
            .get(id)
            .and_then(|v| v.first())
            .map(|&n| &accs[n])
    }

    pub fn find<'a>(&self, accs: &'a [Value], vm: &Value) -> Option<&'a Value> {
        let uuid = or(&[
            vm.get("account_uuid"),
            path(Some(vm), &["claude", "account_uuid"]),
        ]);
        let uuid = if truthy(uuid) { uuid } else { None };
        let (Some(Value::String(id)), None | Some(Value::String(_))) = (vm.get("id"), uuid) else {
            return find_account(accs, vm);
        };
        if accs.len() != self.len {
            return find_account(accs, vm);
        }
        let key = claude::account_session_key_for_vm(vm);
        if claude::scoped_identity(&key).is_some() {
            return claude::lookup(&key, id, |k| self.first_account(accs, k));
        }
        let uuid_s = uuid.and_then(Value::as_str);
        if let Some(a) = uuid_s.and_then(|u| self.first_account(accs, u)) {
            if !is_seed_account_row(a) {
                return Some(a);
            }
        }
        let empty = Vec::new();
        let by_vm = self.by_vm.get(id.as_str()).unwrap_or(&empty);
        let by_acc = self.by_account.get(id.as_str()).unwrap_or(&empty);
        let (mut x, mut y) = (0, 0);
        while x < by_vm.len() || y < by_acc.len() {
            let n = match (by_vm.get(x), by_acc.get(y)) {
                (Some(&p), Some(&q)) if p == q => {
                    x += 1;
                    y += 1;
                    p
                }
                (Some(&p), Some(&q)) if p < q => {
                    x += 1;
                    p
                }
                (Some(&p), None) => {
                    x += 1;
                    p
                }
                (_, Some(&q)) => {
                    y += 1;
                    q
                }
                (None, None) => break,
            };
            let a = &accs[n];
            if !is_leftover_vm_keyed_account(a, vm) && !is_seed_account_row(a) {
                return Some(a);
            }
        }
        uuid_s.and_then(|u| self.first_account(accs, u))
    }
}
