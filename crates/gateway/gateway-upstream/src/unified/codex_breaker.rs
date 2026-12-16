//! Local to one gateway. Filter before affinity, then claim a single recovery
//! probe after acquiring a slot (a queued request can outlive the original filter).
use compact_str::CompactString;
use gateway_store::{FleetSnapshotStore, VmRuntimeRecord};
use parking_lot::Mutex;
use scheduler_proto::NodeKey;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_KEYS: usize = 16_384;
// At a 1 s initial delay the last step already reaches the 3600 s limit.
const BACKOFF: [u64; 12] = [1, 2, 5, 10, 20, 50, 100, 200, 500, 1000, 2000, 5000];
const RETAIN_AFTER_EXPIRY: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy)]
struct Policy {
    initial: u64,
    maximum: u64,
}

impl Policy {
    fn read(routing: &Value) -> Option<Self> {
        let cfg = &routing["failover"]["codex_overload"];
        if cfg["enabled"] == false {
            return None;
        }
        let seconds = |name: &str, default| {
            cfg[name]
                .as_f64()
                .filter(|s| s.fract() == 0.0 && *s >= 0.0)
                .map(|s| s as u64)
                .unwrap_or(default)
                .clamp(1, 3600)
        };
        let initial = seconds("cooldown_sec", 60);
        let maximum = if cfg["backoff_enabled"] == false {
            initial
        } else {
            seconds("max_cooldown_sec", 300).max(initial)
        };
        Some(Self { initial, maximum })
    }

