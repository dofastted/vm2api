//! Global ranking invariant: `restricted_band` (0 < 1 < 2) -> `member_role` (Active < Standby) -> `effective_weight_tier` DESC.
//! Intra-tier strategies (idle_first, cache_first, machine_sticky, load, SWRR) never invert this partition.

use crate::admission::AdmittedCandidate;
use crate::idle_first::Occupancy;
use crate::node_state::NodeMetricsSnapshot;
use dashmap::DashMap;
use parking_lot::Mutex;
use scheduler_proto::{
    DecisionExplain, IntraTierStrategy, MemberRole, NodeKey, OrderEntry, PoolConfig, PoolId,
    RestrictReason,
};
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct TierBucketKey {
    pub pool_id: PoolId,
    pub role_ord: u8,
    pub weight_tier: u16,
}

#[derive(Clone, Debug, Default)]
pub struct SwrrRound {
    pub currents: HashMap<NodeKey, i64>,
    pub last_picked: Option<NodeKey>,
    pub last_total_weight: i64,
}

#[inline]
pub fn role_ordinal(role: MemberRole) -> u8 {
    match role {
        MemberRole::Active => 0,
        MemberRole::Standby => 1,
    }
}

#[inline]
pub fn health_sub_bucket_with_quota(metrics: &NodeMetricsSnapshot, quota_restricted: bool) -> u8 {
    if metrics.sink_seq > 0 {
        2
    } else if quota_restricted {
        1
    } else {
        0
    }
}

#[inline]
pub fn candidate_sub_bucket(cand: &AdmittedCandidate<'_>) -> u8 {
    health_sub_bucket_with_quota(
        &cand.metrics,
        cand.restrict_reasons
            .contains(&RestrictReason::QuotaGateReached),
    )
}

