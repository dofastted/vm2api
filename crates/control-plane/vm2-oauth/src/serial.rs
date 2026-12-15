//! Per-slot serialization of credential operations (`withCredentialRefreshLock`'s local chain,
//! oauth-credentials.mjs:121). Queue semantics like Node: later callers wait, nobody is refused.
//!
//! vm2-slot can route these through its slot actor by implementing [`SlotSerial`]; [`KeyedSerializer`] is the
//! in-process default.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::OwnedMutexGuard;

/// A held per-slot turn; the next caller runs when it is dropped.
pub trait SerialTurn: Send {}

#[async_trait]
pub trait SlotSerial: Send + Sync {
    async fn acquire(&self, slot_key: &str) -> Box<dyn SerialTurn>;
}

#[derive(Default)]
pub struct KeyedSerializer {
    slots: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

struct Turn {
    _guard: OwnedMutexGuard<()>,
    key: String,
    slots: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl SerialTurn for Turn {}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut map = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        // Map + this guard's Arc = 2: nobody else is queued, forget the slot.
        if map
            .get(&self.key)
            .is_some_and(|m| Arc::strong_count(m) <= 2)
        {
            map.remove(&self.key);
        }
    }
}

impl KeyedSerializer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.slots.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
impl SlotSerial for KeyedSerializer {
    async fn acquire(&self, slot_key: &str) -> Box<dyn SerialTurn> {
        let lock = {
            let mut map = self.slots.lock().unwrap_or_else(|p| p.into_inner());
            Arc::clone(map.entry(slot_key.to_string()).or_default())
        };
        let guard = lock.lock_owned().await;
        Box::new(Turn {
            _guard: guard,
            key: slot_key.to_string(),
            slots: Arc::clone(&self.slots),
        })
    }
}
