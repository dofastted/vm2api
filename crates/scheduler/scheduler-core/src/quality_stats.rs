//! Quality EWMA only drives sticky escape; it never alters `weight_tier`, `restricted_band`, or ranking.

use dashmap::DashMap;
use scheduler_proto::{NodeKey, PoolConfig, QualityExplain, StickyEscapeReason};

pub const QUALITY_EWMA_ALPHA: f64 = 0.2;

pub const MIN_TTFT_ESCAPE_SAMPLES: u64 = 2;

pub const MIN_ERROR_RATE_ESCAPE_SAMPLES: u64 = 2;

pub const ESCAPE_HYSTERESIS_RATIO: f64 = 0.75;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NodeQuality {
    pub error_rate: f64,
    pub ttft_ms: Option<f64>,
    pub samples: u64,
    pub ttft_samples: u64,
}

impl NodeQuality {
    fn record(&mut self, success: bool, ttft_ms: Option<u64>) {
        let sample = if success { 0.0 } else { 1.0 };
        self.error_rate = ewma(self.error_rate, sample).clamp(0.0, 1.0);
        if let Some(ttft) = ttft_ms.filter(|&t| t > 0) {
            let ttft = ttft as f64;
            self.ttft_ms = Some(match self.ttft_ms {
                Some(prev) => ewma(prev, ttft),
                None => ttft,
            });
            self.ttft_samples = self.ttft_samples.saturating_add(1);
        }
        self.samples = self.samples.saturating_add(1);
    }

    pub fn ttft_ms_rounded(&self) -> Option<u64> {
        self.ttft_ms.map(|t| t.round().max(0.0) as u64)
    }

    pub fn explain(&self) -> QualityExplain {
        QualityExplain {
            error_rate_ewma: self.error_rate,
            ttft_ewma_ms: self.ttft_ms_rounded(),
            samples: self.samples,
        }
    }
}

#[inline]
fn ewma(prev: f64, sample: f64) -> f64 {
    QUALITY_EWMA_ALPHA * sample + (1.0 - QUALITY_EWMA_ALPHA) * prev
}

#[derive(Default)]
pub struct QualityStats {
    nodes: DashMap<NodeKey, NodeQuality>,
}