#[inline]
fn soonest_reset_tiebreak(sa: &NodeMetricsSnapshot, sb: &NodeMetricsSnapshot) -> Ordering {
    if sa.quota_headroom_bps() >= 1_500 && sb.quota_headroom_bps() >= 1_500 {
        match (sa.soonest_reset_at_ms, sb.soonest_reset_at_ms) {
            (Some(ra), Some(rb)) => ra.cmp(&rb),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    } else {
        Ordering::Equal
    }
}

pub(crate) fn apply_quota_weights(pool: &PoolConfig, candidates: &mut [AdmittedCandidate<'_>]) {
    if pool.intra_tier_strategy != IntraTierStrategy::QuotaBalanced {
        return;
    }
    let bucket = |c: &AdmittedCandidate<'_>| (role_ordinal(c.member_role), c.effective_weight_tier);
    let mut samples = BTreeMap::<_, Vec<u32>>::new();
    for c in candidates
        .iter()
        .filter(|c| c.restricted_band == 0 && !c.metrics.quota_observed)
    {
        samples.entry(bucket(c)).or_default();
    }
    if !samples.is_empty() {
        for c in candidates
            .iter()
            .filter(|c| c.restricted_band == 0 && c.metrics.quota_observed)
        {
            if let Some(values) = samples.get_mut(&bucket(c)) {
                values.push(c.metrics.quota_headroom_bps());
            }
        }
        for values in samples.values_mut() {
            values.sort_unstable();
        }
    }
    for c in candidates.iter_mut().filter(|c| c.restricted_band == 0) {
        let remaining = if c.metrics.quota_observed {
            c.metrics.quota_headroom_bps()
        } else {
            let values = &samples[&bucket(c)];
            let n = values.len();
            if n == 0 {
                10_000
            } else {
                (values[(n - 1) / 2] + values[n / 2]) / 2
            }
        };
        let factor = (remaining * remaining / 10_000).max(500);
        c.sub_weight = ((c.sub_weight.max(1) * factor + 5_000) / 10_000).max(1);
    }
}

pub fn rank_candidates_with_context<'a, 'b>(
    pool: &PoolConfig,
    eligible: &[&'a AdmittedCandidate<'b>],
    swrr_states: &DashMap<TierBucketKey, Mutex<SwrrRound>>,
    machine_home: Option<&NodeKey>,
    occupancy: &Occupancy,
    mut explain: Option<&mut DecisionExplain>,
) -> Vec<&'a AdmittedCandidate<'b>> {
    let strategy = pool.intra_tier_strategy.canonical();

    let mut buckets: BTreeMap<(u8, u8, Reverse<u16>), Vec<&'a AdmittedCandidate<'b>>> =
        BTreeMap::new();
    for &c in eligible {
        buckets
            .entry((
                c.restricted_band,
                role_ordinal(c.member_role),
                Reverse(c.effective_weight_tier),
            ))
            .or_default()
            .push(c);
    }

    let mut result = Vec::with_capacity(eligible.len());
    for ((band, role_ord, Reverse(tier)), mut group) in buckets {
        group.sort_by(|a, b| {
            let probe_ord = b.is_ban_probe.cmp(&a.is_ban_probe);
            if probe_ord != Ordering::Equal {
                return probe_ord;
            }
            let sa = &a.metrics;
            let sb = &b.metrics;

            if band == 1 {
                let ba = candidate_sub_bucket(a);
                let bb = candidate_sub_bucket(b);
                return ba
                    .cmp(&bb)
                    .then_with(|| {
                        if ba == 2 {
                            sa.sink_seq.cmp(&sb.sink_seq)
                        } else {
                            Ordering::Equal
                        }
                    })
                    .then_with(|| sb.has_free_slot().cmp(&sa.has_free_slot()))
                    .then_with(|| {
                        sa.weighted_load_score(a.sub_weight)
                            .cmp(&sb.weighted_load_score(b.sub_weight))
                    })
                    .then_with(|| sb.quota_headroom_bps().cmp(&sa.quota_headroom_bps()))
                    .then_with(|| a.member_order.cmp(&b.member_order))
                    .then_with(|| a.node_key.cmp(&b.node_key));
            }

            if band >= 2 {
                let ua = a.restriction_until_ms.unwrap_or(u64::MAX);
                let ub = b.restriction_until_ms.unwrap_or(u64::MAX);
                return b
                    .waitable_seats
                    .cmp(&a.waitable_seats)
                    .then_with(|| ua.cmp(&ub))
                    .then_with(|| sa.sink_seq.cmp(&sb.sink_seq))
                    .then_with(|| a.member_order.cmp(&b.member_order))
                    .then_with(|| a.node_key.cmp(&b.node_key));
            }

            let timeout_sink_ord = (sa.sink_seq > 0)
                .cmp(&(sb.sink_seq > 0))
                .then_with(|| sa.sink_seq.cmp(&sb.sink_seq));
            let seat_avail_ord = sb.has_free_seat().cmp(&sa.has_free_seat()).then_with(|| {
                if !sa.has_free_seat() && !sb.has_free_seat() {
                    (sa.oldest_idle_held_ms == 0).cmp(&(sb.oldest_idle_held_ms == 0))
                } else {
                    Ordering::Equal
                }
            });
            let lru_idle_ord = if !sa.has_free_seat() && !sb.has_free_seat() {
                sa.oldest_idle_held_ms.cmp(&sb.oldest_idle_held_ms)
            } else {
                Ordering::Equal
            };
            match strategy {
                IntraTierStrategy::Balanced
                | IntraTierStrategy::QuotaBalanced
                | IntraTierStrategy::LeastInflightSwrr => sb
                    .has_free_slot()
                    .cmp(&sa.has_free_slot())
                    .then(timeout_sink_ord)
                    .then(seat_avail_ord)
                    .then_with(|| {
                        sa.weighted_load_score(a.sub_weight)
                            .cmp(&sb.weighted_load_score(b.sub_weight))
                    })
                    .then(lru_idle_ord)
                    .then_with(|| soonest_reset_tiebreak(sa, sb))
                    .then_with(|| sb.quota_headroom_bps().cmp(&sa.quota_headroom_bps()))
                    .then_with(|| a.member_order.cmp(&b.member_order))
                    .then_with(|| a.node_key.cmp(&b.node_key)),
                IntraTierStrategy::Fill => sb
                    .has_free_slot()
                    .cmp(&sa.has_free_slot())
                    .then(timeout_sink_ord)
                    .then(seat_avail_ord)
                    .then(lru_idle_ord)
                    .then_with(|| b.sub_weight.cmp(&a.sub_weight))
                    .then_with(|| sb.load_ratio_bps().cmp(&sa.load_ratio_bps()))
                    .then_with(|| soonest_reset_tiebreak(sa, sb))
                    .then_with(|| sb.quota_headroom_bps().cmp(&sa.quota_headroom_bps()))
                    .then_with(|| a.member_order.cmp(&b.member_order))
                    .then_with(|| a.node_key.cmp(&b.node_key)),
                IntraTierStrategy::CacheFirst => {
                    let home_a = machine_home.is_some_and(|hk| *hk == a.node_key);
                    let home_b = machine_home.is_some_and(|hk| *hk == b.node_key);
                    let occ_a = occupancy.is_occupied(&a.node_key);
                    let occ_b = occupancy.is_occupied(&b.node_key);
                    sb.has_free_slot()
                        .cmp(&sa.has_free_slot())
                        .then(timeout_sink_ord)
                        .then(seat_avail_ord)
                        .then(lru_idle_ord)
                        .then_with(|| home_b.cmp(&home_a))
                        .then_with(|| occ_a.cmp(&occ_b))
                        .then_with(|| {
                            sa.weighted_load_score(a.sub_weight)
                                .cmp(&sb.weighted_load_score(b.sub_weight))
                        })
                        .then_with(|| soonest_reset_tiebreak(sa, sb))
                        .then_with(|| sb.quota_headroom_bps().cmp(&sa.quota_headroom_bps()))
                        .then_with(|| a.member_order.cmp(&b.member_order))
                        .then_with(|| a.node_key.cmp(&b.node_key))
                }
                IntraTierStrategy::Ordered => sb
                    .has_free_slot()
                    .cmp(&sa.has_free_slot())
                    .then(timeout_sink_ord)
                    .then(seat_avail_ord)
                    .then(lru_idle_ord)
                    .then_with(|| a.member_order.cmp(&b.member_order))
                    .then_with(|| a.node_key.cmp(&b.node_key)),
            }
        });

        if band == 0 && (strategy.is_balanced() || strategy == IntraTierStrategy::CacheFirst) {
            let front_len = eligible_swrr_prefix_len(&group, strategy, machine_home, occupancy);
            if front_len > 1 {
                sort_swrr_prefix(
                    &pool.id,
                    role_ord,
                    tier,
                    &mut group[..front_len],
                    swrr_states,
                );
            }
        }

        result.extend(group);
    }

    if let Some(exp) = explain.as_mut() {
        exp.order = result
            .iter()
            .map(|c| {
                let m = &c.metrics;
                OrderEntry {
                    node: c.node_key.clone(),
                    tier: c.effective_weight_tier,
                    sub_weight: c.sub_weight,
                    sub_bucket: candidate_sub_bucket(c),
                    in_flight: m.in_flight,
                    max_conc: m.max_concurrency,
                    account_in_flight: m.account_in_flight,
                    account_max_conc: m.account_max_concurrency,
                    active_sessions: m.active_sessions,
                    max_sessions: m.max_sessions,
                    sunk: m.sink_seq > 0,
                }
            })
            .collect();
    }

    result
}

pub fn eligible_swrr_prefix_len(
    group: &[&AdmittedCandidate<'_>],
    strategy: IntraTierStrategy,
    machine_home: Option<&NodeKey>,
    occupancy: &Occupancy,
) -> usize {
    let Some(first) = group.first() else {
        return 0;
    };
    if first.restricted_band != 0 || !first.metrics.has_free_seat() {
        return 0;
    }
    if first.is_ban_probe {
        return 1;
    }
    if strategy == IntraTierStrategy::CacheFirst
        && machine_home.is_some_and(|hk| *hk == first.node_key)
    {
        return 1;
    }
    let load_score = |c: &AdmittedCandidate<'_>| c.metrics.weighted_load_score(c.sub_weight);
    let first_wload = load_score(first);
    let first_sunk = first.metrics.sink_seq > 0;
    let first_occ =
        strategy == IntraTierStrategy::CacheFirst && occupancy.is_occupied(&first.node_key);

    let mut len = 1;
    for cand in &group[1..] {
        if cand.restricted_band != 0 || !cand.metrics.has_free_seat() {
            break;
        }
        if (cand.metrics.sink_seq > 0) != first_sunk {
            break;
        }
        if strategy == IntraTierStrategy::CacheFirst
            && occupancy.is_occupied(&cand.node_key) != first_occ
        {
            break;
        }
        if load_score(cand) == first_wload {
            len += 1;
        } else {
            break;
        }
    }
    len
}

/// Seed newly joined nodes to the existing peer SWRR median so newcomers don't absorb all fresh sessions.
fn peer_swrr_baseline<'a>(round: &SwrrRound, peer_keys: impl Iterator<Item = &'a NodeKey>) -> i64 {
    let mut existing: Vec<i64> = peer_keys
        .filter_map(|k| round.currents.get(k).copied())
        .collect();
    if existing.is_empty() {
        return 0;
    }
    existing.sort_unstable();
    let mid = existing.len() / 2;
    if existing.len() % 2 == 1 {
        existing[mid]
    } else {
        let a = existing[mid - 1];
        let b = existing[mid];
        a + (b - a) / 2
    }
}

fn sort_swrr_prefix(
    pool_id: &PoolId,
    role_ord: u8,
    tier: u16,
    prefix: &mut [&AdmittedCandidate<'_>],
    swrr_states: &DashMap<TierBucketKey, Mutex<SwrrRound>>,
) {
    if prefix.len() <= 1 {
        return;
    }
    let key = TierBucketKey {
        pool_id: pool_id.clone(),
        role_ord,
        weight_tier: tier,
    };

    let guard = swrr_states.get(&key);
    let round_opt = guard.as_ref().map(|entry| entry.lock());
    let baseline = round_opt
        .as_ref()
        .map(|r| peer_swrr_baseline(r, prefix.iter().map(|c| &c.node_key)))
        .unwrap_or(0);

    let mut scored: Vec<(usize, i64)> = prefix
        .iter()
        .enumerate()
        .map(|(idx, cand)| {
            let cur = round_opt
                .as_ref()
                .and_then(|r| r.currents.get(&cand.node_key).copied())
                .unwrap_or(baseline);
            let eff_w = cand.sub_weight.max(1) as i64;
            (idx, cur.saturating_add(eff_w))
        })
        .collect();
    drop(round_opt);
    drop(guard);

    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let orig: Vec<&AdmittedCandidate<'_>> = prefix.to_vec();
    for (out_idx, (src_idx, _)) in scored.into_iter().enumerate() {
        prefix[out_idx] = orig[src_idx];
    }
}

pub(crate) struct PendingPick<'a>(&'a AtomicU32);

impl Drop for PendingPick<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, AtomicOrdering::Release);
    }
}

