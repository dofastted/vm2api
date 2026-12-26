use crate::config::FsmConfig;
use compact_str::CompactString;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

/// Retry pace of a process's only exit while it is failing. Refusing traffic there cannot
/// move it elsewhere, it only stretches the outage, so one attempt per interval reaches the
/// upstream and the rest fail closed. TLS verify failures are not retried.
const SOLE_EXIT_RETRY_MS: u64 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Timeout,
    Transport,
    AuthFailed,
    TlsVerifyFailed,
    Protocol,
    UpstreamRejected,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::AuthFailed => "auth_failed",
            Self::TlsVerifyFailed => "tls_verify_failed",
            Self::Protocol => "protocol",
            Self::UpstreamRejected => "upstream_rejected",
        }
    }

    pub fn is_immediate_quarantine(self) -> bool {
        matches!(self, Self::AuthFailed | Self::TlsVerifyFailed)
    }
    /// Network-class quarantines (the exit was unreachable) get a timed `HALF_OPEN` trial;
    /// auth and TLS-verify quarantines need an operator.
    pub fn quarantine_rechecks(self) -> bool {
        !self.is_immediate_quarantine()
    }
    pub fn is_never_fleet_suppressed(self) -> bool {
        matches!(self, Self::TlsVerifyFailed)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ExitHealthState {
    Unknown,
    Healthy,
    Degraded,
    Cooldown { reason: FailureKind, until_ms: u64 },
    HalfOpen,
    Quarantined { reason: FailureKind },
    ManuallyDisabled,
}

impl ExitHealthState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "UNKNOWN",
            Self::Healthy => "HEALTHY",
            Self::Degraded => "DEGRADED",
            Self::Cooldown { .. } => "COOLDOWN",
            Self::HalfOpen => "HALF_OPEN",
            Self::Quarantined { .. } => "QUARANTINED",
            Self::ManuallyDisabled => "MANUALLY_DISABLED",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExitFsmSnapshot {
    pub health: ExitHealthState,
    pub policy_blocked: bool,
    pub half_open_probe_in_flight: bool,
    pub consecutive_failures: u32,
    pub cooldown_step: u32,
    pub last_ok_at_ms: Option<u64>,
    pub last_error: Option<String>,
    pub boot_at_ms: u64,
    pub changed_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransitionOutcome {
    pub prev: ExitHealthState,
    pub next: ExitHealthState,
    pub quarantine_suppressed: bool,
    pub was_active: bool,
    pub is_active: bool,
}

/// Ticket returned when a caller passes `check_admissible` or starts a probe.
/// If `acquired_half_open` is true, the caller owns the single-flight `HALF_OPEN`
/// slot and must either call `record_success`/`record_failure` or `release_half_open_ticket`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmissionPermit {
    pub acquired_half_open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeEligibility {
    Proceed { acquired_half_open: bool },
    Skip(&'static str),
}

struct FsmInner {
    state: ExitHealthState,
    policy_blocked: bool,
    half_open_probe_in_flight: bool,
    consecutive_failures: u32,
    cooldown_step: u32,
    last_ok_at_ms: Option<u64>,
    last_error: Option<String>,
    boot_at_ms: u64,
    changed_at_ms: u64,
    cfg: FsmConfig,
    /// The routing snapshot holds no other exit.
    sole_exit: bool,
    /// Bumped by every success and counted failure; see `record_failure_from`.
    round: u64,
    /// Sole exit only: consecutive rounds of boot-grace timeouts. They never touch `state` or
    /// `consecutive_failures`; from `cooldown_threshold` on they only pace attempts.
    boot_timeout_rounds: u32,
    boot_retry_at_ms: u64,
}

impl FsmInner {
    fn is_active(&self) -> bool {
        !self.policy_blocked && !matches!(self.state, ExitHealthState::ManuallyDisabled)
    }

    fn pacing_boot_timeouts(&self) -> bool {
        self.sole_exit && self.boot_timeout_rounds >= self.cfg.cooldown_threshold.max(1)
    }

    /// `None` unless boot-grace timeouts are pacing a sole exit whose state still admits
    /// traffic; otherwise whether the caller got the next retry slot.
    fn claim_boot_retry(&mut self, now_ms: u64) -> Option<bool> {
        let admitting = matches!(
            self.state,
            ExitHealthState::Unknown | ExitHealthState::Healthy | ExitHealthState::Degraded
        );
        if !admitting || !self.pacing_boot_timeouts() {
            return None;
        }
        if now_ms < self.boot_retry_at_ms {
            return Some(false);
        }
        self.boot_retry_at_ms = now_ms.saturating_add(SOLE_EXIT_RETRY_MS);
        Some(true)
    }

    /// `None` unless this is a sole exit in a penalised state. Otherwise whether the caller
    /// got the next retry slot: the state becomes `COOLDOWN` with `until_ms` one interval
    /// ahead, so an attempt that hangs never holds back the one after it.
    fn claim_sole_retry(&mut self, now_ms: u64) -> Option<bool> {
        if !self.sole_exit {
            return None;
        }
        let reason = match self.state {
            ExitHealthState::Cooldown { reason, until_ms } => {
                // A longer wait is left over from when there were more exits.
                if now_ms < until_ms && until_ms - now_ms <= SOLE_EXIT_RETRY_MS {
                    return Some(false);
                }
                reason
            }
            ExitHealthState::Quarantined { reason } if reason != FailureKind::TlsVerifyFailed => {
                self.changed_at_ms = now_ms;
                reason
            }
            ExitHealthState::HalfOpen => FailureKind::Transport,
            _ => return None,
        };
        self.state = ExitHealthState::Cooldown {
            reason,
            until_ms: now_ms.saturating_add(SOLE_EXIT_RETRY_MS),
        };
        self.half_open_probe_in_flight = false;
        Some(true)
    }

    /// A network-class `QUARANTINED` exit that has waited `quarantine_recheck_ms` moves to
    /// `HALF_OPEN` and the caller takes the single-flight trial ticket. Without this, an exit
    /// quarantined during an upstream outage stays dead after the upstream comes back:
    /// traffic is refused before it reaches the exit, the active prober skips it, and only a
    /// manual probe or manual enable could clear it.
    fn try_start_quarantine_trial(&mut self, now_ms: u64) -> bool {
        let ExitHealthState::Quarantined { reason } = self.state else {
            return false;
        };
        let wait = self.cfg.quarantine_recheck_ms;
        if wait == 0
            || !reason.quarantine_rechecks()
            || now_ms.saturating_sub(self.changed_at_ms) < wait
        {
            return false;
        }
        self.state = ExitHealthState::HalfOpen;
        self.half_open_probe_in_flight = true;
        self.changed_at_ms = now_ms;
        true
    }
}

/// Per-exit thread-safe health FSM.
pub struct ExitFsm {
    inner: Mutex<FsmInner>,
}

impl ExitFsm {
    pub fn new(
        boot_at_ms: u64,
        cfg: FsmConfig,
        policy_blocked: bool,
        manually_disabled: bool,
    ) -> Self {
        let state = if manually_disabled {
            ExitHealthState::ManuallyDisabled
        } else {
            ExitHealthState::Unknown
        };
        Self {
            inner: Mutex::new(FsmInner {
                state,
                policy_blocked,
                half_open_probe_in_flight: false,
                consecutive_failures: 0,
                cooldown_step: 0,
                last_ok_at_ms: None,
                last_error: None,
                boot_at_ms,
                changed_at_ms: boot_at_ms,
                cfg,
                sole_exit: false,
                round: 0,
                boot_timeout_rounds: 0,
                boot_retry_at_ms: 0,
            }),
        }
    }

    pub fn update_config(&self, cfg: FsmConfig) {
        self.inner.lock().cfg = cfg;
    }

    pub(crate) fn set_sole_exit(&self, sole: bool) {
        self.inner.lock().sole_exit = sole;
    }

    pub(crate) fn is_sole_exit(&self) -> bool {
        self.inner.lock().sole_exit
    }

    /// Read before admission and handed back to `record_failure_from`.
    pub(crate) fn round(&self) -> u64 {
        self.inner.lock().round
    }

    /// Returns `(was_active, is_active)` so callers can maintain O(1) active exit counters.
    pub fn set_policy_blocked(&self, blocked: bool) -> (bool, bool) {
        let mut inner = self.inner.lock();
        let was_active = inner.is_active();
        inner.policy_blocked = blocked;
        (was_active, inner.is_active())
    }

    pub fn is_policy_blocked(&self) -> bool {
        self.inner.lock().policy_blocked
    }

    pub fn is_manually_disabled(&self) -> bool {
        matches!(self.inner.lock().state, ExitHealthState::ManuallyDisabled)
    }

    pub fn is_active(&self) -> bool {
        self.inner.lock().is_active()
    }

    pub fn last_ok_at_ms(&self) -> Option<u64> {
        self.inner.lock().last_ok_at_ms
    }

    pub fn snapshot(&self) -> ExitFsmSnapshot {
        let inner = self.inner.lock();
        ExitFsmSnapshot {
            health: inner.state,
            policy_blocked: inner.policy_blocked,
            half_open_probe_in_flight: inner.half_open_probe_in_flight,
            consecutive_failures: inner.consecutive_failures,
            cooldown_step: inner.cooldown_step,
            last_ok_at_ms: inner.last_ok_at_ms,
            last_error: inner.last_error.clone(),
            boot_at_ms: inner.boot_at_ms,
            changed_at_ms: inner.changed_at_ms,
        }
    }

    /// Release a previously acquired single-flight `HALF_OPEN` trial ticket if the
    /// caller exits early (cancellation, capacity rejection, ambiguous domain, etc.)
    /// without reporting success or failure.
    pub fn release_half_open_ticket(&self) {
        let mut inner = self.inner.lock();
        inner.half_open_probe_in_flight = false;
        // A sole exit's ticket is its retry slot: nothing reached the upstream, hand it back.
        if inner.sole_exit {
            inner.boot_retry_at_ms = 0;
            if let ExitHealthState::Cooldown { reason, .. } = inner.state {
                inner.state = ExitHealthState::Cooldown {
                    reason,
                    until_ms: 0,
                };
            }
        }
    }

    /// Check whether this exit may accept new traffic at `now_ms`.
    /// Expired `COOLDOWN` automatically advances to `HALF_OPEN` with single-flight gating:
    /// only **one** trial request/probe proceeds while others receive `Err("half_open_busy")`.
    /// A network-class `QUARANTINED` exit does the same once `quarantine_recheck_ms` has passed.
    /// A sole exit instead lets one attempt through per `SOLE_EXIT_RETRY_MS`.
    pub fn check_admissible(&self, now_ms: u64) -> Result<AdmissionPermit, &'static str> {
        let mut inner = self.inner.lock();
        if inner.policy_blocked {
            return Err("policy_blocked");
        }
        if let Some(claimed) = inner.claim_sole_retry(now_ms) {
            return if claimed {
                Ok(AdmissionPermit {
                    acquired_half_open: true,
                })
            } else {
                Err("cooldown")
            };
        }
        if let Some(claimed) = inner.claim_boot_retry(now_ms) {
            return if claimed {
                Ok(AdmissionPermit {
                    acquired_half_open: true,
                })
            } else {
                Err("cooldown")
            };
        }
        match inner.state {
            ExitHealthState::ManuallyDisabled => Err("manually_disabled"),
            ExitHealthState::Quarantined { .. } => {
                if inner.try_start_quarantine_trial(now_ms) {
                    Ok(AdmissionPermit {
                        acquired_half_open: true,
                    })
                } else {
                    Err("quarantined")
                }
            }
            ExitHealthState::Cooldown { until_ms, .. } => {
                if now_ms < until_ms {
                    Err("cooldown")
                } else {
                    inner.state = ExitHealthState::HalfOpen;
                    inner.half_open_probe_in_flight = true;
                    inner.changed_at_ms = now_ms;
                    Ok(AdmissionPermit {
                        acquired_half_open: true,
                    })
                }
            }
            ExitHealthState::HalfOpen => {
                if inner.half_open_probe_in_flight {
                    Err("half_open_busy")
                } else {
                    inner.half_open_probe_in_flight = true;
                    Ok(AdmissionPermit {
                        acquired_half_open: true,
                    })
                }
            }
            ExitHealthState::Unknown | ExitHealthState::Healthy | ExitHealthState::Degraded => {
                Ok(AdmissionPermit {
                    acquired_half_open: false,
                })
            }
        }
    }

    /// Evaluate active probe eligibility with passive-freshness skipping and
    /// single-flight `HALF_OPEN` ticket acquisition.
    pub fn try_claim_active_probe(&self, now_ms: u64, interval_ms: u64) -> ProbeEligibility {
        let mut inner = self.inner.lock();
        if let Some(claimed) = inner.claim_sole_retry(now_ms) {
            return if claimed {
                ProbeEligibility::Proceed {
                    acquired_half_open: true,
                }
            } else {
                ProbeEligibility::Skip("cooldown")
            };
        }
        if let Some(claimed) = inner.claim_boot_retry(now_ms) {
            return if claimed {
                ProbeEligibility::Proceed {
                    acquired_half_open: true,
                }
            } else {
                ProbeEligibility::Skip("cooldown")
            };
        }
        match inner.state {
            ExitHealthState::ManuallyDisabled => {
                return ProbeEligibility::Skip("manually_disabled");
            }
            ExitHealthState::Quarantined { .. } => {
                if inner.try_start_quarantine_trial(now_ms) {
                    return ProbeEligibility::Proceed {
                        acquired_half_open: true,
                    };
                }
                return ProbeEligibility::Skip("quarantined");
            }
            ExitHealthState::Cooldown { until_ms, .. } => {
                if now_ms < until_ms {
                    return ProbeEligibility::Skip("cooldown");
                }
                inner.state = ExitHealthState::HalfOpen;
                inner.half_open_probe_in_flight = true;
                inner.changed_at_ms = now_ms;
                return ProbeEligibility::Proceed {
                    acquired_half_open: true,
                };
            }
            ExitHealthState::HalfOpen => {
                if inner.half_open_probe_in_flight {
                    return ProbeEligibility::Skip("half_open_busy");
                }
                inner.half_open_probe_in_flight = true;
                return ProbeEligibility::Proceed {
                    acquired_half_open: true,
                };
            }
            ExitHealthState::Healthy => {}
            ExitHealthState::Unknown | ExitHealthState::Degraded => {
                return ProbeEligibility::Proceed {
                    acquired_half_open: false,
                };
            }
        }
        if let Some(last_ok) = inner.last_ok_at_ms {
            if now_ms.saturating_sub(last_ok) < interval_ms {
                return ProbeEligibility::Skip("passive_fresh");
            }
        }
        ProbeEligibility::Proceed {
            acquired_half_open: false,
        }
    }

    /// Record a passive or active probe success.
    /// **Invariant**: `MANUALLY_DISABLED` is NEVER resurrected by automatic/passive success.
    /// `QUARANTINED` is only cleared here if `allow_quarantine_recovery` is explicitly true (manual probe);
    /// automatic recovery goes through the timed `HALF_OPEN` trial (`quarantine_recheck_ms`).
    /// A sole exit also clears a non-TLS quarantine, which only an earlier exit count can leave.
    pub fn record_success(
        &self,
        now_ms: u64,
        allow_quarantine_recovery: bool,
    ) -> TransitionOutcome {
        let mut inner = self.inner.lock();
        let prev = inner.state;
        let was_active = inner.is_active();
        inner.half_open_probe_in_flight = false;
        let sole_exit = inner.sole_exit;
        match prev {
            ExitHealthState::ManuallyDisabled => {
                // Invariant: automatic/passive/probe success must NEVER resurrect MANUALLY_DISABLED.
                return TransitionOutcome {
                    prev,
                    next: prev,
                    quarantine_suppressed: false,
                    was_active,
                    is_active: was_active,
                };
            }
            ExitHealthState::Quarantined { reason }
                if !allow_quarantine_recovery
                    && !(sole_exit && reason != FailureKind::TlsVerifyFailed) =>
            {
                return TransitionOutcome {
                    prev,
                    next: prev,
                    quarantine_suppressed: false,
                    was_active,
                    is_active: was_active,
                };
            }
            _ => {}
        }
        inner.round = inner.round.wrapping_add(1);
        inner.consecutive_failures = 0;
        inner.cooldown_step = 0;
        inner.boot_timeout_rounds = 0;
        inner.boot_retry_at_ms = 0;
        inner.last_ok_at_ms = Some(now_ms);
        inner.last_error = None;
        inner.state = ExitHealthState::Healthy;
        if prev != inner.state {
            inner.changed_at_ms = now_ms;
        }
        let is_active = inner.is_active();
        TransitionOutcome {
            prev,
            next: inner.state,
            quarantine_suppressed: false,
            was_active,
            is_active,
        }
    }

    /// Record a failure with optional fleet circuit breaker suppression.
    /// Note: `FailureKind::TlsVerifyFailed` (suspected MITM) is **never** downgraded
    /// to `COOLDOWN` even when `fleet_suspect == true`.
    pub fn record_failure(
        &self,
        now_ms: u64,
        kind: FailureKind,
        message: &str,
        fleet_suspect: bool,
    ) -> TransitionOutcome {
        self.record_failure_from(None, now_ms, kind, message, fleet_suspect)
    }

    /// `record_failure` for an attempt admitted at `round`. On a sole exit it counts only if
    /// nothing was recorded since: a batch of concurrent failures is one failure, and a late
    /// one cannot undo a recovery. TLS verify failures always count.
    pub(crate) fn record_failure_from(
        &self,
        round: Option<u64>,
        now_ms: u64,
        kind: FailureKind,
        message: &str,
        fleet_suspect: bool,
    ) -> TransitionOutcome {
        let mut inner = self.inner.lock();
        let prev = inner.state;
        let was_active = inner.is_active();
        inner.half_open_probe_in_flight = false;
        // A late failure from another in-flight request must not make a 407 or
        // TLS quarantine retryable. Preserve the original operator diagnostic.
        if matches!(prev, ExitHealthState::ManuallyDisabled)
            || matches!(prev, ExitHealthState::Quarantined { reason } if reason.is_immediate_quarantine())
        {
            return TransitionOutcome {
                prev,
                next: prev,
                quarantine_suppressed: false,
                was_active,
                is_active: was_active,
            };
        }

        let sole_retry = inner.sole_exit && kind != FailureKind::TlsVerifyFailed;
        if sole_retry && round.is_some_and(|r| r != inner.round) {
            return TransitionOutcome {
                prev,
                next: prev,
                quarantine_suppressed: false,
                was_active,
                is_active: was_active,
            };
        }

        inner.last_error = Some(message.to_owned());

        // `boot_grace_ms` strictly exempts Timeout failures only.
        let in_boot_grace = now_ms.saturating_sub(inner.boot_at_ms) < inner.cfg.boot_grace_ms;
        if kind == FailureKind::Timeout && in_boot_grace {
            if inner.sole_exit {
                inner.round = inner.round.wrapping_add(1);
                inner.boot_timeout_rounds = inner.boot_timeout_rounds.saturating_add(1);
                inner.boot_retry_at_ms = now_ms.saturating_add(SOLE_EXIT_RETRY_MS);
            }
            return TransitionOutcome {
                prev,
                next: prev,
                quarantine_suppressed: false,
                was_active,
                is_active: was_active,
            };
        }

        inner.round = inner.round.wrapping_add(1);
        inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);

        let mut quarantine_suppressed = false;
        let should_quarantine = !sole_retry
            && (kind.is_immediate_quarantine()
                || inner.consecutive_failures >= inner.cfg.quarantine_threshold.max(1));
        let next = if should_quarantine {
            if fleet_suspect && !kind.is_never_fleet_suppressed() {
                quarantine_suppressed = true;
                let until = now_ms.saturating_add(inner.next_cooldown_ms());
                ExitHealthState::Cooldown {
                    reason: kind,
                    until_ms: until,
                }
            } else {
                ExitHealthState::Quarantined { reason: kind }
            }
        } else if matches!(prev, ExitHealthState::HalfOpen)
            || inner.consecutive_failures >= inner.cfg.cooldown_threshold.max(1)
        {
            let wait = if sole_retry {
                SOLE_EXIT_RETRY_MS
            } else {
                inner.next_cooldown_ms()
            };
            ExitHealthState::Cooldown {
                reason: kind,
                until_ms: now_ms.saturating_add(wait),
            }
        } else if inner.consecutive_failures >= inner.cfg.degraded_threshold.max(1) {
            ExitHealthState::Degraded
        } else {
            prev
        };

        inner.state = next;
        if prev != next {
            inner.changed_at_ms = now_ms;
        }
        let is_active = inner.is_active();
        TransitionOutcome {
            prev,
            next,
            quarantine_suppressed,
            was_active,
            is_active,
        }
    }

    /// Operator manual disable: forces `MANUALLY_DISABLED` and clears `last_error = None`.
    pub fn manual_disable(&self, now_ms: u64) -> TransitionOutcome {
        let mut inner = self.inner.lock();
        let prev = inner.state;
        let was_active = inner.is_active();
        inner.state = ExitHealthState::ManuallyDisabled;
        inner.half_open_probe_in_flight = false;
        inner.last_error = None;
        inner.consecutive_failures = 0;
        inner.cooldown_step = 0;
        inner.boot_timeout_rounds = 0;
        if prev != inner.state {
            inner.changed_at_ms = now_ms;
        }
        let is_active = inner.is_active();
        TransitionOutcome {
            prev,
            next: inner.state,
            quarantine_suppressed: false,
            was_active,
            is_active,
        }
    }

    /// Operator manual enable: transitions out of `MANUALLY_DISABLED` / `QUARANTINED` / `COOLDOWN`
    /// back to `UNKNOWN` ready for fresh traffic/probes.
    pub fn manual_enable(&self, now_ms: u64) -> TransitionOutcome {
        let mut inner = self.inner.lock();
        let prev = inner.state;
        let was_active = inner.is_active();
        inner.state = ExitHealthState::Unknown;
        inner.half_open_probe_in_flight = false;
        inner.last_error = None;
        inner.consecutive_failures = 0;
        inner.cooldown_step = 0;
        inner.boot_timeout_rounds = 0;
        if prev != inner.state {
            inner.changed_at_ms = now_ms;
        }
        let is_active = inner.is_active();
        TransitionOutcome {
            prev,
            next: inner.state,
            quarantine_suppressed: false,
            was_active,
            is_active,
        }
    }
}

impl FsmInner {
    fn next_cooldown_ms(&mut self) -> u64 {
        let shift = self.cooldown_step.min(10);
        self.cooldown_step = self.cooldown_step.saturating_add(1);
        let base = self.cfg.cooldown_base_ms.max(1_000);
        let max = self.cfg.cooldown_max_ms.max(base);
        base.saturating_mul(1u64 << shift).min(max)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FleetStatus {
    pub host_egress_suspect: bool,
    pub failed_exits_in_window: usize,
    pub active_exits: usize,
    pub window_ms: u64,
    pub threshold_pct: u32,
}

struct FleetInner {
    events: VecDeque<(u64, CompactString)>,
    counts: HashMap<CompactString, usize>,
    suspect: bool,
    window_ms: u64,
    threshold_pct: u32,
    min_active: usize,
}

/// Sliding-window Fleet Circuit Breaker.
/// When ≥ `threshold_pct`% (default 25%) of active exits fail within `window_ms` (default 60s),
/// enters `HOST_EGRESS_SUSPECT` and freezes automatic `QUARANTINED` transitions to prevent
/// mass false-positive lockouts across 5,000+ accounts during host network blips.
pub struct FleetCircuitBreaker {
    inner: Mutex<FleetInner>,
}

impl FleetCircuitBreaker {
    pub fn new(cfg: &FsmConfig) -> Self {
        Self {
            inner: Mutex::new(FleetInner {
                events: VecDeque::new(),
                counts: HashMap::new(),
                suspect: false,
                window_ms: cfg.fleet_window_ms.max(1_000),
                threshold_pct: cfg.fleet_threshold_pct.clamp(1, 100),
                min_active: cfg.fleet_min_active.max(1),
            }),
        }
    }

    pub fn update_config(&self, cfg: &FsmConfig) {
        let mut inner = self.inner.lock();
        inner.window_ms = cfg.fleet_window_ms.max(1_000);
        inner.threshold_pct = cfg.fleet_threshold_pct.clamp(1, 100);
        inner.min_active = cfg.fleet_min_active.max(1);
    }

    /// Record an exit failure and return `(is_suspect, transitioned)`.
    pub fn record_failure(
        &self,
        exit_id: &str,
        now_ms: u64,
        active_exits: usize,
    ) -> (bool, Option<bool>) {
        let mut inner = self.inner.lock();
        inner.prune(now_ms);
        let key = CompactString::from(exit_id);
        inner.events.push_back((now_ms, key.clone()));
        *inner.counts.entry(key).or_insert(0) += 1;
        inner.evaluate(active_exits)
    }

    /// Re-evaluate sliding window without adding a failure. Returns `(is_suspect, transitioned)`.
    pub fn evaluate(&self, now_ms: u64, active_exits: usize) -> (bool, Option<bool>) {
        let mut inner = self.inner.lock();
        inner.prune(now_ms);
        inner.evaluate(active_exits)
    }

    pub fn status(&self, now_ms: u64, active_exits: usize) -> FleetStatus {
        let mut inner = self.inner.lock();
        inner.prune(now_ms);
        let _ = inner.evaluate(active_exits);
        FleetStatus {
            host_egress_suspect: inner.suspect,
            failed_exits_in_window: inner.counts.len(),
            active_exits,
            window_ms: inner.window_ms,
            threshold_pct: inner.threshold_pct,
        }
    }
}

impl FleetInner {
    fn prune(&mut self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(self.window_ms);
        while let Some((ts, _)) = self.events.front() {
            if *ts <= cutoff {
                if let Some((_, id)) = self.events.pop_front() {
                    if let Some(cnt) = self.counts.get_mut(&id) {
                        *cnt -= 1;
                        if *cnt == 0 {
                            self.counts.remove(&id);
                        }
                    }
                }
            } else {
                break;
            }
        }
    }

    fn evaluate(&mut self, active_exits: usize) -> (bool, Option<bool>) {
        let prev = self.suspect;
        let failed = self.counts.len();
        let next = if active_exits < self.min_active {
            false
        } else if prev {
            // Hysteresis: remain suspect until failed ratio drops strictly below half threshold.
            let clear_pct = (self.threshold_pct / 2).max(1) as usize;
            failed.saturating_mul(100) >= active_exits.saturating_mul(clear_pct)
        } else {
            failed.saturating_mul(100) >= active_exits.saturating_mul(self.threshold_pct as usize)
        };
        self.suspect = next;
        let transitioned = if next != prev { Some(next) } else { None };
        (next, transitioned)
    }
}
