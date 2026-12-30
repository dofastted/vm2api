//! Three-scale continuous-time prefill pressure tracker, sticky-preserving admission control,
//! post-recovery ramp envelope, O(1) tokenizer-free uncached input estimator, and online
//! survival Bayesian posterior updater for Codex slots.

use dashmap::DashMap;
use scheduler_proto::{CodexPrefillGuardConfig, CodexPrefillGuardMode, ErrorCode};

/// OpenAI prompt cache TTL used by the O(1) session prefix estimator (5 minutes).
const SESSION_CACHE_TTL_MS: u64 = 300_000;
/// Upper bound on cached `(session_id, node_key)` entries to prevent unbounded memory growth.
const MAX_SESSION_CACHE_ENTRIES: usize = 16_384;
/// Minimum clamped trust theta so no slot is ever permanently zeroed out (C0).
const MIN_TRUST_THETA: f64 = 0.04;
/// Maximum trust theta.
const MAX_TRUST_THETA: f64 = 1.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrefillRejectReason {
    /// New session rejected because normalized pressure is already in the drain band
    /// (`ell >= eta_drain`), preserving headroom for warm sticky sessions to drain.
    DrainNewSession,
    /// Projected pressure after admitting this request would exceed `eta_hard`.
    HardPressureLimit,
    /// Uncached input exceeds the post-recovery ramp single-request cap `u_{max,i}(t)`.
    RampSingleRequestCap,
    /// Active in-flight concurrency exceeds the post-recovery ramp concurrency cap.
    RampConcurrencyCap,
    /// E1 RCT treatment arm blocked a cold/cache-busted request above `rct_e1_uncached_cap_tokens`.
    RctE1UncachedCap,
}

/// Deterministic 2x2 factorial RCT arm assignment from bare `vm_id` (stripping `codex_vm:`):
/// returns `(e1_prefill_cap_treatment, e4b_recovery_ramp_treatment)`.
/// Stable FNV-1a bit assignment for 2x2 factorial RCT arms.
pub fn codex_rct_arm_bits(node_key_or_vm_id: &str) -> (bool, bool) {
    let vm_id = node_key_or_vm_id
        .strip_prefix("codex_vm:")
        .unwrap_or(node_key_or_vm_id);
    let mut h: u32 = 0x811c_9dc5;
    for &b in vm_id.as_bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    ((h & 1) == 0, ((h >> 1) & 1) == 0)
}