    fn delay(self, step: usize) -> Duration {
        // 1, 2, 5, 10, 20, 50 ... gives 60, 120, 300 seconds by default.
        let multiplier = BACKOFF[step.min(BACKOFF.len() - 1)];
        Duration::from_secs((self.initial * multiplier).min(self.maximum))
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Account {
    owner: Option<CompactString>,
    id: CompactString,
}

impl Account {
    fn from_vm(vm: &VmRuntimeRecord) -> Self {
        let id = vm
            .account_id
            .as_deref()
            .map(str::trim)
            .map(|id| id.strip_prefix("openai:").unwrap_or(id))
            .filter(|id| !id.is_empty() && !id.starts_with("tok:"));
        Self {
            owner: vm.owner_id.clone().filter(|s| !s.is_empty()),
            id: id
                .map(CompactString::from)
                .unwrap_or_else(|| vm.node_key.clone()),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    account: Account,
    model: CompactString,
}

struct Circuit {
    until: Instant,
    step: usize,
    probing: bool,
}

#[derive(Default)]
struct State {
    circuits: HashMap<Key, Circuit>,
    epoch: u64,
    last_prune: Option<Instant>,
}

#[derive(Clone, Default)]
pub(crate) struct Breaker(Arc<Mutex<State>>);

impl Breaker {
    pub(super) fn route(&self, routing: &Value, model: &str) -> Option<Route> {
        let Some(policy) = Policy::read(routing) else {
            // Invalidate outstanding permits too. An older stream must not reopen
            // a breaker after the operator disables and re-enables it.
            let mut state = self.0.lock();
            state.epoch = state.epoch.wrapping_add(1);
            state.circuits.clear();
            return None;
        };
        Some(Route {
            breaker: self.clone(),
            policy,
            model: gateway_platform::codex_oauth::resolve_codex_fast_alias(model)
                .0
                .to_ascii_lowercase()
                .into(),
        })
    }
}

pub(super) struct Route {
    breaker: Breaker,
    policy: Policy,
    model: CompactString,
}

impl Route {
    pub(super) fn exclude(
        &self,
        fleet: &dyn FleetSnapshotStore,
        excluded: &mut Vec<NodeKey>,
        now: Instant,
    ) {
        let blocked: HashSet<_> = {
            let mut state = self.breaker.0.lock();
            if state.circuits.is_empty() {
                return;
            }
            if state
                .last_prune
                .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(60))
            {
                state.circuits.retain(|_, c| {
                    c.probing || now.saturating_duration_since(c.until) < RETAIN_AFTER_EXPIRY
                });
                state.last_prune = Some(now);
            }
            state
                .circuits
                .iter()
                .filter(|(key, c)| key.model == self.model && (c.probing || c.until > now))
                .map(|(key, _)| key.account.clone())
                .collect()
        };
        if !blocked.is_empty() {
            exclude_accounts(fleet, excluded, |account| blocked.contains(account));
        }
    }

    pub(super) fn admit(&self, vm: &VmRuntimeRecord, now: Instant) -> Option<Attempt> {
        let key = Key {
            account: Account::from_vm(vm),
            model: self.model.clone(),
        };
        let mut state = self.breaker.0.lock();
        let probe = if let Some(circuit) = state.circuits.get_mut(&key) {
            if circuit.probing || circuit.until > now {
                return None;
            }
            circuit.probing = true;
            true
        } else {
            false
        };
        Some(Attempt {
            breaker: self.breaker.clone(),
            policy: self.policy,
            epoch: state.epoch,
            key,
            probe,
        })
    }
}

fn exclude_accounts(
    fleet: &dyn FleetSnapshotStore,
    excluded: &mut Vec<NodeKey>,
    blocked: impl Fn(&Account) -> bool,
) {
    for vm in fleet.list_vms() {
        if vm.node_key.starts_with("codex_vm:")
            && blocked(&Account::from_vm(&vm))
            && !excluded.contains(&vm.node_key)
        {
            excluded.push(vm.node_key.clone());
        }
    }
}

pub(super) struct Attempt {
    breaker: Breaker,
    policy: Policy,
    epoch: u64,
    key: Key,
    probe: bool,
}

impl Attempt {
    /// Keep the same account out of this request even if another attempt
    /// takes longer than the cooldown. Do not permanently unbind other sessions.
    pub(super) fn exclude_siblings(
        &self,
        fleet: &dyn FleetSnapshotStore,
        excluded: &mut Vec<NodeKey>,
    ) {
        exclude_accounts(fleet, excluded, |account| account == &self.key.account);
    }

    pub(super) fn overload(&mut self, now: Instant) {
        let mut state = self.breaker.0.lock();
        if self.epoch != state.epoch {
            return;
        }
        // Concurrent failures from the same wave consume one step. Only the
        // holder of the half-open permit can advance the ladder.
        let step = match state.circuits.get(&self.key) {
            Some(circuit) if self.probe => circuit.step.saturating_add(1),
            Some(_) => return,
            None => 0,
        };
        if step == 0 && state.circuits.len() >= MAX_KEYS {
            let victim = state
                .circuits
                .iter()
                .filter(|(_, c)| !c.probing)
                .min_by_key(|(_, c)| c.until)
                .map(|(k, _)| k.clone());
            let Some(victim) = victim else { return };
            state.circuits.remove(&victim);
        }
        let delay = self.policy.delay(step);
        state.circuits.insert(
            self.key.clone(),
            Circuit {
                until: now + delay,
                step,
                probing: false,
            },
        );
        self.probe = false;
        drop(state);
        tracing::info!(model = %self.key.model, cooldown_sec = delay.as_secs(), step, "Codex account overloaded");
    }

    pub(super) fn success(&mut self) {
        if self.probe {
            let mut state = self.breaker.0.lock();
            if self.epoch == state.epoch {
                state.circuits.remove(&self.key);
            }
            self.probe = false;
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        // Cancellation or an unrelated upstream error is not proof of recovery.
        if self.probe {
            let mut state = self.breaker.0.lock();
            if self.epoch == state.epoch
                && let Some(circuit) = state.circuits.get_mut(&self.key)
            {
                circuit.probing = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn vm(slot: &str, account: &str, owner: &str) -> VmRuntimeRecord {
        VmRuntimeRecord {
            node_key: format!("codex_vm:{slot}").into(),
            account_id: Some(account.into()),
            owner_id: Some(owner.into()),
            ..Default::default()
        }
    }

    #[test]
    fn one_probe_per_account_and_model_backoff_on_failure_reset_on_success() {
        let breaker = Breaker::default();
        let route = breaker.route(&json!({}), "GPT-5.4").unwrap();
        let fast = breaker.route(&json!({}), "gpt-5.4-fast").unwrap();
        let primary = vm("a", "a1", "owner");
        let alias = vm("b", "openai:a1", "owner");
        let mut now = Instant::now();
        let mut attempt = route.admit(&primary, now).unwrap();
        let mut parallel_failure = route.admit(&alias, now).unwrap();
        let mut parallel_success = route.admit(&primary, now).unwrap();
        for seconds in [60, 120, 300, 300] {
            attempt.overload(now);
            assert!(fast.admit(&alias, now).is_none());
            parallel_failure.overload(now);
            parallel_success.success();
            let expires = now + Duration::from_secs(seconds);
            assert!(
                route
                    .admit(&alias, expires - Duration::from_millis(1))
                    .is_none()
            );
            assert!(route.admit(&vm("c", "a1", "other-owner"), now).is_some());
            assert!(route.admit(&vm("d", "a2", "owner"), now).is_some());
            assert!(
                breaker
                    .route(&json!({}), "gpt-5.5")
                    .unwrap()
                    .admit(&primary, now)
                    .is_some()
            );
            now = expires;
            attempt = route.admit(&alias, now).unwrap();
            assert!(route.admit(&primary, now).is_none());
        }
        attempt.success();
        let mut next = route.admit(&primary, now).unwrap();
        let _parallel = route.admit(&alias, now).unwrap();
        next.overload(now);
        assert!(
            route
                .admit(&primary, now + Duration::from_secs(60))
                .is_some()
        );
    }

    #[test]
    fn cancelled_probe_releases_permit_and_disable_invalidates_inflight_attempts() {
        let breaker = Breaker::default();
        let vm = vm("a", "a1", "owner");
        let cfg = json!({"failover":{"codex_overload":{"cooldown_sec":7,"backoff_enabled":false}}});
        let route = breaker.route(&cfg, "gpt").unwrap();
        let now = Instant::now();
        route.admit(&vm, now).unwrap().overload(now);
        let ready = now + Duration::from_secs(7);
        drop(route.admit(&vm, ready).unwrap());
        route.admit(&vm, ready).unwrap().overload(ready);
        let mut stale = route.admit(&vm, ready + Duration::from_secs(7)).unwrap();
        assert!(
            breaker
                .route(
                    &json!({"failover":{"codex_overload":{"enabled":false}}}),
                    "gpt"
                )
                .is_none()
        );
        stale.overload(ready);
        let again = breaker.route(&cfg, "gpt").unwrap();
        assert!(again.admit(&vm, ready).is_some());
    }

    #[test]
    fn custom_cap_and_safe_bounds() {
        let policy = |initial, max| {
            Policy::read(&json!({"failover":{"codex_overload":{
                "cooldown_sec":initial,"max_cooldown_sec":max
            }}}))
            .unwrap()
        };
        assert_eq!(policy(20, 35).delay(1).as_secs(), 35);
        assert_eq!(policy(90, 5).delay(2).as_secs(), 90);
        assert_eq!(policy(0, 8000).delay(0).as_secs(), 1);
        assert_eq!(policy(0, 8000).delay(11).as_secs(), 3600);
    }
}
