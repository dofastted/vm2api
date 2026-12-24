//! Pure account-channel health reducer; no scheduling or persistence side effects.

pub mod adapters;
pub mod breaker;
mod model;
pub use model::*;

use std::collections::BTreeMap;

use ReasonCode::*;

const RETRY_MS: u64 = 60_000;
const MAX_WIRE_MS: u64 = 9_007_199_254_740_991;
const HISTORY: usize = 3;
pub const BAN_SUSPECT_QUARANTINE_MS: u64 = 300_000;
pub const BAN_SUSPECT_CONFIRM_WINDOW_MS: u64 = 1_800_000;
pub const LONG_LIVED_CAPACITY_THRESHOLD_MS: u64 = 60_000;
pub const CONSECUTIVE_403_STRIKE_THRESHOLD: u8 = 3;
pub const CONSECUTIVE_403_STRIKE_WINDOW_MS: u64 = 600_000;

#[derive(Clone, Copy)]
enum Effect {
    Clear(Axis),
    Action(UserAction),
    AuthProbe,
    SuspectedBan,
    Revoked,
    Banned,
    Capacity,
    Path(PathFault),
}

impl Effect {
    fn axis(self) -> Axis {
        match self {
            Self::Clear(axis) => axis,
            Self::Action(_)
            | Self::AuthProbe
            | Self::SuspectedBan
            | Self::Revoked
            | Self::Banned => Axis::Credential,
            Self::Capacity => Axis::Capacity,
            Self::Path(_) => Axis::Path,
        }
    }
}

fn effect(code: ReasonCode) -> Option<Effect> {
    Some(match code {
        InferenceSucceeded | CredentialValidated | CredentialReplaced => {
            Effect::Clear(Axis::Credential)
        }
        PathRestored => Effect::Clear(Axis::Path),
        CapacityAvailable => Effect::Clear(Axis::Capacity),
        Reauth => Effect::Action(UserAction::Reauth),
        VerifyAccount => Effect::Action(UserAction::VerifyAccount),
        LocationUnsupported => Effect::Action(UserAction::ChangeLocation),
        ClientUnsupported => Effect::Action(UserAction::ChangeClient),
        AccountIneligible => Effect::Action(UserAction::CheckEligibility),
        AuthRejected => Effect::AuthProbe,
        BanSuspected => Effect::SuspectedBan,
        CredentialRevoked => Effect::Revoked,
        AccountBanned => Effect::Banned,
        RateLimited | QuotaExhausted | Overloaded => Effect::Capacity,
        KernelBusy => Effect::Path(PathFault::KernelBusy),
        HostAdmission => Effect::Path(PathFault::HostAdmission),
        ProxyEgress => Effect::Path(PathFault::ProxyEgress),
        Timeout => Effect::Path(PathFault::Timeout),
        Transport => Effect::Path(PathFault::Transport),
        BreakerOpen => Effect::Path(PathFault::BreakerOpen),
        OperatorPaused => return None,
    })
}

