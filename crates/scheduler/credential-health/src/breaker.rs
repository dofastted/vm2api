//! Per-platform 1h sliding-window fleet breaker preventing mass mis-quarantine / false bans.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::Platform;

pub const BREAKER_WINDOW_MS: u64 = 3_600_000;
pub const BREAKER_MIN_THRESHOLD: usize = 5;
pub const BREAKER_SAMPLE_CAP: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformBreakerStatus {
    pub platform: Platform,
    pub tripped: bool,
    pub tripped_at_ms: Option<u64>,
    pub incident_count: usize,
    pub threshold: usize,
    pub sample_nodes: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct PlatformBreakerState {
    incidents: HashMap<String, u64>,
    tripped: bool,
    tripped_at_ms: Option<u64>,
    last_threshold: usize,
}

impl PlatformBreakerState {
    fn prune(&mut self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(BREAKER_WINDOW_MS);
        self.incidents.retain(|_, ts| *ts > cutoff);
    }

    fn compute_threshold(total_nodes: usize) -> usize {
        BREAKER_MIN_THRESHOLD.max(total_nodes.div_ceil(10))
    }

    fn status(&self, platform: Platform) -> PlatformBreakerStatus {
        let mut sorted: Vec<(&String, &u64)> = self.incidents.iter().collect();
        sorted.sort_by(|a, b| a.1.cmp(b.1).then_with(|| a.0.cmp(b.0)));
        let sample_nodes = sorted
            .into_iter()
            .take(BREAKER_SAMPLE_CAP)
            .map(|(k, _)| k.clone())
            .collect();
        PlatformBreakerStatus {
            platform,
            tripped: self.tripped,
            tripped_at_ms: self.tripped_at_ms,
            incident_count: self.incidents.len(),
            threshold: self.last_threshold.max(BREAKER_MIN_THRESHOLD),
            sample_nodes,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct FleetBreaker {
    platforms: BTreeMap<Platform, PlatformBreakerState>,
}

impl FleetBreaker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a new quarantine/terminal incident (`AccountBanned` / `CredentialRevoked` / `BanSuspected`).
    /// Does NOT count hydrated history; only live incidents should call this.
    /// Returns `true` if the platform breaker is tripped after recording.
    pub fn record_incident(
        &mut self,
        platform: Platform,
        node_key: &str,
        now_ms: u64,
        total_nodes: usize,
    ) -> bool {
        let state = self.platforms.entry(platform).or_default();
        state.prune(now_ms);
        state.incidents.insert(node_key.to_owned(), now_ms);
        let threshold = PlatformBreakerState::compute_threshold(total_nodes);
        state.last_threshold = threshold;
        if !state.tripped && state.incidents.len() > threshold {
            state.tripped = true;
            state.tripped_at_ms = Some(now_ms);
        }
        state.tripped
    }

    pub fn is_tripped(&self, platform: Platform) -> bool {
        self.platforms.get(&platform).is_some_and(|s| s.tripped)
    }

    /// After recording a 403 escalation, protect the last member of a multi-account
    /// pool even if the platform-wide minimum incident count has not been reached.
    pub fn protect_pool<'a>(
        &mut self,
        platform: Platform,
        node_key: &str,
        members: impl Iterator<Item = &'a str>,
        now_ms: u64,
    ) -> bool {
        let Some(state) = self.platforms.get_mut(&platform) else {
            return false;
        };
        let mut includes_node = false;
        let mut has_peer = false;
        for key in members {
            if key == node_key {
                includes_node = true;
            } else if state.incidents.contains_key(key) {
                has_peer = true;
            } else {
                return false;
            }
        }
        if includes_node && has_peer {
            state.tripped = true;
            state.tripped_at_ms = Some(now_ms);
        }
        state.tripped
    }

    pub fn reset(&mut self, platform: Platform, _now_ms: u64) {
        if let Some(state) = self.platforms.get_mut(&platform) {
            state.tripped = false;
            state.tripped_at_ms = None;
            state.incidents.clear();
        }
    }

    pub fn snapshot(&mut self, now_ms: u64) -> BTreeMap<Platform, PlatformBreakerStatus> {
        let mut out = BTreeMap::new();
        for platform in [Platform::Claude, Platform::Codex, Platform::Gemini] {
            let state = self.platforms.entry(platform).or_default();
            if !state.tripped {
                state.prune(now_ms);
            }
            out.insert(platform, state.status(platform));
        }
        out
    }
}
