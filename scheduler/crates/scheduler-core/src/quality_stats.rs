//! R7 (design §4.2, §6-1/14, §12-3/6): per-node quality EWMA, kept in memory only.
//!
//! Mirrors sub2api `741c287` `openAIAccountRuntimeStats`: `alpha = 0.2`; the error-rate EWMA
//! starts at 0; the TTFT EWMA stays unset until the first TTFT sample and then follows the
//! same EWMA. Nothing is persisted: a restart (or a role change) starts from zero.
//!
//! The quality signal only drives sticky escape. It never changes `weight_tier`, the
//! `restricted_band`, or the ranking order (P4).

use dashmap::DashMap;
use scheduler_proto::{NodeKey, PoolConfig, QualityExplain, StickyEscapeReason};

/// EWMA smoothing factor (sub2api `report()` `alpha`).
pub const QUALITY_EWMA_ALPHA: f64 = 0.2;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NodeQuality {
    /// Error-rate EWMA in `0..=1`.
    pub error_rate: f64,
    /// TTFT EWMA in ms; `None` until the first TTFT sample.
    pub ttft_ms: Option<f64>,
    pub samples: u64,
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
        }
        self.samples = self.samples.saturating_add(1);
    }

    /// TTFT EWMA rounded to whole ms (explain / live view).
    pub fn ttft_ms_rounded(&self) -> Option<u64> {
        self.ttft_ms.map(|t| t.round().max(0.0) as u64)
    }

    /// R9 `DecisionExplain.quality` view.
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

    /// Record one finished attempt on `node_key`.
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

/// sub2api `shouldEscapeStickyAccount`: TTFT first, then error rate; both strictly above the
/// pool threshold. A node without samples never escapes.
pub fn quality_escape_reason(
    quality: Option<&NodeQuality>,
    pool: &PoolConfig,
) -> Option<StickyEscapeReason> {
    if !pool.sticky_escape_enabled {
        return None;
    }
    let q = quality?;
    if q.ttft_ms
        .is_some_and(|t| t > pool.sticky_escape_ttft_ms as f64)
    {
        return Some(StickyEscapeReason::Ttft);
    }
    if q.error_rate > pool.sticky_escape_error_rate {
        return Some(StickyEscapeReason::ErrorRate);
    }
    None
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

        stats.report(&nk, true, Some(1_000));
        assert_eq!(stats.snapshot(&nk).unwrap().ttft_ms, Some(1_000.0));
        stats.report(&nk, false, Some(6_000));
        let q = stats.snapshot(&nk).unwrap();
        assert!((q.ttft_ms.unwrap() - 2_000.0).abs() < 1e-9);
        assert!((q.error_rate - 0.2).abs() < 1e-9);
        assert_eq!(q.samples, 3);

        // 0 ms TTFT is "unknown", not a sample (sub2api `*firstTokenMs > 0`).
        stats.report(&nk, true, Some(0));
        assert!((stats.snapshot(&nk).unwrap().ttft_ms.unwrap() - 2_000.0).abs() < 1e-9);
    }

    #[test]
    fn escape_thresholds_are_strict_and_respect_disable() {
        let mut pool = PoolConfig::default();
        let at_ttft = NodeQuality {
            error_rate: 0.0,
            ttft_ms: Some(15_000.0),
            samples: 1,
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
}