fn polarity(effect: Effect) -> u8 {
    match effect {
        Effect::Banned => 3,
        Effect::Revoked => 2,
        Effect::Clear(_) => 1,
        _ => 0,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    current: Evidence,
    until_ms: u64,
    confirm_deadline_ms: u64,
    history: Vec<Evidence>,
    http_status: Option<u16>,
    message: Option<String>,
    action_url: Option<String>,
    strike_timestamps_ms: Vec<u64>,
    strike_threshold: u8,
    strike_window_ms: u64,
}

fn sanitize_message(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let trimmed: String = collapsed.chars().take(240).collect();
    Some(trimmed)
}

fn push_history(history: &mut Vec<Evidence>, evidence: Evidence) {
    if history.len() == HISTORY {
        history.remove(0);
    }
    history.push(evidence);
}

fn strike_progress(entry: &Entry) -> Option<StrikeProgress> {
    if entry.strike_threshold >= 2 && !entry.strike_timestamps_ms.is_empty() {
        Some(StrikeProgress {
            count: entry.strike_timestamps_ms.len().min(u8::MAX as usize) as u8,
            threshold: entry.strike_threshold,
            window_ms: entry.strike_window_ms,
        })
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthState {
    last_test: Option<GeminiModelTest>,
    channel: Channel,
    entries: BTreeMap<(Axis, Scope), Entry>,
    operator_pause: Option<OperatorPause>,
    auth_403_strikes: Vec<u64>,
}

impl HealthState {
    pub fn new(channel: Channel) -> Self {
        Self {
            channel,
            last_test: None,
            entries: BTreeMap::new(),
            operator_pause: None,
            auth_403_strikes: Vec::new(),
        }
    }

    pub fn channel(&self) -> Channel {
        self.channel
    }

    pub fn operator_pause(&self) -> Option<OperatorPause> {
        self.operator_pause
    }

    pub fn with_operator_pause(mut self, pause: Option<OperatorPause>) -> Self {
        self.operator_pause = pause;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Accepted {
    pub axis: Axis,
    pub scope: Scope,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    pub state: HealthState,
    pub events: Vec<Accepted>,
}

fn can_replace(
    previous_entry: &Entry,
    incoming: Evidence,
    incoming_effect: Effect,
    strike_based: bool,
) -> bool {
    use std::cmp::Ordering::*;

    let previous = previous_entry.current;
    let Some(previous_effect) = effect(previous.code) else {
        return false;
    };
    let strength = incoming.source.strength().cmp(&previous.source.strength());
    let order = incoming.observed_at_ms.cmp(&previous.observed_at_ms);
    if order == Less {
        return false;
    }
    if incoming.code == CredentialReplaced {
        return order == Greater;
    }
    if previous.code == AccountBanned {
        return false;
    }
    if previous.code == CredentialRevoked {
        return incoming.code == AccountBanned && (order == Greater || strength != Less);
    }
    if previous.code == BanSuspected {
        return match incoming.code {
            BanSuspected => {
                if strike_based {
                    order == Greater || (order == Equal && strength != Less)
                } else if incoming.observed_at_ms < previous_entry.until_ms {
                    false
                } else if incoming.observed_at_ms <= previous_entry.confirm_deadline_ms {
                    strength != Less
                } else {
                    order == Greater
                }
            }
            AccountBanned | CredentialRevoked => order == Greater || strength != Less,
            _ if matches!(incoming_effect, Effect::Clear(Axis::Credential)) => {
                incoming.observed_at_ms >= previous_entry.until_ms && strength != Less
            }
            _ if matches!(incoming_effect, Effect::Action(_)) => {
                incoming.observed_at_ms >= previous_entry.until_ms
                    && (order == Greater || strength != Less)
            }
            _ => false,
        };
    }
    match (order, previous_effect, incoming_effect) {
        (Equal, _, _) => {
            (
                incoming.source.strength(),
                polarity(incoming_effect),
                incoming.code,
            ) > (
                previous.source.strength(),
                polarity(previous_effect),
                previous.code,
            )
        }
        (Greater, _, Effect::Clear(_))
            if incoming.source == Source::Refresh
                && incoming.code == CredentialValidated
                && previous.code == AuthRejected =>
        {
            true
        }
        (Greater, Effect::Clear(_), _) => true,
        (Greater, _, Effect::Clear(_)) => strength != Less,
        (Greater, _, _) => true,
        (Less, _, _) => false,
    }
}

pub fn apply(mut state: HealthState, observation: Observation, now_ms: u64) -> Transition {
    let mut events = Vec::new();
    if state.channel != observation.channel
        || observation.observed_at_ms > now_ms
        || now_ms > MAX_WIRE_MS
        || observation.source == Source::Timer
        || observation.source == Source::ModelTest && state.channel != Channel::GeminiHost
    {
        return Transition { state, events };
    }

    let source = observation.source;
    let is_gemini_host_inference_signal = |code: ReasonCode| {
        matches!(
            code,
            AccountBanned
                | CredentialRevoked
                | BanSuspected
                | VerifyAccount
                | Reauth
                | LocationUnsupported
                | ClientUnsupported
                | AccountIneligible
                | AuthRejected
                | InferenceSucceeded
        )
    };
    if state.channel == Channel::GeminiHost
        && source != Source::ModelTest
        && !(source == Source::Refresh
            && observation
                .signals
                .iter()
                .all(|s| matches!(s.code, Reauth | ProxyEgress | PathRestored)))
        && !(source == Source::Inference
            && !observation.signals.is_empty()
            && observation
                .signals
                .iter()
                .all(|s| is_gemini_host_inference_signal(s.code)))
    {
        return Transition { state, events };
    }
    if state.channel == Channel::GeminiHost
        && source == Source::Inference
        && observation
            .signals
            .iter()
            .all(|s| s.code == InferenceSucceeded)
    {
        // Inference success on GeminiHost never validates an untested credential,
        // but it does reset the consecutive non-edge 403 strike counter.
        state.auth_403_strikes.clear();
        return Transition { state, events };
    }
    let observed_at_ms = observation.observed_at_ms;
    if source == Source::ModelTest
        && state
            .last_test
            .as_ref()
            .is_some_and(|test| test.observed_at_ms > observed_at_ms)
    {
        return Transition { state, events };
    }
    for signal in observation.signals {
        // A local binding check can only clear the missing binding it retried.
        if state.channel == Channel::GeminiHost
            && source == Source::Refresh
            && signal.code == PathRestored
            && !state
                .entries
                .get(&(Axis::Path, Scope::Account))
                .is_some_and(|entry| {
                    entry.current.source == Source::Refresh
                        && entry.current.code == ProxyEgress
                        && entry.until_ms <= observed_at_ms
                })
        {
            continue;
        }
        if state.channel == Channel::GeminiHost
            && source == Source::Refresh
            && signal.code == ProxyEgress
        {
            // A manual retry or a concurrent onboarding step can hit the same
            // missing binding. Keep the original deadline and any reauth verdict.
            if state
                .entries
                .get(&(Axis::Credential, Scope::Account))
                .is_some_and(|e| e.current.code == Reauth)
                || state
                    .entries
                    .get(&(Axis::Path, Scope::Account))
                    .is_some_and(|e| e.current.code == ProxyEgress && observed_at_ms < e.until_ms)
            {
                continue;
            }
        }
        if signal.code == InferenceSucceeded && source != Source::Inference
            || signal.code == CredentialReplaced
                && !matches!(source, Source::Refresh | Source::Inference)
        {
            continue;
        }
        if signal.code == InferenceSucceeded {
            accept(
                &mut state,
                Signal::account(PathRestored),
                source,
                observed_at_ms,
                &mut events,
            );
        }
        if source == Source::Inference
            && matches!(signal.code, RateLimited | QuotaExhausted | Overloaded)
        {
            let expired_quarantine = state
                .entries
                .get(&(Axis::Credential, Scope::Account))
                .is_some_and(|held| {
                    held.current.code == BanSuspected && held.until_ms <= observed_at_ms
                });
            if expired_quarantine {
                accept(
                    &mut state,
                    Signal::account(CredentialValidated),
                    source,
                    observed_at_ms,
                    &mut events,
                );
            }
        }
        accept(&mut state, signal, source, observed_at_ms, &mut events);
    }
    if source == Source::ModelTest {
        reconcile_gemini_limit(&mut state);
    }
    Transition { state, events }
}

// A later scoped 429 replaces the account failure's retry deadline. It cannot
// restore the validation that preceded that failure. Also reconcile old PG rows.
fn reconcile_gemini_limit(state: &mut HealthState) {
    let account = (Axis::Capacity, Scope::Account);
    let Some(failure) = state.entries.get(&account) else {
        return;
    };
    if !matches!(failure.current.code, Overloaded | RateLimited) {
        return;
    }
    let failed_at = failure.current.observed_at_ms;
    if !state.entries.iter().any(|((axis, scope), e)| {
        *axis == Axis::Capacity
            && *scope != Scope::Account
            && e.current.code == RateLimited
            && e.current.observed_at_ms > failed_at
    }) {
        return;
    }
    state.entries.remove(&account);
    let credential = (Axis::Credential, Scope::Account);
    if state.entries.get(&credential).is_some_and(|e| {
        e.current.code == CredentialValidated && e.current.observed_at_ms <= failed_at
    }) {
        state.entries.remove(&credential);
    }
}

/// Reset state for a newly imported/replaced credential, clearing prior credential faults and capacity windows.
pub fn reset_for_new_credential(
    channel: Channel,
    source: Source,
    observed_at_ms: u64,
    now_ms: u64,
) -> Transition {
    let state = HealthState::new(channel);
    if !matches!(source, Source::Refresh | Source::Inference)
        || observed_at_ms > now_ms
        || now_ms > MAX_WIRE_MS
    {
        return Transition {
            state,
            events: Vec::new(),
        };
    }
    apply(
        state,
        Observation {
            channel,
            source,
            observed_at_ms,
            signals: vec![Signal::account(CredentialReplaced)],
        },
        now_ms,
    )
}

/// Explicit operator unban clearing `AccountBanned` or `BanSuspected` (ordinary inference/refresh cannot).
pub fn manual_unban(mut state: HealthState, observed_at_ms: u64, now_ms: u64) -> Transition {
    let mut events = Vec::new();
    if observed_at_ms > now_ms || now_ms > MAX_WIRE_MS {
        return Transition { state, events };
    }
    let key = (Axis::Credential, Scope::Account);
    let can_clear = match state.entries.get(&key) {
        None => true,
        Some(held) => {
            matches!(held.current.code, AccountBanned | BanSuspected)
                && observed_at_ms >= held.current.observed_at_ms
        }
    };
    if !can_clear {
        return Transition { state, events };
    }
    let evidence = Evidence {
        source: Source::Refresh,
        code: CredentialValidated,
        observed_at_ms,
    };
    let until_ms = observed_at_ms.saturating_add(RETRY_MS).min(MAX_WIRE_MS);
    let entry = state.entries.entry(key).or_insert_with(|| Entry {
        current: evidence,
        until_ms,
        confirm_deadline_ms: 0,
        history: Vec::with_capacity(HISTORY),
        http_status: None,
        message: None,
        action_url: None,
        strike_timestamps_ms: Vec::new(),
        strike_threshold: 0,
        strike_window_ms: 0,
    });
    entry.current = evidence;
    entry.until_ms = until_ms;
    entry.confirm_deadline_ms = 0;
    entry.http_status = None;
    entry.message = None;
    entry.action_url = None;
    entry.strike_timestamps_ms.clear();
    entry.strike_threshold = 0;
    entry.strike_window_ms = 0;
    state.auth_403_strikes.clear();
    push_history(&mut entry.history, evidence);
    events.push(Accepted {
        axis: Axis::Credential,
        scope: Scope::Account,
        evidence,
    });
    Transition { state, events }
}

/// Operator unrest clears capacity, path and recoverable faults. Other action-required and banned/revoked states need `clear_ban`.
pub fn clear_recoverable(
    mut state: HealthState,
    clear_ban: bool,
    observed_at_ms: u64,
    now_ms: u64,
) -> Transition {
    let mut events = Vec::new();
    if observed_at_ms > now_ms || now_ms > MAX_WIRE_MS {
        return Transition { state, events };
    }
    state
        .entries
        .retain(|(axis, _), _| *axis != Axis::Capacity && *axis != Axis::Path);
    state.auth_403_strikes.clear();
    let key = (Axis::Credential, Scope::Account);
    if let Some(held) = state.entries.get(&key) {
        let should_clear = match held.current.code {
            AuthRejected | BanSuspected => true,
            Reauth
                if state.channel == Channel::GeminiNative
                    && held.current.source == Source::Inference =>
            {
                true
            }
            AccountBanned | CredentialRevoked | Reauth | VerifyAccount | LocationUnsupported
            | ClientUnsupported | AccountIneligible => clear_ban,
            _ => false,
        };
        if should_clear && held.current.observed_at_ms <= observed_at_ms {
            let evidence = Evidence {
                source: Source::Refresh,
                code: CredentialValidated,
                observed_at_ms,
            };
            let until_ms = observed_at_ms.saturating_add(RETRY_MS).min(MAX_WIRE_MS);
            state.entries.insert(
                key,
                Entry {
                    current: evidence,
                    until_ms,
                    confirm_deadline_ms: 0,
                    history: vec![evidence],
                    http_status: None,
                    message: None,
                    action_url: None,
                    strike_timestamps_ms: Vec::new(),
                    strike_threshold: 0,
                    strike_window_ms: 0,
                },
            );
            events.push(Accepted {
                axis: Axis::Credential,
                scope: Scope::Account,
                evidence,
            });
        }
    }
    Transition { state, events }
}

/// Quarantine guard: refuse control-plane re-enable while quarantined.
pub fn can_accept_control_plane_enable(state: &HealthState, now_ms: u64) -> bool {
    !verdict(state, now_ms).quarantined
}

fn accept(
    state: &mut HealthState,
    signal: Signal,
    source: Source,
    observed_at_ms: u64,
    events: &mut Vec<Accepted>,
) {
    let Some(effect) = effect(signal.code) else {
        return;
    };
    let axis = effect.axis();
    let scope = match (axis, signal.code) {
        (Axis::Capacity, Overloaded) => Scope::Account,
        (Axis::Capacity, _) => signal.scope,
        _ => Scope::Account,
    };
    let key = (axis, scope.clone());
    let strike_based =
        signal.code == BanSuspected && signal.strike_threshold.is_some_and(|t| t >= 2);
    let evidence = Evidence {
        source,
        code: signal.code,
        observed_at_ms,
    };
    if matches!(
        signal.code,
        InferenceSucceeded | CredentialValidated | CredentialReplaced
    ) {
        state.auth_403_strikes.clear();
    }
    // Consecutive non-edge 403 strike tracking (Claude + Gemini): 1..threshold-1 hits
    // do not quarantine or clobber a valid credential; reaching threshold within the
    // sliding window escalates to B-class `Reauth` (`NeedsUserAction`, quarantined=true).
    if signal.code == AuthRejected
        && let Some(threshold) = signal.strike_threshold.filter(|&t| t >= 2)
    {
        let window_ms = signal
            .strike_window_ms
            .unwrap_or(CONSECUTIVE_403_STRIKE_WINDOW_MS)
            .max(1);
        let min_ts = observed_at_ms.saturating_sub(window_ms);
        state.auth_403_strikes.retain(|&ts| ts >= min_ts);
        state.auth_403_strikes.push(observed_at_ms);
        if state.auth_403_strikes.len() < threshold as usize {
            return;
        }
        let reauth_evidence = Evidence {
            source,
            code: Reauth,
            observed_at_ms,
        };
        let reauth_effect = Effect::Action(UserAction::Reauth);
        if state
            .entries
            .get(&key)
            .is_some_and(|entry| !can_replace(entry, reauth_evidence, reauth_effect, false))
        {
            return;
        }
        let cleaned_message = sanitize_message(signal.message);
        let until_ms = observed_at_ms.saturating_add(RETRY_MS).min(MAX_WIRE_MS);
        let strikes = state.auth_403_strikes.clone();
        let entry = state.entries.entry(key).or_insert_with(|| Entry {
            current: reauth_evidence,
            until_ms,
            confirm_deadline_ms: 0,
            history: Vec::with_capacity(HISTORY),
            http_status: None,
            message: None,
            action_url: None,
            strike_timestamps_ms: Vec::new(),
            strike_threshold: 0,
            strike_window_ms: 0,
        });
        entry.current = reauth_evidence;
        entry.until_ms = until_ms;
        entry.confirm_deadline_ms = 0;
        entry.http_status = signal.http_status;
        entry.message = cleaned_message;
        entry.action_url = signal.action_url;
        entry.strike_timestamps_ms = strikes;
        entry.strike_threshold = threshold;
        entry.strike_window_ms = window_ms;
        push_history(&mut entry.history, reauth_evidence);
        events.push(Accepted {
            axis,
            scope,
            evidence: reauth_evidence,
        });
        return;
    }
    // An in-flight success may clear a passive latch, never an explicit rejection.
    if state.channel == Channel::GeminiNative
        && matches!(signal.code, InferenceSucceeded | CredentialValidated)
        && state.entries.get(&key).is_some_and(|entry| {
            entry.current.code == Reauth && entry.current.source == Source::Inference
        })
    {
        return;
    }
    if state
        .entries
        .get(&key)
        .is_some_and(|entry| !can_replace(entry, evidence, effect, strike_based))
    {
        return;
    }

    let cleaned_message = sanitize_message(signal.message);
    if source == Source::ModelTest
        && let (Some(model), Some(http_status)) = (signal.model, signal.http_status)
    {
        state.last_test = Some(GeminiModelTest {
            model,
            http_status,
            observed_at_ms,
            reason: cleaned_message.clone(),
            action_url: signal.action_url.clone(),
        });
    }

    if signal.code == CredentialReplaced {
        state
            .entries
            .retain(|(k_axis, _), _| *k_axis != Axis::Capacity);
        let until_ms = observed_at_ms.saturating_add(RETRY_MS).min(MAX_WIRE_MS);
        state.entries.insert(
            key,
            Entry {
                current: evidence,
                until_ms,
                confirm_deadline_ms: 0,
                history: vec![evidence],
                http_status: signal.http_status,
                message: cleaned_message,
                action_url: signal.action_url,
                strike_timestamps_ms: Vec::new(),
                strike_threshold: 0,
                strike_window_ms: 0,
            },
        );
        events.push(Accepted {
            axis,
            scope,
            evidence,
        });
        return;
    }

    if signal.code == BanSuspected {
        if let Some(threshold) = signal.strike_threshold.filter(|&t| t >= 2) {
            let window_ms = signal.strike_window_ms.unwrap_or(10_800_000).max(1);
            let min_ts = observed_at_ms.saturating_sub(window_ms);
            let mut timestamps: Vec<u64> = state
                .entries
                .get(&key)
                .filter(|held| held.current.code == BanSuspected && held.strike_threshold >= 2)
                .map(|held| {
                    held.strike_timestamps_ms
                        .iter()
                        .copied()
                        .filter(|&ts| ts >= min_ts)
                        .collect()
                })
                .unwrap_or_default();
            timestamps.push(observed_at_ms);

            if timestamps.len() >= threshold as usize {
                let ban_evidence = Evidence {
                    source,
                    code: AccountBanned,
                    observed_at_ms,
                };
                let until_ms = observed_at_ms.saturating_add(RETRY_MS).min(MAX_WIRE_MS);
                let entry = state.entries.entry(key).or_insert_with(|| Entry {
                    current: ban_evidence,
                    until_ms,
                    confirm_deadline_ms: 0,
                    history: Vec::with_capacity(HISTORY),
                    http_status: None,
                    message: None,
                    action_url: None,
                    strike_timestamps_ms: Vec::new(),
                    strike_threshold: 0,
                    strike_window_ms: 0,
                });
                entry.current = ban_evidence;
                entry.until_ms = until_ms;
                entry.confirm_deadline_ms = 0;
                entry.http_status = signal.http_status;
                entry.message = cleaned_message;
                entry.action_url = signal.action_url;
                entry.strike_timestamps_ms = timestamps;
                entry.strike_threshold = threshold;
                entry.strike_window_ms = window_ms;
                push_history(&mut entry.history, ban_evidence);
                events.push(Accepted {
                    axis,
                    scope,
                    evidence: ban_evidence,
                });
                return;
            }

            let until_ms = signal
                .until_ms
                .unwrap_or_else(|| observed_at_ms.saturating_add(BAN_SUSPECT_QUARANTINE_MS))
                .min(MAX_WIRE_MS);
            let confirm_deadline_ms = observed_at_ms.saturating_add(window_ms).min(MAX_WIRE_MS);
            let entry = state.entries.entry(key).or_insert_with(|| Entry {
                current: evidence,
                until_ms,
                confirm_deadline_ms,
                history: Vec::with_capacity(HISTORY),
                http_status: None,
                message: None,
                action_url: None,
                strike_timestamps_ms: Vec::new(),
                strike_threshold: 0,
                strike_window_ms: 0,
            });
            entry.current = evidence;
            entry.until_ms = until_ms;
            entry.confirm_deadline_ms = confirm_deadline_ms;
            entry.http_status = signal.http_status;
            entry.message = cleaned_message;
            entry.action_url = signal.action_url;
            entry.strike_timestamps_ms = timestamps;
            entry.strike_threshold = threshold;
            entry.strike_window_ms = window_ms;
            push_history(&mut entry.history, evidence);
            events.push(Accepted {
                axis,
                scope,
                evidence,
            });
            return;
        }

        let upgrade_to_ban = state.entries.get(&key).is_some_and(|held| {
            held.current.code == BanSuspected
                && held.strike_threshold < 2
                && held.until_ms <= observed_at_ms
                && observed_at_ms <= held.confirm_deadline_ms
        });
        if upgrade_to_ban {
            let ban_evidence = Evidence {
                source,
                code: AccountBanned,
                observed_at_ms,
            };
            let until_ms = observed_at_ms.saturating_add(RETRY_MS).min(MAX_WIRE_MS);
            let entry = state.entries.entry(key).or_insert_with(|| Entry {
                current: ban_evidence,
                until_ms,
                confirm_deadline_ms: 0,
                history: Vec::with_capacity(HISTORY),
                http_status: None,
                message: None,
                action_url: None,
                strike_timestamps_ms: Vec::new(),
                strike_threshold: 0,
                strike_window_ms: 0,
            });
            entry.current = ban_evidence;
            entry.until_ms = until_ms;
            entry.confirm_deadline_ms = 0;
            entry.http_status = signal.http_status;
            entry.message = cleaned_message;
            entry.action_url = signal.action_url;
            entry.strike_timestamps_ms.clear();
            entry.strike_threshold = 0;
            entry.strike_window_ms = 0;
            push_history(&mut entry.history, ban_evidence);
            events.push(Accepted {
                axis,
                scope,
                evidence: ban_evidence,
            });
            return;
        }
    }

    let (mut until_ms, confirm_deadline_ms) = if signal.code == BanSuspected {
        let until_ms = signal
            .until_ms
            .unwrap_or_else(|| observed_at_ms.saturating_add(BAN_SUSPECT_QUARANTINE_MS))
            .min(MAX_WIRE_MS);
        let confirm_deadline_ms = until_ms
            .saturating_add(BAN_SUSPECT_CONFIRM_WINDOW_MS)
            .min(MAX_WIRE_MS);
        (until_ms, confirm_deadline_ms)
    } else {
        (
            signal
                .until_ms
                .unwrap_or_else(|| observed_at_ms.saturating_add(RETRY_MS))
                .min(MAX_WIRE_MS),
            0,
        )
    };
    // A newer report never shortens a capacity window already held for the same scope: a late or already-expired
    // report must not release a slot that an earlier report says is still limited. (A window that already ended
    // stays ended either way, because the verdict skips expired windows.)
    if source != Source::ModelTest && matches!(effect, Effect::Capacity) {
        if let Some(held) = state.entries.get(&key) {
            if matches!(self::effect(held.current.code), Some(Effect::Capacity)) {
                until_ms = until_ms.max(held.until_ms);
            }
        }
    }
    let entry = state.entries.entry(key).or_insert_with(|| Entry {
        current: evidence,
        until_ms,
        confirm_deadline_ms,
        history: Vec::with_capacity(HISTORY),
        http_status: None,
        message: None,
        action_url: None,
        strike_timestamps_ms: Vec::new(),
        strike_threshold: 0,
        strike_window_ms: 0,
    });
    entry.current = evidence;
    entry.until_ms = until_ms;
    entry.confirm_deadline_ms = confirm_deadline_ms;
    entry.http_status = signal.http_status;
    entry.message = cleaned_message;
    entry.action_url = signal.action_url;
    entry.strike_timestamps_ms.clear();
    entry.strike_threshold = 0;
    entry.strike_window_ms = 0;
    if axis == Axis::Credential
        || matches!(
            signal.code,
            InferenceSucceeded | CredentialValidated | CredentialReplaced
        )
    {
        state.auth_403_strikes.clear();
    }
    push_history(&mut entry.history, evidence);
    events.push(Accepted {
        axis,
        scope,
        evidence,
    });
}

pub fn is_long_lived_entry(
    code: ReasonCode,
    observed_at_ms: u64,
    until_ms: u64,
    now_ms: u64,
) -> bool {
    match code {
        AccountBanned | CredentialRevoked | BanSuspected | Reauth | VerifyAccount
        | LocationUnsupported | ClientUnsupported | AccountIneligible => true,
        RateLimited | QuotaExhausted | Overloaded => {
            until_ms > now_ms
                && until_ms.saturating_sub(observed_at_ms) > LONG_LIVED_CAPACITY_THRESHOLD_MS
        }
        _ => false,
    }
}

pub fn export_long_lived_slots(state: &HealthState, now_ms: u64) -> Vec<PersistedHealthSlot> {
    state
        .entries
        .iter()
        .filter(|(_, entry)| {
            if state.channel == Channel::GeminiHost {
                return matches!(
                    entry.current.code,
                    AccountBanned
                        | CredentialRevoked
                        | VerifyAccount
                        | Reauth
                        | LocationUnsupported
                        | ClientUnsupported
                        | AccountIneligible
                ) || (entry.current.source == Source::ModelTest
                    && matches!(
                        entry.current.code,
                        CredentialValidated | RateLimited | Overloaded
                    ));
            }
            is_long_lived_entry(
                entry.current.code,
                entry.current.observed_at_ms,
                entry.until_ms,
                now_ms,
            )
        })
        .map(|((axis, scope), entry)| PersistedHealthSlot {
            last_test: state.last_test.clone(),
            http_status: entry.http_status,
            message: entry.message.clone(),
            action_url: entry.action_url.clone(),
            channel: state.channel,
            axis: *axis,
            scope: scope.clone(),
            code: entry.current.code,
            source: entry.current.source,
            observed_at_ms: entry.current.observed_at_ms,
            until_ms: entry.until_ms,
            confirm_deadline_ms: entry.confirm_deadline_ms,
            history: entry.history.clone(),
        })
        .collect()
}

pub fn hydrate_from_persisted(
    channel: Channel,
    slots: &[PersistedHealthSlot],
    now_ms: u64,
) -> HealthState {
    let mut state = HealthState::new(channel);
    if now_ms > MAX_WIRE_MS {
        return state;
    }
    for slot in slots {
        if slot.channel != channel || slot.observed_at_ms > MAX_WIRE_MS {
            continue;
        }
        let Some(eff) = effect(slot.code) else {
            continue;
        };
        if eff.axis() != slot.axis {
            continue;
        }
        if channel == Channel::GeminiHost {
            let is_ab_credential = matches!(
                slot.code,
                AccountBanned
                    | CredentialRevoked
                    | VerifyAccount
                    | Reauth
                    | LocationUnsupported
                    | ClientUnsupported
                    | AccountIneligible
            );
            if slot.source != Source::ModelTest
                && !(slot.source == Source::Inference && is_ab_credential)
                && !(slot.source == Source::Refresh
                    && slot.code == Reauth
                    && matches!(
                        slot.message.as_deref(),
                        Some("invalid_grant" | "host_reauth_required")
                    ))
            {
                continue;
            }
            if let Some(test) = &slot.last_test
                && state
                    .last_test
                    .as_ref()
                    .is_none_or(|prev| prev.observed_at_ms < test.observed_at_ms)
            {
                state.last_test = Some(test.clone());
            }
        } else if !is_long_lived_entry(slot.code, slot.observed_at_ms, slot.until_ms, now_ms) {
            continue;
        }
        let scope = match (slot.axis, slot.code) {
            (Axis::Capacity, Overloaded) => Scope::Account,
            (Axis::Capacity, _) => slot.scope.clone(),
            _ => Scope::Account,
        };
        let evidence = Evidence {
            source: slot.source,
            code: slot.code,
            observed_at_ms: slot.observed_at_ms,
        };
        let mut history = if slot.history.is_empty() {
            vec![evidence]
        } else {
            let start = slot.history.len().saturating_sub(HISTORY);
            slot.history[start..].to_vec()
        };
        if history.last().copied() != Some(evidence) {
            if history.len() == HISTORY {
                history.remove(0);
            }
            history.push(evidence);
        }
        let until_ms = slot.until_ms.min(MAX_WIRE_MS);
        let confirm_deadline_ms = if slot.code == BanSuspected {
            slot.confirm_deadline_ms
                .max(until_ms.saturating_add(BAN_SUSPECT_CONFIRM_WINDOW_MS))
                .min(MAX_WIRE_MS)
        } else {
            0
        };
        let key = (slot.axis, scope);
        let replace = state
            .entries
            .get(&key)
            .is_none_or(|prev| can_replace(prev, evidence, eff, false));
        if replace {
            state.entries.insert(
                key,
                Entry {
                    current: evidence,
                    until_ms,
                    confirm_deadline_ms,
                    history,
                    http_status: slot.http_status,
                    message: slot.message.clone(),
                    action_url: slot.action_url.clone(),
                    strike_timestamps_ms: Vec::new(),
                    strike_threshold: 0,
                    strike_window_ms: 0,
                },
            );
        }
    }
    if channel == Channel::GeminiHost {
        reconcile_gemini_limit(&mut state);
    }
    state
}

pub fn verdict(state: &HealthState, now_ms: u64) -> Verdict {
    let mut credential = CredentialState::Unknown;
    let mut capacity = Vec::new();
    let mut path = PathState::Ok;
    let mut findings = Vec::new();
    for ((axis, scope), entry) in &state.entries {
        let code = entry.current.code;
        let Some(effect) = effect(code) else { continue };
        let until_ms = entry.until_ms;
        let (severity, recovery) = match effect {
            Effect::Clear(Axis::Credential) => {
                credential = CredentialState::Valid;
                continue;
            }
            Effect::Clear(_) => continue,
            Effect::Action(action) => {
                credential = CredentialState::NeedsUserAction { action };
                (Severity::ActionRequired, Recovery::UserAction { action })
            }
            Effect::AuthProbe => (
                Severity::Temporary,
                Recovery::Probe {
                    next_probe_at_ms: until_ms,
                },
            ),
            Effect::SuspectedBan => {
                credential = CredentialState::SuspectedBan {
                    until_ms,
                    confirm_deadline_ms: entry.confirm_deadline_ms,
                };
                (
                    Severity::Temporary,
                    Recovery::Probe {
                        next_probe_at_ms: until_ms,
                    },
                )
            }
            Effect::Revoked => {
                credential = CredentialState::Revoked;
                (
                    Severity::ActionRequired,
                    Recovery::UserAction {
                        action: UserAction::NewCredential,
                    },
                )
            }
            Effect::Banned => {
                credential = CredentialState::Banned;
                (Severity::Terminal, Recovery::Manual)
            }
            Effect::Capacity if until_ms <= now_ms && entry.current.source != Source::ModelTest => {
                continue;
            }
            Effect::Capacity => {
                capacity.push(match code {
                    RateLimited => CapacityState::RateLimited {
                        scope: scope.clone(),
                        until_ms,
                    },
                    QuotaExhausted => CapacityState::QuotaExhausted {
                        scope: scope.clone(),
                        until_ms,
                    },
                    _ => CapacityState::Overloaded { until_ms },
                });
                (
                    Severity::Temporary,
                    if entry.current.source == Source::ModelTest {
                        Recovery::Probe {
                            next_probe_at_ms: until_ms,
                        }
                    } else {
                        Recovery::Auto { until_ms }
                    },
                )
            }
            Effect::Path(fault) => {
                path = PathState::Fault { fault };
                (
                    Severity::Temporary,
                    Recovery::Probe {
                        next_probe_at_ms: until_ms,
                    },
                )
            }
        };
        findings.push(Finding {
            axis: *axis,
            code,
            severity,
            scope: scope.clone(),
            since: entry.current.observed_at_ms,
            recovery,
            evidence: entry.history.clone(),
            http_status: entry.http_status,
            message: entry.message.clone(),
            action_url: entry.action_url.clone(),
            strikes: strike_progress(entry),
        });
    }
    let operator_pause = state
        .operator_pause
        .filter(|pause| pause.since <= now_ms && now_ms < pause.until_ms);
    if let Some(pause) = operator_pause {
        findings.push(Finding {
            axis: Axis::Operator,
            code: OperatorPaused,
            severity: Severity::Temporary,
            scope: Scope::Account,
            since: pause.since,
            recovery: Recovery::Auto {
                until_ms: pause.until_ms,
            },
            evidence: vec![],
            http_status: None,
            message: None,
            action_url: None,
            strikes: None,
        });
    }
    let initializing =
        state.channel == Channel::GeminiHost && credential == CredentialState::Unknown;
    let schedulability = if initializing
        || findings
            .iter()
            .any(|finding| finding.scope == Scope::Account)
    {
        Schedulability::Blocked
    } else if findings.is_empty() {
        Schedulability::Eligible
    } else {
        Schedulability::Restricted {
            scopes: findings
                .iter()
                .map(|finding| finding.scope.clone())
                .collect(),
        }
    };
    if capacity.is_empty() {
        capacity.push(CapacityState::Ok);
    }
    let quarantined = matches!(
        credential,
        CredentialState::SuspectedBan { .. }
            | CredentialState::NeedsUserAction { .. }
            | CredentialState::Revoked
            | CredentialState::Banned
    );
    let gemini = (state.channel == Channel::GeminiHost).then(|| {
        let cred_finding = findings
            .iter()
            .find(|f| f.scope == Scope::Account && f.axis == Axis::Credential);
        let account = findings
            .iter()
            .find(|f| f.scope == Scope::Account && f.axis == Axis::Capacity);
        let path = findings.iter().find(|f| f.axis == Axis::Path);
        let initial_limit = findings
            .iter()
            .filter(|f| initializing && f.axis == Axis::Capacity && f.scope != Scope::Account)
            .max_by_key(|f| f.since);
        let (status, reason) = if quarantined {
            match credential {
                CredentialState::Banned => ("account_banned", Some("account_banned".to_owned())),
                CredentialState::SuspectedBan { .. } => {
                    ("ban_suspected", Some("ban_suspected".to_owned()))
                }
                CredentialState::Revoked => ("reauth_required", Some("oauth_revoked".to_owned())),
                CredentialState::NeedsUserAction { action } => match action {
                    UserAction::Reauth | UserAction::NewCredential => {
                        ("reauth_required", Some("reauth_required".to_owned()))
                    }
                    UserAction::VerifyAccount => (
                        "verification_required",
                        Some("verification_required".to_owned()),
                    ),
                    UserAction::ChangeLocation => (
                        "location_unsupported",
                        Some("location_unsupported".to_owned()),
                    ),
                    UserAction::ChangeClient => {
                        ("client_unsupported", Some("client_unsupported".to_owned()))
                    }
                    UserAction::CheckEligibility => {
                        ("account_ineligible", Some("account_ineligible".to_owned()))
                    }
                },
                _ => ("reauth_required", Some("reauth_required".to_owned())),
            }
        } else if let Some(fault) = account.or(initial_limit) {
            ("restricted", fault.message.clone())
        } else if initializing && path.is_some_and(|p| p.code == ProxyEgress) {
            ("initializing", None)
        } else if initializing {
            ("initializing", Some("model_test_pending".to_owned()))
        } else {
            ("available", None)
        };
        let probe_at = |f: &Finding| match f.recovery {
            Recovery::Probe { next_probe_at_ms } => Some(next_probe_at_ms),
            _ => None,
        };
        // A group cannot be retested until both the account and the path permit it.
        // Quarantined A/B accounts (Banned/Revoked/NeedsUserAction) must not loop probes.
        let next_probe_at_ms = if let CredentialState::SuspectedBan { until_ms, .. } = credential {
            Some(until_ms)
        } else if matches!(
            credential,
            CredentialState::Banned
                | CredentialState::Revoked
                | CredentialState::NeedsUserAction { .. }
        ) {
            None
        } else {
            account
                .into_iter()
                .chain(path)
                .filter_map(probe_at)
                .max()
                .or_else(|| findings.iter().filter_map(probe_at).min())
        };
        GeminiHealth {
            last_test: state.last_test.clone(),
            status,
            initial_group_limit: account.is_none() && path.is_none() && initial_limit.is_some(),
            reason,
            next_probe_at_ms,
            action_url: cred_finding
                .or(account)
                .or(initial_limit)
                .and_then(|f| f.action_url.clone()),
            runtime_fault: path.map(|f| {
                f.message
                    .clone()
                    .unwrap_or_else(|| "transport_error".into())
            }),
            groups: findings
                .iter()
                .filter(|f| f.scope != Scope::Account)
                .cloned()
                .collect(),
        }
    });
    Verdict {
        gemini,
        credential,
        quarantined,
        capacity,
        path,
        operator_pause,
        schedulability,
        findings,
    }
}

#[cfg(test)]
mod tests;
