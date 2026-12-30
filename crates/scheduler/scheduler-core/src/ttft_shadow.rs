//! Shadow of a "skip the slow nodes" choice for new Gemini sessions. It records which node the
//! rule would have picked and never changes the ranking or the reservation.
//!
//! The rule skips nodes whose TTFT EWMA (`quality_stats`) is well above the median of the peers
//! that were free to take the session, at most a third of them, and then keeps the ranking
//! order. Always picking the fastest node instead would pile sessions onto one account: replaying
//! 2026-12-28 traffic it sent 49% of new sessions to one node, against 6% for this rule.

use crate::quality_stats::NodeQuality;
use scheduler_proto::{NodeKey, TtftShadowExplain};

/// Sampled peers needed before a median means anything.
const MIN_SAMPLED_PEERS: usize = 4;
const MIN_TTFT_SAMPLES: u64 = 2;
/// A node counts as slow only when its EWMA is this far above the median.
const SLOW_RATIO: f64 = 1.15;
/// At most one in this many sampled peers is skipped, so the rest absorb the load.
const MAX_SLOW_DIVISOR: usize = 3;

/// `peers` are the nodes free to take the session, in ranking order, including `selected`.
pub fn evaluate(
    selected: &NodeKey,
    peers: &[(&NodeKey, Option<NodeQuality>)],
) -> Option<TtftShadowExplain> {
    let ttft = |q: &Option<NodeQuality>| {
        q.as_ref()
            .filter(|q| q.ttft_samples >= MIN_TTFT_SAMPLES)
            .and_then(|q| q.ttft_ms)
    };
    let mut sampled: Vec<(&NodeKey, f64)> = peers
        .iter()
        .filter_map(|(key, quality)| Some((*key, ttft(quality)?)))
        .collect();
    if sampled.len() < MIN_SAMPLED_PEERS {
        return None;
    }
    sampled.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mid = sampled.len() / 2;
    let median = if sampled.len() % 2 == 1 {
        sampled[mid].1
    } else {
        (sampled[mid - 1].1 + sampled[mid].1) / 2.0
    };
    let slow: Vec<&NodeKey> = sampled
        .iter()
        .take(sampled.len() / MAX_SLOW_DIVISOR)
        .take_while(|(_, ms)| *ms > median * SLOW_RATIO)
        .map(|(key, _)| *key)
        .collect();
    let node = if slow.contains(&selected) {
        peers
            .iter()
            .map(|(key, _)| *key)
            .find(|key| !slow.contains(key))
            .unwrap_or(selected)
    } else {
        selected
    };
    let ewma_of = |wanted: &NodeKey| {
        sampled
            .iter()
            .find(|(key, _)| *key == wanted)
            .map(|(_, ms)| ms.round() as u64)
    };
    Some(TtftShadowExplain {
        node: node.clone(),
        node_ttft_ms: ewma_of(node),
        selected_ttft_ms: ewma_of(selected),
        median_ttft_ms: median.round() as u64,
        peers: peers.len() as u32,
        slow: slow.len() as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(selected: &str, peers: &[(&str, Option<f64>)]) -> Option<TtftShadowExplain> {
        let keys: Vec<NodeKey> = peers.iter().map(|(key, _)| NodeKey::from(*key)).collect();
        let peers: Vec<_> = keys
            .iter()
            .zip(peers)
            .map(|(key, (_, ms))| {
                let quality = ms.map(|ms| NodeQuality {
                    ttft_ms: Some(ms),
                    ttft_samples: MIN_TTFT_SAMPLES,
                    ..Default::default()
                });
                (key, quality)
            })
            .collect();
        evaluate(&NodeKey::from(selected), &peers)
    }

    #[test]
    fn a_slow_selection_moves_to_the_first_ranked_node_that_is_not_slow() {
        let peers = [
            ("a", Some(13_000.0)),
            ("b", Some(20_000.0)),
            ("c", Some(6_000.0)),
            ("d", Some(5_000.0)),
            ("e", Some(5_500.0)),
            ("f", Some(5_800.0)),
        ];
        let shadow = eval("a", &peers).unwrap();
        assert_eq!(
            shadow.node, "c",
            "ranking order decides, not the lowest EWMA"
        );
        assert_eq!(shadow.selected_ttft_ms, Some(13_000));
        assert_eq!(shadow.node_ttft_ms, Some(6_000));
        assert_eq!(shadow.median_ttft_ms, 5_900);
        assert_eq!((shadow.peers, shadow.slow), (6, 2));

        assert_eq!(eval("d", &peers).unwrap().node, "d", "not slow, unchanged");
    }

    #[test]
    fn at_most_a_third_is_skipped_and_near_median_is_not_slow() {
        let many_slow = [
            ("a", Some(30_000.0)),
            ("b", Some(20_000.0)),
            ("c", Some(5_000.0)),
            ("d", Some(5_000.0)),
        ];
        let shadow = eval("b", &many_slow).unwrap();
        assert_eq!((shadow.node.as_str(), shadow.slow), ("b", 1));

        let close = [
            ("a", Some(6_000.0)),
            ("b", Some(5_600.0)),
            ("c", Some(5_500.0)),
            ("d", Some(5_400.0)),
        ];
        assert_eq!(eval("a", &close).unwrap().slow, 0);
    }

    #[test]
    fn too_few_samples_record_nothing_and_unsampled_nodes_are_never_slow() {
        let three = [
            ("a", Some(9_000.0)),
            ("b", Some(1.0)),
            ("c", Some(1.0)),
            ("d", None),
        ];
        assert!(eval("a", &three).is_none());

        let new_node = [
            ("n", None),
            ("a", Some(9_000.0)),
            ("b", Some(5_000.0)),
            ("c", Some(5_000.0)),
            ("d", Some(5_000.0)),
        ];
        let kept = eval("n", &new_node).unwrap();
        assert_eq!((kept.node.as_str(), kept.selected_ttft_ms), ("n", None));
        assert_eq!(eval("a", &new_node).unwrap().node, "n");
    }
}