/// Publish balanced pick before async authorization; never hold the bucket lock across capacity check or I/O.
pub(crate) fn mark_balanced_pick<'a>(
    pool: &PoolConfig,
    peers: &mut [&'a AdmittedCandidate<'_>],
    states: &DashMap<TierBucketKey, Mutex<SwrrRound>>,
) -> Option<PendingPick<'a>> {
    let first = *peers.first()?;
    if first.restricted_band != 0 || first.is_ban_probe || !first.metrics.has_free_seat() {
        return None;
    }
    let key = TierBucketKey {
        pool_id: pool.id.clone(),
        role_ord: role_ordinal(first.member_role),
        weight_tier: first.effective_weight_tier,
    };
    let bucket = states
        .get(&key)
        .unwrap_or_else(|| states.entry(key).or_default().downgrade());
    let _round = bucket.lock();
    let mut pos = 0;
    let mut best = u64::MAX;
    for (i, c) in peers.iter().enumerate() {
        if !c.metrics.has_free_seat() || c.metrics.sink_seq != first.metrics.sink_seq {
            break;
        }
        let mut metrics = c.metrics;
        if let Some(rt) = &c.node_rt {
            let pending = rt.pending_balanced.load(AtomicOrdering::Acquire);
            let (local, external, ..) = rt.fast.load_packed();
            metrics.in_flight = (u32::from(local) + u32::from(external)).saturating_add(pending);
        }
        let score = metrics.weighted_load_score(c.sub_weight);
        if score < best {
            pos = i;
            best = score;
            if best == 0 {
                break;
            }
        }
    }
    peers[..=pos].rotate_right(1);
    let pending = &peers[0].node_rt.as_ref()?.pending_balanced;
    pending.fetch_add(1, AtomicOrdering::Relaxed);
    Some(PendingPick(pending))
}