/// Fast, tokenizer-free text byte counter + 64-bit FNV-1a rolling hash over the leading 4 KiB
/// of text content in an OpenAI Responses / Chat Completions JSON body.
/// Skips binary/audio/data-URI payloads so audio probes never distort text prefill estimates.
pub fn extract_codex_text_bytes_and_prefix_hash(body: &serde_json::Value) -> (u64, u64) {
    const PREFIX_CAP_BYTES: usize = 4096;
    struct State {
        total_bytes: u64,
        hash: u64,
        hashed_bytes: usize,
    }
    impl State {
        fn push_str(&mut self, s: &str) {
            if s.is_empty() || s.starts_with("data:") {
                return;
            }
            let bytes = s.as_bytes();
            self.total_bytes = self.total_bytes.saturating_add(bytes.len() as u64);
            if self.hashed_bytes < PREFIX_CAP_BYTES {
                let take = (PREFIX_CAP_BYTES - self.hashed_bytes).min(bytes.len());
                for &b in &bytes[..take] {
                    self.hash ^= u64::from(b);
                    self.hash = self.hash.wrapping_mul(0x0000_0100_0000_01b3);
                }
                self.hashed_bytes += take;
            }
        }
        fn visit(&mut self, v: &serde_json::Value) {
            match v {
                serde_json::Value::String(s) => self.push_str(s),
                serde_json::Value::Array(arr) => {
                    for item in arr {
                        self.visit(item);
                    }
                }
                serde_json::Value::Object(map) => {
                    if let Some(t) = map.get("type").and_then(serde_json::Value::as_str)
                        && (t == "input_audio" || t == "input_image" || t == "image_url")
                    {
                        return;
                    }
                    for (k, val) in map {
                        if k == "data" || k == "file_data" || k == "encrypted_content" {
                            continue;
                        }
                        if matches!(
                            k.as_str(),
                            "instructions"
                                | "input"
                                | "messages"
                                | "prompt"
                                | "content"
                                | "text"
                                | "output"
                                | "arguments"
                        ) || matches!(
                            val,
                            serde_json::Value::Object(_) | serde_json::Value::Array(_)
                        ) {
                            self.visit(val);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut st = State {
        total_bytes: 0,
        hash: 0xcbf2_9ce4_8422_2325,
        hashed_bytes: 0,
    };
    for key in ["instructions", "input", "messages", "prompt"] {
        if let Some(v) = body.get(key) {
            st.visit(v);
        }
    }
    let prefix_hash = if st.hashed_bytes > 0 { st.hash } else { 0 };
    (st.total_bytes, prefix_hash)
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrefillDecision {
    /// Final admission verdict after applying `cfg.mode` (`Off`/`Observe` always admit).
    pub admitted: bool,
    /// Underlying mathematical verdict prior to `cfg.mode` shadow/off bypass.
    pub would_admit: bool,
    /// Rejection reason when `would_admit == false`.
    pub reject_reason: Option<PrefillRejectReason>,
    /// Scheduler error code when rejected (`Some(ErrorCode::PrefillBudgetExceeded)`).
    pub error_code: Option<ErrorCode>,
    /// Normalized pressure before this request: `ell_i(t)`.
    pub pressure_before: f64,
    /// Projected normalized pressure after this request: `ell_i(t^+)`.
    pub pressure_after: f64,
    /// Effective capacity multiplier `Theta_i(t) = theta_i(t) * kappa_i * rho_i(t)`.
    pub effective_theta: f64,
    /// Post-recovery ramp factor `rho_i(t) in [ramp_rho0, 1.0]`.
    pub ramp_rho: f64,
    /// Current single-request uncached token cap `u_{max,i}(t)`.
    pub max_uncached_tokens: u64,
    /// Optional concurrency cap while ramping after recovery.
    pub ramp_max_concurrency: Option<u32>,
}

#[derive(Clone, Debug)]
struct NodePressureState {
    /// Three-scale exponentially decaying pressure buckets `[W_short, W_mid, W_long]`.
    buckets: [f64; 3],
    /// Last timestamp (ms) when `buckets` were decayed/updated.
    last_updated_ms: u64,
    /// Static prior trust `theta_0 in (0, 1]`.
    prior_theta: f64,
    /// Online Bayesian-adjusted trust `theta_i(t) in [MIN_TRUST_THETA, 1.0]`.
    theta: f64,
    /// Plan capacity multiplier `kappa_i`.
    kappa: f64,
    /// Epoch ms when the slot last recovered from degradation (activates ramp envelope).
    recovered_at_ms: Option<u64>,
    /// Cumulative healthy uncached tokens observed since last reset/degradation.
    healthy_uncached_accum: f64,
    /// Count of degradation events observed for Bayesian hazard adjustment.
    degradation_events: u32,
}

impl Default for NodePressureState {
    fn default() -> Self {
        Self {
            buckets: [0.0; 3],
            last_updated_ms: 0,
            prior_theta: 1.0,
            theta: 1.0,
            kappa: 1.0,
            recovered_at_ms: None,
            healthy_uncached_accum: 0.0,
            degradation_events: 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SessionPrefixSnapshot {
    last_total_input_tokens: u64,
    last_prefix_hash: u64,
    last_seen_ms: u64,
}

/// Three-scale continuous-time prefill pressure tracker for Codex slots.
#[derive(Debug, Default)]
pub struct CodexPrefillPressureTracker {
    nodes: DashMap<String, NodePressureState>,
    sessions: DashMap<(String, String), SessionPrefixSnapshot>,
}

impl CodexPrefillPressureTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure (or refresh) the static trust prior `theta_i` and plan multiplier `kappa_i`
    /// for a node. Preserves live pressure buckets and Bayesian state if already present.
    pub fn set_node_prior(&self, node_key: &str, trust_theta: f64, plan_kappa: f64) {
        let prior_theta = if trust_theta.is_finite() {
            trust_theta.clamp(MIN_TRUST_THETA, MAX_TRUST_THETA)
        } else {
            1.0
        };
        let kappa = if plan_kappa.is_finite() && plan_kappa > 0.0 {
            plan_kappa
        } else {
            1.0
        };
        self.nodes
            .entry(node_key.to_owned())
            .and_modify(|st| {
                if (st.prior_theta - prior_theta).abs() > f64::EPSILON {
                    // Re-anchor online theta proportionally when prior changes.
                    let ratio = if st.prior_theta > 0.0 {
                        (st.theta / st.prior_theta).clamp(0.25, 1.5)
                    } else {
                        1.0
                    };
                    st.prior_theta = prior_theta;
                    st.theta = (prior_theta * ratio).clamp(MIN_TRUST_THETA, MAX_TRUST_THETA);
                }
                st.kappa = kappa;
            })
            .or_insert_with(|| NodePressureState {
                prior_theta,
                theta: prior_theta,
                kappa,
                ..Default::default()
            });
    }

    /// Record that a slot just recovered from degradation at `recovered_at_ms`, engaging the
    /// post-recovery exponential ramp envelope `rho_i(t)`.
    pub fn mark_recovered(&self, node_key: &str, recovered_at_ms: u64) {
        self.nodes
            .entry(node_key.to_owned())
            .and_modify(|st| {
                st.recovered_at_ms = Some(recovered_at_ms);
            })
            .or_insert_with(|| NodePressureState {
                recovered_at_ms: Some(recovered_at_ms),
                ..Default::default()
            });
    }

    /// Record a degradation event for a node, applying Bayesian downward revision on `theta_i(t)`.
    pub fn record_degradation_event(&self, node_key: &str) {
        self.nodes
            .entry(node_key.to_owned())
            .and_modify(|st| {
                st.degradation_events = st.degradation_events.saturating_add(1);
                st.healthy_uncached_accum = 0.0;
                // Smooth Bayesian survival penalty: shrink theta toward MIN_TRUST_THETA.
                st.theta = (st.theta * 0.75).clamp(MIN_TRUST_THETA, MAX_TRUST_THETA);
            })
            .or_insert_with(|| NodePressureState {
                degradation_events: 1,
                theta: (1.0 * 0.75_f64).clamp(MIN_TRUST_THETA, MAX_TRUST_THETA),
                ..Default::default()
            });
    }

    /// Current online trust `theta_i(t)` for a node (defaults to `1.0`).
    pub fn node_theta(&self, node_key: &str) -> f64 {
        self.nodes.get(node_key).map(|s| s.theta).unwrap_or(1.0)
    }

    /// Non-linear prefill pressure kernel:
    /// `psi(u, c, y) = u + alpha2 * u^2 / U0 + alpha_c * c + alpha_y * y`.
    pub fn pressure_kernel(
        uncached_input: u64,
        cache_read: u64,
        output_tokens: u64,
        cfg: &CodexPrefillGuardConfig,
    ) -> f64 {
        let u = uncached_input as f64;
        let c = cache_read as f64;
        let y = output_tokens as f64;
        let u0 = cfg.u0_tokens.max(1.0);
        u + cfg.alpha2.max(0.0) * (u * u) / u0 + cfg.alpha_c.max(0.0) * c + cfg.alpha_y.max(0.0) * y
    }

    /// Post-recovery ramp factor:
    /// `rho_i(t) = rho_0 + (1 - rho_0) * (1 - exp(-(t - t_rec) / tau_ramp))`.
    pub fn ramp_factor(
        recovered_at_ms: Option<u64>,
        now_ms: u64,
        cfg: &CodexPrefillGuardConfig,
    ) -> f64 {
        let Some(rec_ms) = recovered_at_ms else {
            return 1.0;
        };
        let rho0 = cfg.ramp_rho0.clamp(0.05, 1.0);
        if cfg.ramp_tau_sec <= 0.0 {
            return 1.0;
        }
        let dt_sec = now_ms.saturating_sub(rec_ms) as f64 / 1000.0;
        let rho = rho0 + (1.0 - rho0) * (1.0 - (-dt_sec / cfg.ramp_tau_sec).exp());
        rho.clamp(rho0, 1.0)
    }

    /// Ramp-phase concurrency cap while `rho_i(t) < 0.95`.
    pub fn ramp_concurrency_cap(rho: f64) -> Option<u32> {
        if rho >= 0.95 {
            None
        } else if rho < 0.40 {
            Some(1)
        } else if rho < 0.75 {
            Some(2)
        } else {
            Some(3)
        }
    }

    /// Single-request uncached token cap `u_{max,i}(t)` during post-recovery ramp.
    /// Outside ramp (`recovered_at_ms.is_none()` or `rho >= 0.99`), returns `u64::MAX`.
    pub fn ramp_max_uncached_tokens(
        recovered_at_ms: Option<u64>,
        effective_theta: f64,
        rho: f64,
        cfg: &CodexPrefillGuardConfig,
    ) -> u64 {
        if recovered_at_ms.is_none() || rho >= 0.99 {
            return u64::MAX;
        }
        let rho0 = cfg.ramp_rho0.clamp(0.05, 0.99);
        let progress = ((rho - rho0) / (1.0 - rho0).max(1e-6)).clamp(0.0, 1.0);
        let u_min = cfg.ramp_min_u_tokens as f64;
        let u_full =
            (cfg.u0_tokens.max(1.0) * 2.0 * effective_theta.max(MIN_TRUST_THETA)).max(u_min);
        (u_min + (u_full - u_min) * progress).floor() as u64
    }

    /// Continuous scheduling headroom weight: `(1 - ell / eta_hard)^gamma`.
    /// Smoothly tapers candidate weight to 0 as pressure approaches `eta_hard`, preventing
    /// spotlighting on freshly recovered or low-pressure nodes.
    pub fn headroom_weight(ell: f64, cfg: &CodexPrefillGuardConfig) -> f64 {
        let eta_hard = cfg.eta_hard.max(1e-6);
        if !ell.is_finite() || ell >= eta_hard {
            return 0.0;
        }
        let ratio = (1.0 - (ell.max(0.0) / eta_hard)).clamp(0.0, 1.0);
        ratio.powf(cfg.headroom_gamma.max(0.0))
    }

    fn decayed_buckets(
        st: &NodePressureState,
        now_ms: u64,
        cfg: &CodexPrefillGuardConfig,
    ) -> [f64; 3] {
        if st.last_updated_ms == 0 || now_ms <= st.last_updated_ms {
            return st.buckets;
        }
        let dt_sec = (now_ms - st.last_updated_ms) as f64 / 1000.0;
        let taus = [
            cfg.tau_short_sec.max(1.0),
            cfg.tau_mid_sec.max(1.0),
            cfg.tau_long_sec.max(1.0),
        ];
        [
            st.buckets[0] * (-dt_sec / taus[0]).exp(),
            st.buckets[1] * (-dt_sec / taus[1]).exp(),
            st.buckets[2] * (-dt_sec / taus[2]).exp(),
        ]
    }

    fn normalized_pressure(
        buckets: [f64; 3],
        effective_theta: f64,
        cfg: &CodexPrefillGuardConfig,
    ) -> f64 {
        let denom_theta = effective_theta.max(1e-6);
        let scales = [
            cfg.scale_short.max(1.0),
            cfg.scale_mid.max(1.0),
            cfg.scale_long.max(1.0),
        ];
        let betas = [
            cfg.beta_short.max(0.0),
            cfg.beta_mid.max(0.0),
            cfg.beta_long.max(0.0),
        ];
        (0..3)
            .map(|m| betas[m] * buckets[m] / (scales[m] * denom_theta))
            .sum()
    }

    /// Read current decayed normalized pressure `ell_i(t)` for a node.
    pub fn current_pressure(
        &self,
        node_key: &str,
        cfg: &CodexPrefillGuardConfig,
        now_ms: u64,
    ) -> f64 {
        let Some(st) = self.nodes.get(node_key) else {
            return 0.0;
        };
        let buckets = Self::decayed_buckets(&st, now_ms, cfg);
        let rho = Self::ramp_factor(st.recovered_at_ms, now_ms, cfg);
        let effective_theta = (st.theta * st.kappa * rho).max(1e-6);
        Self::normalized_pressure(buckets, effective_theta, cfg)
    }

    /// Evaluate sticky-preserving prefill admission for a node at `now_ms`.
    pub fn evaluate_admission(
        &self,
        node_key: &str,
        est_u: u64,
        is_sticky_hit: bool,
        cfg: &CodexPrefillGuardConfig,
        now_ms: u64,
    ) -> PrefillDecision {
        self.evaluate_admission_with_inflight(node_key, est_u, is_sticky_hit, 0, cfg, now_ms)
    }

    /// Evaluate sticky-preserving prefill admission with explicit `current_inflight` count
    /// for enforcing post-recovery ramp concurrency caps.
    pub fn evaluate_admission_with_inflight(
        &self,
        node_key: &str,
        est_u: u64,
        is_sticky_hit: bool,
        current_inflight: u32,
        cfg: &CodexPrefillGuardConfig,
        now_ms: u64,
    ) -> PrefillDecision {
        if cfg.mode == CodexPrefillGuardMode::Off {
            return PrefillDecision {
                admitted: true,
                would_admit: true,
                reject_reason: None,
                error_code: None,
                pressure_before: 0.0,
                pressure_after: 0.0,
                effective_theta: 1.0,
                ramp_rho: 1.0,
                max_uncached_tokens: u64::MAX,
                ramp_max_concurrency: None,
            };
        }

        let st = self
            .nodes
            .get(node_key)
            .map(|r| r.clone())
            .unwrap_or_default();
        let buckets = Self::decayed_buckets(&st, now_ms, cfg);
        let ramp_rho = Self::ramp_factor(st.recovered_at_ms, now_ms, cfg);
        let effective_theta = (st.theta * st.kappa * ramp_rho).max(1e-6);
        let pressure_before = Self::normalized_pressure(buckets, effective_theta, cfg);

        let delta_psi = Self::pressure_kernel(est_u, 0, 0, cfg);
        let next_buckets = [
            buckets[0] + delta_psi,
            buckets[1] + delta_psi,
            buckets[2] + delta_psi,
        ];
        let pressure_after = Self::normalized_pressure(next_buckets, effective_theta, cfg);

        let max_uncached_tokens =
            Self::ramp_max_uncached_tokens(st.recovered_at_ms, effective_theta, ramp_rho, cfg);
        let ramp_max_concurrency = if st.recovered_at_ms.is_some() {
            Self::ramp_concurrency_cap(ramp_rho)
        } else {
            None
        };

        let (e1_treat, e4b_treat) = if cfg.mode == CodexPrefillGuardMode::Rct {
            codex_rct_arm_bits(node_key)
        } else {
            (true, true)
        };

        let reject_reason = if e4b_treat
            && let Some(cap) = ramp_max_concurrency
            && current_inflight >= cap
        {
            Some(PrefillRejectReason::RampConcurrencyCap)
        } else if e4b_treat && est_u > max_uncached_tokens {
            Some(PrefillRejectReason::RampSingleRequestCap)
        } else if cfg.mode == CodexPrefillGuardMode::Rct
            && e1_treat
            && !is_sticky_hit
            && cfg.rct_e1_uncached_cap_tokens > 0
            && est_u > cfg.rct_e1_uncached_cap_tokens
        {
            Some(PrefillRejectReason::RctE1UncachedCap)
        } else if e1_treat && !is_sticky_hit && pressure_before >= cfg.eta_drain {
            Some(PrefillRejectReason::DrainNewSession)
        } else if e1_treat && pressure_after > cfg.eta_hard {
            Some(PrefillRejectReason::HardPressureLimit)
        } else {
            None
        };

        let would_admit = reject_reason.is_none();
        let error_code = (!would_admit).then_some(ErrorCode::PrefillBudgetExceeded);
        let admitted = match cfg.mode {
            CodexPrefillGuardMode::Off | CodexPrefillGuardMode::Observe => true,
            CodexPrefillGuardMode::Enforce | CodexPrefillGuardMode::Rct => would_admit,
        };

        PrefillDecision {
            admitted,
            would_admit,
            reject_reason,
            error_code,
            pressure_before,
            pressure_after,
            effective_theta,
            ramp_rho,
            max_uncached_tokens,
            ramp_max_concurrency,
        }
    }

    /// O(1) tokenizer-free pre-dispatch uncached input token estimator based on
    /// `(session_id, node_key) -> (last_total_input_tokens, last_prefix_hash, last_seen_ms)`.
    pub fn estimate_uncached_input(
        &self,
        session_id: Option<&str>,
        node_key: &str,
        text_bytes: u64,
        prefix_hash: u64,
        now_ms: u64,
    ) -> u64 {
        if text_bytes == 0 {
            return 0;
        }
        // ~4 bytes per token approximation for mixed code/text/JSON payloads.
        let est_total = text_bytes.div_ceil(4).max(1);
        let Some(sid) = session_id.filter(|s| !s.is_empty()) else {
            return est_total;
        };
        let key = (sid.to_owned(), node_key.to_owned());
        let Some(prev) = self.sessions.get(&key) else {
            return est_total;
        };
        if now_ms.saturating_sub(prev.last_seen_ms) > SESSION_CACHE_TTL_MS {
            return est_total;
        }
        if prev.last_prefix_hash == prefix_hash {
            // Warm prefix cache hit: only the incremental delta is uncached.
            est_total
                .saturating_sub(prev.last_total_input_tokens)
                .max(1)
        } else {
            // Prefix hash changed (cache bust): full prompt is uncached.
            est_total
        }
    }

    /// Closed-loop post-response calibration: decays pressure buckets to `now_ms`, injects the
    /// exact observed kernel `psi(u, c, y)`, updates the session prefix cache, and applies
    /// smooth online survival Bayesian posterior refinement to `theta_i(t)`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_completed_usage(
        &self,
        node_key: &str,
        session_id: Option<&str>,
        prefix_hash: u64,
        input_tokens: u64,
        cache_read_tokens: u64,
        output_tokens: u64,
        cfg: &CodexPrefillGuardConfig,
        now_ms: u64,
    ) {
        let actual_u = input_tokens.saturating_sub(cache_read_tokens);
        let psi = Self::pressure_kernel(actual_u, cache_read_tokens, output_tokens, cfg);

        self.nodes
            .entry(node_key.to_owned())
            .and_modify(|st| {
                let mut b = Self::decayed_buckets(st, now_ms, cfg);
                for bucket in &mut b {
                    *bucket += psi;
                }
                st.buckets = b;
                st.last_updated_ms = now_ms;

                // Online survival Bayesian posterior smooth refinement:
                // sustained healthy uncached throughput nudges theta gradually upward toward
                // min(1.0, prior_theta * 1.5), bounded so a single turn never jumps abruptly.
                if actual_u > 0 {
                    st.healthy_uncached_accum += actual_u as f64;
                    let ceiling = (st.prior_theta * 1.5).min(MAX_TRUST_THETA);
                    if st.theta < ceiling {
                        // Characteristic survival evidence scale: 10M uncached tokens.
                        let step = 1.0 - (-(actual_u as f64) / 10_000_000.0).exp();
                        st.theta = (st.theta + (ceiling - st.theta) * step)
                            .clamp(MIN_TRUST_THETA, MAX_TRUST_THETA);
                    }
                }
            })
            .or_insert_with(|| NodePressureState {
                buckets: [psi, psi, psi],
                last_updated_ms: now_ms,
                healthy_uncached_accum: actual_u as f64,
                ..Default::default()
            });

        if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
            if self.sessions.len() >= MAX_SESSION_CACHE_ENTRIES {
                self.sessions
                    .retain(|_, v| now_ms.saturating_sub(v.last_seen_ms) <= SESSION_CACHE_TTL_MS);
            }
            self.sessions.insert(
                (sid.to_owned(), node_key.to_owned()),
                SessionPrefixSnapshot {
                    last_total_input_tokens: input_tokens,
                    last_prefix_hash: prefix_hash,
                    last_seen_ms: now_ms,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enforce_cfg() -> CodexPrefillGuardConfig {
        CodexPrefillGuardConfig {
            mode: CodexPrefillGuardMode::Enforce,
            ..Default::default()
        }
    }

    #[test]
    fn sticky_preserving_drain_rejects_new_sessions_but_admits_warm_sticky_hits() {
        let tracker = CodexPrefillPressureTracker::new();
        let cfg = enforce_cfg();
        let now = 1_700_000_000_000;
        tracker.set_node_prior("codex_vm:n1", 1.0, 1.0);

        // Drive pressure into the drain band [0.65, 1.0).
        // Each 100k uncached turn adds psi = 180k -> delta_ell ~= 0.04815.
        // 15 turns -> ell ~= 0.722 (between eta_drain=0.65 and eta_hard=1.0).
        for _ in 0..15 {
            tracker.record_completed_usage("codex_vm:n1", None, 0, 100_000, 0, 0, &cfg, now);
        }
        let ell = tracker.current_pressure("codex_vm:n1", &cfg, now);
        assert!(
            ell >= cfg.eta_drain && ell < 0.85,
            "expected pressure in drain band, got {ell}"
        );

        // New session must be rejected with DrainNewSession / PrefillBudgetExceeded.
        let new_dec = tracker.evaluate_admission("codex_vm:n1", 10_000, false, &cfg, now);
        assert!(!new_dec.admitted);
        assert!(!new_dec.would_admit);
        assert_eq!(
            new_dec.reject_reason,
            Some(PrefillRejectReason::DrainNewSession)
        );
        assert_eq!(new_dec.error_code, Some(ErrorCode::PrefillBudgetExceeded));

        // Warm sticky hit with small uncached delta (10k) stays below eta_hard -> admitted!
        let sticky_dec = tracker.evaluate_admission("codex_vm:n1", 10_000, true, &cfg, now);
        assert!(sticky_dec.admitted);
        assert!(sticky_dec.would_admit);
        assert_eq!(sticky_dec.reject_reason, None);

        // Even a sticky hit that would push ell_after > eta_hard must be rejected.
        let huge_sticky = tracker.evaluate_admission("codex_vm:n1", 400_000, true, &cfg, now);
        assert!(!huge_sticky.admitted);
        assert_eq!(
            huge_sticky.reject_reason,
            Some(PrefillRejectReason::HardPressureLimit)
        );
        assert_eq!(
            huge_sticky.error_code,
            Some(ErrorCode::PrefillBudgetExceeded)
        );
    }

    #[test]
    fn low_trust_slot_blocks_large_uncached_packets_but_accepts_short_packets() {
        let tracker = CodexPrefillPressureTracker::new();
        let cfg = enforce_cfg();
        let now = 1_700_000_000_000;
        // Batch custom domain slot: theta = 0.06, team kappa = 0.9 -> Theta = 0.054.
        tracker.set_node_prior("codex_vm:low", 0.06, 0.9);

        // Short packet (10k uncached) -> admitted smoothly.
        let short = tracker.evaluate_admission("codex_vm:low", 10_000, false, &cfg, now);
        assert!(short.admitted);
        assert!(short.pressure_after < cfg.eta_drain);

        // Large uncached packet (120k) -> exceeds eta_hard on low-trust slot -> blocked!
        let large = tracker.evaluate_admission("codex_vm:low", 120_000, false, &cfg, now);
        assert!(!large.admitted);
        assert_eq!(
            large.reject_reason,
            Some(PrefillRejectReason::HardPressureLimit)
        );
        assert_eq!(large.error_code, Some(ErrorCode::PrefillBudgetExceeded));
    }

    #[test]
    fn recovery_ramp_envelope_grows_rho_uncached_cap_and_concurrency_over_time() {
        let tracker = CodexPrefillPressureTracker::new();
        let cfg = enforce_cfg();
        let t_rec = 1_700_000_000_000;
        tracker.set_node_prior("codex_vm:rec", 1.0, 1.0);
        tracker.mark_recovered("codex_vm:rec", t_rec);

        // Immediately after recovery: rho == 0.15, max_u == 10_000, ramp_max_concurrency == Some(1).
        let d0_small =
            tracker.evaluate_admission_with_inflight("codex_vm:rec", 8_000, false, 0, &cfg, t_rec);
        assert!(d0_small.admitted);
        assert!((d0_small.ramp_rho - 0.15).abs() < 1e-6);
        assert_eq!(d0_small.max_uncached_tokens, 10_000);
        assert_eq!(d0_small.ramp_max_concurrency, Some(1));

        // 20k uncached at t_rec -> rejected by RampSingleRequestCap.
        let d0_big =
            tracker.evaluate_admission_with_inflight("codex_vm:rec", 20_000, false, 0, &cfg, t_rec);
        assert!(!d0_big.admitted);
        assert_eq!(
            d0_big.reject_reason,
            Some(PrefillRejectReason::RampSingleRequestCap)
        );

        // Concurrency == 1 at t_rec -> rejected by RampConcurrencyCap.
        let d0_conc =
            tracker.evaluate_admission_with_inflight("codex_vm:rec", 5_000, false, 1, &cfg, t_rec);
        assert!(!d0_conc.admitted);
        assert_eq!(
            d0_conc.reject_reason,
            Some(PrefillRejectReason::RampConcurrencyCap)
        );

        // After 1.5h (tau_ramp = 5400s): rho ~= 0.687, 20k uncached & conc=1 now admitted!
        let t_mid = t_rec + 5_400_000;
        let d_mid =
            tracker.evaluate_admission_with_inflight("codex_vm:rec", 20_000, false, 1, &cfg, t_mid);
        assert!(d_mid.admitted);
        assert!(d_mid.ramp_rho > 0.65 && d_mid.ramp_rho < 0.72);
        assert!(d_mid.max_uncached_tokens > 50_000);
        assert_eq!(d_mid.ramp_max_concurrency, Some(2));

        // After 8h: ramp complete (rho >= 0.99), no concurrency cap.
        let t_late = t_rec + 8 * 3_600_000;
        let d_late = tracker.evaluate_admission_with_inflight(
            "codex_vm:rec",
            100_000,
            false,
            4,
            &cfg,
            t_late,
        );
        assert!(d_late.admitted);
        assert!(d_late.ramp_rho > 0.99);
        assert_eq!(d_late.ramp_max_concurrency, None);
    }

    #[test]
    fn rct_2x2_arm_bits_are_deterministic_and_isolate_e1_and_e4b() {
        assert_eq!(
            codex_rct_arm_bits("codex_vm:afo-test-01"),
            codex_rct_arm_bits("afo-test-01")
        );
        // Find one slot per quadrant deterministically.
        let mut e1_t = String::new();
        let mut e1_c = String::new();
        for i in 0..500 {
            let id = format!("afo-slot-{i}");
            let (a, b) = codex_rct_arm_bits(&id);
            if a && !b && e1_t.is_empty() {
                e1_t = format!("codex_vm:{id}");
            }
            if !a && !b && e1_c.is_empty() {
                e1_c = format!("codex_vm:{id}");
            }
            if !e1_t.is_empty() && !e1_c.is_empty() {
                break;
            }
        }
        let cfg = CodexPrefillGuardConfig {
            mode: CodexPrefillGuardMode::Rct,
            rct_e1_uncached_cap_tokens: 30_000,
            ..Default::default()
        };
        let tracker = CodexPrefillPressureTracker::new();
        let d_t_cold = tracker.evaluate_admission(&e1_t, 45_000, false, &cfg, 1_000);
        assert!(!d_t_cold.admitted);
        assert_eq!(
            d_t_cold.reject_reason,
            Some(PrefillRejectReason::RctE1UncachedCap)
        );
        let d_t_warm = tracker.evaluate_admission(&e1_t, 45_000, true, &cfg, 1_000);
        assert!(d_t_warm.admitted);
        let d_c_cold = tracker.evaluate_admission(&e1_c, 45_000, false, &cfg, 1_000);
        assert!(d_c_cold.admitted);
    }

    #[test]
    fn o1_uncached_estimator_handles_cache_hit_cache_bust_and_ttl_expiry() {
        let tracker = CodexPrefillPressureTracker::new();
        let cfg = enforce_cfg();
        let t0 = 1_700_000_000_000;

        // Cold first turn: 400_000 bytes -> ~100_000 tokens.
        let cold = tracker.estimate_uncached_input(Some("s1"), "codex_vm:n1", 400_000, 0xABCD, t0);
        assert_eq!(cold, 100_000);

        // Record completion with 100_000 input tokens and prefix hash 0xABCD.
        tracker.record_completed_usage(
            "codex_vm:n1",
            Some("s1"),
            0xABCD,
            100_000,
            0,
            2_000,
            &cfg,
            t0 + 1_000,
        );

        // Second turn on same node & same prefix hash, 420_000 bytes (~105_000 total):
        // uncached delta = 105_000 - 100_000 = 5_000.
        let warm = tracker.estimate_uncached_input(
            Some("s1"),
            "codex_vm:n1",
            420_000,
            0xABCD,
            t0 + 30_000,
        );
        assert_eq!(warm, 5_000);

        // Prefix hash changed (cache bust): full ~105_000 tokens uncached.
        let busted = tracker.estimate_uncached_input(
            Some("s1"),
            "codex_vm:n1",
            420_000,
            0xDEAD,
            t0 + 35_000,
        );
        assert_eq!(busted, 105_000);

        // After TTL expiry (> 5m): treated as cold again.
        let expired = tracker.estimate_uncached_input(
            Some("s1"),
            "codex_vm:n1",
            420_000,
            0xABCD,
            t0 + 400_000,
        );
        assert_eq!(expired, 105_000);
    }

    #[test]
    fn closed_loop_calibration_decays_exponentially_and_updates_bayesian_theta() {
        let tracker = CodexPrefillPressureTracker::new();
        let cfg = enforce_cfg();
        let t0 = 1_700_000_000_000;
        tracker.set_node_prior("codex_vm:cal", 0.22, 1.0);

        tracker.record_completed_usage(
            "codex_vm:cal",
            Some("s1"),
            0x11,
            200_000,
            150_000,
            4_000,
            &cfg,
            t0,
        );
        let ell_t0 = tracker.current_pressure("codex_vm:cal", &cfg, t0);
        assert!(ell_t0 > 0.0);

        // After 15m (tau_short = 900s), pressure decays substantially.
        let ell_15m = tracker.current_pressure("codex_vm:cal", &cfg, t0 + 900_000);
        assert!(ell_15m < ell_t0 * 0.65);

        // After 5h, pressure is near zero.
        let ell_5h = tracker.current_pressure("codex_vm:cal", &cfg, t0 + 18_000_000);
        assert!(ell_5h < ell_15m * 0.3);

        // Online Bayesian survival nudges theta smoothly upward on healthy traffic.
        let theta_after_healthy = tracker.node_theta("codex_vm:cal");
        assert!(theta_after_healthy > 0.22 && theta_after_healthy < 0.33);

        // Degradation event lowers theta smoothly without dropping below MIN_TRUST_THETA.
        tracker.record_degradation_event("codex_vm:cal");
        let theta_after_deg = tracker.node_theta("codex_vm:cal");
        assert!(theta_after_deg < theta_after_healthy);
        assert!(theta_after_deg >= MIN_TRUST_THETA);
    }

    #[test]
    fn headroom_weight_tapers_smoothly_to_prevent_spotlighting() {
        let cfg = CodexPrefillGuardConfig::default();
        let w0 = CodexPrefillPressureTracker::headroom_weight(0.0, &cfg);
        let w_mid = CodexPrefillPressureTracker::headroom_weight(0.5, &cfg);
        let w_drain = CodexPrefillPressureTracker::headroom_weight(0.65, &cfg);
        let w_hard = CodexPrefillPressureTracker::headroom_weight(1.0, &cfg);
        let w_over = CodexPrefillPressureTracker::headroom_weight(1.2, &cfg);

        assert!((w0 - 1.0).abs() < 1e-9);
        assert!((w_mid - 0.5_f64.powf(1.5)).abs() < 1e-9);
        assert!(w0 > w_mid && w_mid > w_drain && w_drain > 0.0);
        assert_eq!(w_hard, 0.0);
        assert_eq!(w_over, 0.0);
    }

    #[test]
    fn observe_mode_reports_shadow_verdict_without_blocking_admission() {
        let tracker = CodexPrefillPressureTracker::new();
        let cfg = CodexPrefillGuardConfig::default();
        assert_eq!(cfg.mode, CodexPrefillGuardMode::Observe);
        let now = 1_700_000_000_000;
        tracker.set_node_prior("codex_vm:obs", 0.06, 0.9);

        let dec = tracker.evaluate_admission("codex_vm:obs", 150_000, false, &cfg, now);
        assert!(dec.admitted, "observe mode must never hard-block");
        assert!(!dec.would_admit, "observe mode still records shadow reject");
        assert_eq!(
            dec.reject_reason,
            Some(PrefillRejectReason::HardPressureLimit)
        );
        assert_eq!(dec.error_code, Some(ErrorCode::PrefillBudgetExceeded));
    }
}
