//! Update source first, then store block, then publish invalidation; share one generation for restore swaps.

use arc_swap::ArcSwap;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug)]
pub struct Versioned<T> {
    pub generation: u64,
    pub value: T,
}

pub struct SnapshotCell<T> {
    cell: ArcSwap<Versioned<T>>,
}

impl<T> SnapshotCell<T> {
    pub fn new(value: T, generation: u64) -> Self {
        Self {
            cell: ArcSwap::from_pointee(Versioned { generation, value }),
        }
    }

    pub fn load(&self) -> Arc<Versioned<T>> {
        self.cell.load_full()
    }

    pub fn generation(&self) -> u64 {
        self.cell.load().generation
    }

    pub fn store(&self, value: T, generation: u64) {
        self.cell.store(Arc::new(Versioned { generation, value }));
    }
}

#[derive(Debug, Default)]
pub struct Generations(AtomicU64);

impl Generations {
    pub fn next(&self) -> u64 {
        self.0.fetch_add(1, Ordering::AcqRel) + 1
    }
    pub fn current(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone)]
pub struct RoutingSnapshot {
    pub doc: Value,
    pub path: PathBuf,
}

pub struct Snapshots {
    pub generations: Generations,
    pub routing: SnapshotCell<RoutingSnapshot>,
}

impl Snapshots {
    pub fn new(routing: RoutingSnapshot) -> Self {
        let generations = Generations::default();
        let g = generations.next();
        Self {
            routing: SnapshotCell::new(routing, g),
            generations,
        }
    }

    pub fn begin_generation(&self) -> u64 {
        self.generations.next()
    }
}