pub fn commit_swrr_pick(
    pool: &PoolConfig,
    picked: &AdmittedCandidate<'_>,
    all_admitted: &[AdmittedCandidate<'_>],
    swrr_states: &DashMap<TierBucketKey, Mutex<SwrrRound>>,
) {
    let strategy = pool.intra_tier_strategy.canonical();
    if !strategy.is_balanced() && strategy != IntraTierStrategy::CacheFirst {
        return;
    }
    if picked.restricted_band != 0 {
        return;
    }
    let role_ord = role_ordinal(picked.member_role);
    let tier = picked.effective_weight_tier;

    let mut peer_count = 0usize;
    let mut total_weight = 0i64;
    for c in all_admitted {
        let is_picked = c.node_key == picked.node_key;
        if role_ordinal(c.member_role) == role_ord
            && c.effective_weight_tier == tier
            && (is_picked || (c.restricted_band == 0 && c.metrics.has_free_slot()))
        {
            peer_count += 1;
            total_weight += c.sub_weight.max(1) as i64;
        }
    }
    if peer_count <= 1 {
        return;
    }
    let total_weight = total_weight.max(1);
    let max_credit = total_weight;

    let key = TierBucketKey {
        pool_id: pool.id.clone(),
        role_ord,
        weight_tier: tier,
    };

    let apply = |round: &mut SwrrRound| {
        let baseline = peer_swrr_baseline(
            round,
            all_admitted
                .iter()
                .filter(|cand| {
                    let is_picked = cand.node_key == picked.node_key;
                    role_ordinal(cand.member_role) == role_ord
                        && cand.effective_weight_tier == tier
                        && (is_picked
                            || (cand.restricted_band == 0 && cand.metrics.has_free_slot()))
                })
                .map(|cand| &cand.node_key),
        );
        for cand in all_admitted {
            let is_picked = cand.node_key == picked.node_key;
            if role_ordinal(cand.member_role) == role_ord
                && cand.effective_weight_tier == tier
                && (is_picked || (cand.restricted_band == 0 && cand.metrics.has_free_slot()))
            {
                let cur = round
                    .currents
                    .entry(cand.node_key.clone())
                    .or_insert(baseline);
                *cur = cur.saturating_add(cand.sub_weight.max(1) as i64);
                if !is_picked || strategy != IntraTierStrategy::QuotaBalanced {
                    *cur = (*cur).clamp(-max_credit, max_credit);
                }
            }
        }
        let picked_cur = round
            .currents
            .entry(picked.node_key.clone())
            .or_insert(baseline);
        *picked_cur = picked_cur
            .saturating_sub(total_weight)
            .clamp(-max_credit, max_credit);

        round.last_picked = Some(picked.node_key.clone());
        round.last_total_weight = total_weight;
    };

    if let Some(entry) = swrr_states.get(&key) {
        let mut round = entry.lock();
        apply(&mut round);
        return;
    }
    let entry = swrr_states
        .entry(key)
        .or_insert_with(|| Mutex::new(SwrrRound::default()));
    let mut round = entry.lock();
    apply(&mut round);
}

pub fn compensate_swrr_for_sticky(
    pool: &PoolConfig,
    kept: &AdmittedCandidate<'_>,
    all_admitted: &[AdmittedCandidate<'_>],
    swrr_states: &DashMap<TierBucketKey, Mutex<SwrrRound>>,
) {
    let strategy = pool.intra_tier_strategy.canonical();
    if !matches!(
        strategy,
        IntraTierStrategy::Balanced | IntraTierStrategy::CacheFirst
    ) {
        return;
    }
    if kept.restricted_band != 0 {
        return;
    }
    let role_ord = role_ordinal(kept.member_role);
    let tier = kept.effective_weight_tier;

    let mut peer_count = 0usize;
    let mut tier_total = 0i64;
    for c in all_admitted {
        let is_kept = c.node_key == kept.node_key;
        if role_ordinal(c.member_role) == role_ord
            && c.effective_weight_tier == tier
            && (is_kept || (c.restricted_band == 0 && c.metrics.has_free_slot()))
        {
            peer_count += 1;
            tier_total += c.sub_weight.max(1) as i64;
        }
    }
    if peer_count <= 1 {
        return;
    }
    let tier_total = tier_total.max(1);
    let kept_weight = kept.sub_weight.max(1) as i64;
    let net_debit = tier_total.saturating_sub(kept_weight).max(1);
    let min_credit = -(tier_total.saturating_mul(2));

    let key = TierBucketKey {
        pool_id: pool.id.clone(),
        role_ord,
        weight_tier: tier,
    };

    let apply = |round: &mut SwrrRound| {
        // Debit only `kept` (clamped) without crediting peers or refunding `last_picked`:
        // preserves relative SWRR order across peers without ceiling compression.
        let baseline = peer_swrr_baseline(
            round,
            all_admitted
                .iter()
                .filter(|c| {
                    let is_kept = c.node_key == kept.node_key;
                    role_ordinal(c.member_role) == role_ord
                        && c.effective_weight_tier == tier
                        && (is_kept || (c.restricted_band == 0 && c.metrics.has_free_slot()))
                })
                .map(|c| &c.node_key),
        );
        let kept_cur = round
            .currents
            .entry(kept.node_key.clone())
            .or_insert(baseline);
        *kept_cur = kept_cur.saturating_sub(net_debit).max(min_credit);
    };

    if let Some(entry) = swrr_states.get(&key) {
        let mut round = entry.lock();
        apply(&mut round);
        return;
    }
    let entry = swrr_states
        .entry(key)
        .or_insert_with(|| Mutex::new(SwrrRound::default()));
    let mut round = entry.lock();
    apply(&mut round);
}