impl QualityStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn report(&self, node_key: &NodeKey, success: bool, ttft_ms: Option<u64>) {
        self.nodes
            .entry(node_key.clone())
            .or_default()
            .record(success, ttft_ms);
    }

    pub fn snapshot(&self, node_key: &str) -> Option<NodeQuality> {
        self.nodes.get(node_key).map(|q| *q)
    }

    pub fn clear(&self) {
        self.nodes.clear();
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

pub fn quality_escape_reason(
    quality: Option<&NodeQuality>,
    pool: &PoolConfig,
) -> Option<StickyEscapeReason> {
    if !pool.sticky_escape_enabled {
        return None;
    }
    let q = quality?;
    if q.ttft_samples >= MIN_TTFT_ESCAPE_SAMPLES
        && q.ttft_ms
            .is_some_and(|t| t > pool.sticky_escape_ttft_ms as f64)
    {
        return Some(StickyEscapeReason::Ttft);
    }
    if q.samples >= MIN_ERROR_RATE_ESCAPE_SAMPLES && q.error_rate > pool.sticky_escape_error_rate {
        return Some(StickyEscapeReason::ErrorRate);
    }
    None
}

pub fn is_better_escape_peer(
    reason: StickyEscapeReason,
    pinned_quality: Option<&NodeQuality>,
    peer_quality: Option<&NodeQuality>,
    pool: &PoolConfig,
) -> bool {
    if quality_escape_reason(peer_quality, pool).is_some() {
        return false;
    }
    let Some(pq) = peer_quality else {
        return true;
    };
    // Never escape onto a peer that already breached threshold, even below `MIN_*_ESCAPE_SAMPLES`.
    if pq
        .ttft_ms
        .is_some_and(|t| t > pool.sticky_escape_ttft_ms as f64)
        || pq.error_rate > pool.sticky_escape_error_rate
    {
        return false;
    }

    match reason {
        StickyEscapeReason::Ttft => {
            let Some(peer_ttft) = pq.ttft_ms else {
                return true;
            };
            let Some(pinned_ttft) = pinned_quality.and_then(|q| q.ttft_ms) else {
                return false;
            };
            peer_ttft < (pool.sticky_escape_ttft_ms as f64)
                && peer_ttft <= pinned_ttft * ESCAPE_HYSTERESIS_RATIO
        }
        StickyEscapeReason::ErrorRate => {
            let Some(pinned_err) = pinned_quality.map(|q| q.error_rate) else {
                return false;
            };
            (pq.error_rate == 0.0 && pinned_err > 0.0)
                || (pq.error_rate < pool.sticky_escape_error_rate
                    && pq.error_rate <= pool.sticky_escape_error_rate * ESCAPE_HYSTERESIS_RATIO
                    && pq.error_rate <= pinned_err * ESCAPE_HYSTERESIS_RATIO)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compact_str::CompactString;

    #[test]
    fn ewma_matches_sub2api_alpha_and_ttft_starts_unset() {
        let stats = QualityStats::new();
        let nk = CompactString::const_new("claude_vm:q");
        assert!(stats.snapshot(&nk).is_none());

        stats.report(&nk, true, None);
        let q = stats.snapshot(&nk).unwrap();
        assert_eq!(q.error_rate, 0.0);
        assert_eq!(q.ttft_ms, None, "no TTFT sample yet");
        assert_eq!(q.ttft_samples, 0);

        stats.report(&nk, true, Some(1_000));
        let q1 = stats.snapshot(&nk).unwrap();
        assert_eq!(q1.ttft_ms, Some(1_000.0));
        assert_eq!(q1.ttft_samples, 1);

        stats.report(&nk, false, Some(6_000));
        let q = stats.snapshot(&nk).unwrap();
        assert!((q.ttft_ms.unwrap() - 2_000.0).abs() < 1e-9);
        assert!((q.error_rate - 0.2).abs() < 1e-9);
        assert_eq!(q.samples, 3);
        assert_eq!(q.ttft_samples, 2);

        stats.report(&nk, true, Some(0));
        let q_zero = stats.snapshot(&nk).unwrap();
        assert!((q_zero.ttft_ms.unwrap() - 2_000.0).abs() < 1e-9);
        assert_eq!(q_zero.ttft_samples, 2);
    }

    #[test]
    fn escape_thresholds_are_strict_require_min_samples_and_respect_disable() {
        let mut pool = PoolConfig::default();
        let single_ttft = NodeQuality {
            error_rate: 0.0,
            ttft_ms: Some(40_000.0),
            samples: 5,
            ttft_samples: 1,
        };
        assert_eq!(
            quality_escape_reason(Some(&single_ttft), &pool),
            None,
            "single TTFT sample must not trigger escape even with multiple non-TTFT attempts"
        );

        let at_ttft = NodeQuality {
            error_rate: 0.0,
            ttft_ms: Some(15_000.0),
            samples: 2,
            ttft_samples: 2,
        };
        assert_eq!(quality_escape_reason(Some(&at_ttft), &pool), None);
        let over_ttft = NodeQuality {
            ttft_ms: Some(15_000.5),
            ..at_ttft
        };
        assert_eq!(
            quality_escape_reason(Some(&over_ttft), &pool),
            Some(StickyEscapeReason::Ttft)
        );
        let at_err = NodeQuality {
            error_rate: 0.5,
            ttft_ms: None,
            samples: 4,
            ttft_samples: 0,
        };
        assert_eq!(quality_escape_reason(Some(&at_err), &pool), None);
        let over_err = NodeQuality {
            error_rate: 0.51,
            ..at_err
        };
        assert_eq!(
            quality_escape_reason(Some(&over_err), &pool),
            Some(StickyEscapeReason::ErrorRate)
        );
        assert_eq!(quality_escape_reason(None, &pool), None);

        pool.sticky_escape_enabled = false;
        assert_eq!(quality_escape_reason(Some(&over_ttft), &pool), None);
    }

    #[test]
    fn peer_quality_hysteresis_rejects_slow_borderline_and_unhealthy_peers() {
        let pool = PoolConfig::default();
        let slow_pinned = NodeQuality {
            error_rate: 0.0,
            ttft_ms: Some(20_000.0),
            samples: 2,
            ttft_samples: 2,
        };
        let fast_peer = NodeQuality {
            error_rate: 0.0,
            ttft_ms: Some(2_000.0),
            samples: 2,
            ttft_samples: 2,
        };
        let equally_slow_peer = NodeQuality {
            ttft_ms: Some(20_000.0),
            ..slow_pinned
        };
        let single_slow_peer = NodeQuality {
            ttft_ms: Some(18_000.0),
            samples: 1,
            ttft_samples: 1,
            error_rate: 0.0,
        };
        let borderline_ttft_peer = NodeQuality {
            error_rate: 0.0,
            ttft_ms: Some(14_900.0),
            samples: 2,
            ttft_samples: 2,
        };
        let broken_fast_peer = NodeQuality {
            error_rate: 0.6,
            ttft_ms: Some(1_000.0),
            samples: 4,
            ttft_samples: 2,
        };

        assert!(is_better_escape_peer(
            StickyEscapeReason::Ttft,
            Some(&slow_pinned),
            None,
            &pool
        ));
        assert!(is_better_escape_peer(
            StickyEscapeReason::Ttft,
            Some(&slow_pinned),
            Some(&fast_peer),
            &pool
        ));
        assert!(!is_better_escape_peer(
            StickyEscapeReason::Ttft,
            Some(&slow_pinned),
            Some(&equally_slow_peer),
            &pool
        ));
        assert!(!is_better_escape_peer(
            StickyEscapeReason::Ttft,
            Some(&slow_pinned),
            Some(&single_slow_peer),
            &pool
        ));
        let near_threshold_pinned = NodeQuality {
            ttft_ms: Some(15_100.0),
            ..slow_pinned
        };
        assert!(!is_better_escape_peer(
            StickyEscapeReason::Ttft,
            Some(&near_threshold_pinned),
            Some(&borderline_ttft_peer),
            &pool
        ));
        assert!(!is_better_escape_peer(
            StickyEscapeReason::Ttft,
            Some(&slow_pinned),
            Some(&broken_fast_peer),
            &pool
        ));

        let high_err_pinned = NodeQuality {
            error_rate: 0.59,
            ttft_ms: None,
            samples: 4,
            ttft_samples: 0,
        };
        let borderline_err_peer = NodeQuality {
            error_rate: 0.488,
            ttft_ms: None,
            samples: 3,
            ttft_samples: 0,
        };
        let healthy_err_peer = NodeQuality {
            error_rate: 0.2,
            ttft_ms: None,
            samples: 2,
            ttft_samples: 0,
        };
        assert!(!is_better_escape_peer(
            StickyEscapeReason::ErrorRate,
            Some(&high_err_pinned),
            Some(&borderline_err_peer),
            &pool
        ));
        assert!(is_better_escape_peer(
            StickyEscapeReason::ErrorRate,
            Some(&high_err_pinned),
            Some(&healthy_err_peer),
            &pool
        ));
    }
}
