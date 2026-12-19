use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Debug)]
struct Model {
    used: [Option<f64>; 2],
    reset: [Option<u64>; 2],
    account: Option<&'static str>,
    version: u64,
}
impl Model {
    fn new() -> Self {
        Self {
            used: [None; 2],
            reset: [None; 2],
            account: Some("fake-a"),
            version: 1,
        }
    }
    fn frame(
        &mut self,
        at: u64,
        pct: Option<f64>,
        reset: Option<u64>,
        account: Option<&'static str>,
        version: u64,
    ) {
        if account != self.account || version != self.version {
            return;
        }
        if let Some(p) = pct {
            if self.used[0].is_none_or(|_| at >= CLOCK_T0) {
                self.used[0] = Some(p)
            }
        }
        if let Some(r) = reset {
            self.reset[0] = Some(r)
        }
    }
    fn gate(&self) -> bool {
        self.used.into_iter().flatten().any(|v| v >= 100.0)
            || self.reset.into_iter().flatten().any(|r| r <= CLOCK_T0)
    }
}

#[test]
fn generated_model_segments_are_free_to_interleave() {
    let mut m = Model::new();
    let mut seed = AtomicU64::new(4703);
    for _ in 0..128 {
        let n = (seed.fetch_add(1, Ordering::Relaxed) % 7) as usize;
        for i in 0..n {
            let at = CLOCK_T0 + i as u64 * 1000;
            let pct = Some((seed.fetch_add(1, Ordering::Relaxed) % 101) as f64);
            let reset = (seed.fetch_add(1, Ordering::Relaxed) % 2 == 0).then_some(at + 3_600_000);
            m.frame(at, pct, reset, Some("fake-a"), 1);
        }
        assert_eq!(
            m.gate(),
            m.used.into_iter().flatten().any(|v| v >= 100.0)
                || m.reset.into_iter().flatten().any(|r| r <= CLOCK_T0)
        );
    }
}
