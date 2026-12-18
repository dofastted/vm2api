use super::GatewayCache;
use dashmap::DashMap;
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone, Debug)]
pub(super) struct L1Entry {
    pub(super) payload: Arc<String>,
    pub(super) expires_at: Option<Instant>,
    pub(super) write_seq: u64,
}

#[derive(Debug)]
pub(super) struct PendingKeyInvalidationSet {
    max_items: usize,
    next_seq: u64,
    entries: HashMap<String, (u64, Vec<String>)>,
    order: VecDeque<String>,
}

impl PendingKeyInvalidationSet {
    pub(super) fn new(max_items: usize) -> Self {
        Self {
            max_items: max_items.max(1),
            next_seq: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn merge_extra(existing: &mut Vec<String>, extra_prefixes: &[&str]) {
        for &p in extra_prefixes {
            let trimmed = p.trim();
            if !trimmed.is_empty() && !existing.iter().any(|cur| cur == trimmed) {
                existing.push(trimmed.to_string());
            }
        }
    }

    pub(super) fn insert(&mut self, key: &str, extra_prefixes: &[&str]) -> (u64, Vec<String>) {
        if key.is_empty() {
            return (0, Vec::new());
        }
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        let seq = self.next_seq;
        if let Some((cur_seq, cur_extra)) = self.entries.get_mut(key) {
            *cur_seq = seq;
            Self::merge_extra(cur_extra, extra_prefixes);
            if let Some(pos) = self.order.iter().position(|k| k == key) {
                self.order.remove(pos);
            }
            self.order.push_back(key.to_string());
            return (seq, Vec::new());
        }

        let mut clean_extra = Vec::new();
        Self::merge_extra(&mut clean_extra, extra_prefixes);
        let mut escalated_prefixes = Vec::new();

        while self.entries.len() >= self.max_items {
            while let Some(front) = self.order.front() {
                if self.entries.contains_key(front) {
                    break;
                }
                self.order.pop_front();
            }
            if let Some(old_key) = self.order.pop_front() {
                if let Some((_, old_extra)) = self.entries.remove(&old_key) {
                    let extra_refs: Vec<&str> = old_extra.iter().map(String::as_str).collect();
                    for p in GatewayCache::effective_key_prefixes(&old_key, &extra_refs) {
                        if !escalated_prefixes.contains(&p) {
                            escalated_prefixes.push(p);
                        }
                    }
                }
            } else {
                break;
            }
        }

        let owned = key.to_string();
        self.entries.insert(owned.clone(), (seq, clean_extra));
        self.order.push_back(owned);
        (seq, escalated_prefixes)
    }

    pub(super) fn get(&self, key: &str) -> Option<(u64, Vec<String>)> {
        self.entries.get(key).cloned()
    }

    pub(super) fn contains(&self, key: &str) -> bool {
        !key.is_empty() && self.entries.contains_key(key)
    }

    pub(super) fn keys_snapshot(&self) -> Vec<(String, Vec<String>)> {
        self.entries
            .iter()
            .map(|(k, (_, ext))| (k.clone(), ext.clone()))
            .collect()
    }

    pub(super) fn remove_if_seq(&mut self, key: &str, expected_seq: u64) -> bool {
        let matches = self
            .entries
            .get(key)
            .is_some_and(|(seq, _)| *seq == expected_seq);
        if !matches {
            return false;
        }
        self.entries.remove(key);
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        true
    }
}

pub(super) struct BoundedKeyWriteSeq {
    max_items: usize,
    next_seq: u64,
    evicted_watermark: u64,
    pub(super) entries: HashMap<String, u64>,
    pub(super) order: VecDeque<(String, u64)>,
}

impl BoundedKeyWriteSeq {
    pub(super) fn new(max_items: usize) -> Self {
        Self {
            max_items: max_items.max(64),
            next_seq: 0,
            evicted_watermark: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub(super) fn record(&mut self, key: &str) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        self.entries.insert(key.to_string(), seq);
        self.order.push_back((key.to_string(), seq));
        while self.entries.len() > self.max_items {
            let Some((old_k, old_s)) = self.order.pop_front() else {
                break;
            };
            if self.entries.get(&old_k).copied() == Some(old_s) {
                self.entries.remove(&old_k);
                self.evicted_watermark = self.evicted_watermark.max(old_s);
            }
        }
        if self.order.len() > self.max_items.saturating_mul(2) {
            let entries = &self.entries;
            self.order
                .retain(|(k, s)| entries.get(k).copied() == Some(*s));
        }
        seq
    }

    pub(super) fn snapshot(&self, key: &str) -> (u64, u64) {
        (self.next_seq, self.entries.get(key).copied().unwrap_or(0))
    }

    pub(super) fn is_unchanged(&self, key: &str, snap_global: u64, snap_key: u64) -> bool {
        let cur = self.entries.get(key).copied().unwrap_or(0);
        if snap_key != 0 {
            cur == snap_key
        } else {
            cur == 0 && self.evicted_watermark <= snap_global
        }
    }
}

pub(super) struct ActiveSetOwnerGuard<'a> {
    pub(super) owners: &'a DashMap<String, u64>,
    pub(super) counts: &'a DashMap<String, usize>,
    pub(super) key_write_seq: &'a Mutex<BoundedKeyWriteSeq>,
    pub(super) key: String,
    pub(super) seq: u64,
    pub(super) counted: bool,
}

impl Drop for ActiveSetOwnerGuard<'_> {
    fn drop(&mut self) {
        let is_owner = self.owners.get(&self.key).is_some_and(|v| *v == self.seq);
        if is_owner {
            self.key_write_seq.lock().record(&self.key);
            self.owners.remove_if(&self.key, |_, v| *v == self.seq);
        }
        if self.counted {
            if let dashmap::mapref::entry::Entry::Occupied(mut occ) =
                self.counts.entry(self.key.clone())
            {
                if *occ.get() <= 1 {
                    occ.remove();
                } else {
                    *occ.get_mut() -= 1;
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct NegEntry {
    pub(super) expires_at: Instant,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct EpochEntry {
    pub(super) confirmed_epoch: u64,
    pub(super) speculative_epoch: Option<u64>,
    pub(super) pending_redis_bump: bool,
    pub(super) pending_bump_seq: u64,
    pub(super) flushed_global_bypass_seq: u64,
    pub(super) synced_at: Option<Instant>,
}

impl EpochEntry {
    pub(super) fn effective_epoch(&self) -> u64 {
        self.speculative_epoch
            .unwrap_or(0)
            .max(self.confirmed_epoch)
    }
}
