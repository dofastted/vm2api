use super::*;
use scheduler_proto::{NodeType, PoolMemberConfig};
use std::hint::black_box;
use std::time::Instant;

fn fixture(n: usize, reverse: bool) -> IndexedSnapshot {
    let runtimes = DashMap::new();
    let members = (0..n)
        .map(|i| {
            let key = CompactString::from(format!("claude_vm:{i}"));
            if i % 3 != 0 {
                runtimes.insert(key.clone(), Arc::new(NodeRuntimeState::new()));
            }
            PoolMemberConfig {
                node_key: key,
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::from(i.to_string()),
                enabled: i % 5 != 0,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: if reverse { (n - i) as i32 } else { i as i32 },
            }
        })
        .collect();
    let pool = PoolConfig {
        id: "p".into(),
        members,
        ..Default::default()
    };
    IndexedSnapshot::from_config_with_nodes(
        ConfigSnapshot {
            pools: vec![pool],
            ..Default::default()
        },
        &runtimes,
    )
}

fn scan(pool: &CompiledPool, i: usize) -> Option<&CompiledMember> {
    pool.ranked.members.iter().find(|m| m.member_idx == i)
}

#[test]
fn config_order_and_rank_order_share_exactly_the_same_members() {
    for n in [0, 1, 2, 17, 257] {
        for reverse in [false, true] {
            let snap = fixture(n, reverse);
            assert!(snap.compiled_pool("missing").is_none());
            let pool = snap.compiled_pool("p").unwrap();
            assert_eq!(pool.positions.is_empty(), !reverse || n < 2);
            assert!(pool.member(n).is_none());
            assert!(pool.member(usize::MAX).is_none());
            for i in 0..n {
                let member = pool.member(i).unwrap();
                assert!(std::ptr::eq(member, scan(pool, i).unwrap()));
                assert_eq!(member.node_rt.is_some(), i % 3 != 0);
                let ranked = snap.get_pool_compiled("p").unwrap();
                assert_eq!(
                    ranked.members[i].member_idx,
                    if reverse { n - 1 - i } else { i }
                );
            }
        }
    }
}

#[test]
#[ignore = "fixed work comparison, run alone with optimized scheduler-core"]
fn measure_member_lookup() {
    // Only compare the lookup and Arc clone, excluding snapshot construction.
    fn measure(
        pool: &CompiledPool,
        rounds: usize,
        lookup: impl Fn(&CompiledPool, usize) -> Option<&CompiledMember>,
    ) -> f64 {
        let n = pool.ranked.members.len();
        let start = Instant::now();
        for _ in 0..rounds {
            for i in 0..n {
                let member = lookup(black_box(pool), black_box(i)).unwrap();
                black_box(member.node_rt.clone());
            }
        }
        start.elapsed().as_nanos() as f64 / (n * rounds) as f64
    }
    for n in [2_usize, 64, 256, 1024] {
        let snap = fixture(n, true);
        let pool = snap.compiled_pool("p").unwrap();
        for i in 0..n {
            assert!(std::ptr::eq(
                pool.member(i).unwrap(),
                scan(pool, i).unwrap()
            ));
        }
        let rounds = (8_388_608 / (n * n)).clamp(32, 65_536);
        measure(pool, rounds, scan);
        measure(pool, rounds, CompiledPool::member);
        for pair in 0..8 {
            let old = || measure(pool, rounds, scan);
            let new = || measure(pool, rounds, CompiledPool::member);
            let (before, after) = if pair % 2 == 0 {
                (old(), new())
            } else {
                let after = new();
                (old(), after)
            };
            eprintln!(
                "INDEX n={n} pair={pair} rounds={rounds} scan_ns={before:.3} indexed_ns={after:.3}"
            );
        }
    }
}
