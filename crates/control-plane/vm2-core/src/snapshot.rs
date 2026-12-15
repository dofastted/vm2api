//! Configuration snapshots (architecture §4.2): each block is an `ArcSwap` cell readers load without
//! locks; every store carries a generation drawn from one process-wide counter, so a reader can tell
//! which publication it holds. A writer updates the source first (file / PG), then stores the new block,
//! then publishes the invalidation. Backup restore rebuilds every block under one generation
//! ([`Snapshots::begin_generation`]) while traffic is held back.

use arc_swap::ArcSwap;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A published block and the generation it was published under.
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

    /// Lock-free read of the current block.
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

/// Process-wide generation counter.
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

/// The normalized routing.json and where it came from.
#[derive(Debug, Clone)]
pub struct RoutingSnapshot {
    pub doc: Value,
    pub path: PathBuf,
}

/// Blocks owned by vm2-core. Other crates keep their own [`SnapshotCell`]s (users, keys, pools …)
/// and draw generations from [`Snapshots::generations`] so one restore swap shares one number.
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

    /// Publish a new routing block under a fresh generation; returns it.
    pub fn replace_routing(&self, routing: RoutingSnapshot) -> u64 {
        let g = self.generations.next();
        self.routing.store(routing, g);
        g
    }

    /// One generation for a multi-block swap (backup restore): store every rebuilt block with it.
    pub fn begin_generation(&self) -> u64 {
        self.generations.next()
    }
}
