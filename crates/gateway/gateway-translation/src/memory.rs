use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use gateway_ir::{FlatBlock, FlatItem, FlatRole};
use parking_lot::Mutex;
use vm2_jscompat::string;

use crate::config::Mode;
use crate::prompt::{MAX_ANSWER, is_text_slot};

const MAX_LOCAL: usize = 20_000;

#[async_trait]
pub trait SentStore: Send + Sync {
    async fn get(&self, keys: &[String]) -> Vec<Option<String>>;
    async fn put(&self, entries: &[(String, String)]);
}

#[derive(Default)]
struct Local {
    map: HashMap<String, String>,
    order: VecDeque<String>,
}

#[derive(Default)]
pub struct Memory {
    local: Mutex<Local>,
    shared: OnceLock<Arc<dyn SentStore>>,
}

impl Memory {
    pub fn attach(&self, store: Arc<dyn SentStore>) {
        let _ = self.shared.set(store);
    }

    fn keep(&self, entries: &[(String, String)]) {
        let mut local = self.local.lock();
        for (key, text) in entries {
            if local.map.insert(key.clone(), text.clone()).is_none() {
                local.order.push_back(key.clone());
            }
        }
        while local.order.len() > MAX_LOCAL {
            if let Some(oldest) = local.order.pop_front() {
                local.map.remove(&oldest);
            }
        }
    }

    async fn get(&self, keys: &[String]) -> Vec<Option<String>> {
        let mut found: Vec<Option<String>> = {
            let local = self.local.lock();
            keys.iter().map(|key| local.map.get(key).cloned()).collect()
        };
        let missing: Vec<usize> = (0..keys.len()).filter(|&i| found[i].is_none()).collect();
        if let (Some(shared), false) = (self.shared.get(), missing.is_empty()) {
            let wanted: Vec<String> = missing.iter().map(|&i| keys[i].clone()).collect();
            let mut loaded = Vec::new();
            for (&i, text) in missing.iter().zip(shared.get(&wanted).await) {
                if let Some(text) = text {
                    loaded.push((keys[i].clone(), text.clone()));
                    found[i] = Some(text);
                }
            }
            self.keep(&loaded);
        }
        found
    }

    pub async fn recall(&self, items: &mut [FlatItem], slots: &[Slot]) -> Vec<usize> {
        let keys: Vec<String> = slots.iter().map(|slot| slot.key.clone()).collect();
        let mut restored = Vec::new();
        for (slot, text) in slots.iter().zip(self.get(&keys).await) {
            if let (Some(text), Some(place)) = (text, body_mut(&mut items[slot.item])) {
                *place = text;
                restored.push(slot.item);
            }
        }
        restored
    }

    /// Blocks before `turn` sent under another mode; blocks without a record stayed as typed.
    pub async fn sent_elsewhere<'a>(
        &self,
        slots: &'a [Slot],
        mode: Mode,
        done: &[usize],
        turn: usize,
    ) -> Vec<&'a Slot> {
        let open: Vec<&Slot> = slots
            .iter()
            .filter(|slot| slot.item < turn && !done.contains(&slot.item))
            .collect();
        let keys: Vec<String> = open.iter().map(|slot| slot.origin.clone()).collect();
        if keys.is_empty() {
            return Vec::new();
        }
        open.into_iter()
            .zip(self.get(&keys).await)
            .filter(|(_, origin)| origin.as_deref().is_some_and(|o| o != mode.as_str()))
            .map(|(slot, _)| slot)
            .collect()
    }

    pub async fn mark(&self, items: &[FlatItem], slots: &[Slot], mode: Mode, turn: usize) {
        let entries = slots
            .iter()
            .filter(|slot| slot.item >= turn)
            .filter(|slot| matches!(items[slot.item].block, FlatBlock::Text { .. }))
            .map(|slot| (slot.origin.clone(), mode.as_str().to_owned()))
            .collect();
        self.remember(entries).await;
    }

    pub async fn remember(&self, entries: Vec<(String, String)>) {
        if entries.is_empty() {
            return;
        }
        self.keep(&entries);
        if let Some(shared) = self.shared.get() {
            shared.put(&entries).await;
        }
    }
}

pub struct Slot {
    pub item: usize,
    pub key: String,
    origin: String,
}

fn key(kind: &str, place: &str, text: &str) -> String {
    string::sha256_hex(&string::w(&format!("{kind}\0{place}\0{text}")))
}

pub fn body(item: &FlatItem) -> Option<&str> {
    match &item.block {
        FlatBlock::Text { text, .. } if is_text_slot(item) => Some(text),
        FlatBlock::ToolResult { output_text, .. }
            if output_text.starts_with('{') && output_text.len() <= MAX_ANSWER =>
        {
            Some(output_text)
        }
        _ => None,
    }
}

fn body_mut(item: &mut FlatItem) -> Option<&mut String> {
    match &mut item.block {
        FlatBlock::Text { text, .. } => Some(text),
        FlatBlock::ToolResult { output_text, .. } => Some(output_text),
        _ => None,
    }
}

/// Must run before rewriting `items`; keys bind each block to its preceding assistant message.
pub fn slots(items: &[FlatItem], mode: Mode) -> Vec<Slot> {
    let mut out = Vec::new();
    let mut before = String::new();
    let mut digest: Option<String> = None;
    let mut run = 0;
    for (i, item) in items.iter().enumerate() {
        if i > 0 && items[i - 1].role != item.role {
            run = i;
            if item.role == FlatRole::Assistant {
                before.clear();
                digest = None;
            }
        }
        if item.role == FlatRole::Assistant {
            match &item.block {
                FlatBlock::Text { text, .. } => before.push_str(text),
                FlatBlock::ToolCall { call_id, .. } => before.push_str(call_id),
                _ => continue,
            }
            before.push('\0');
            continue;
        }
        if item.role != FlatRole::User {
            continue;
        }
        let Some(text) = body(item) else { continue };
        if mode != Mode::EnZh && text.is_ascii() {
            continue;
        }
        let nth = items[run..i]
            .iter()
            .filter(|other| body(other) == Some(text))
            .count();
        let digest = digest.get_or_insert_with(|| string::sha256_hex(&string::w(&before)));
        let place = format!("{digest}\0{nth}");
        out.push(Slot {
            item: i,
            key: key(mode.as_str(), &place, text),
            origin: key("origin", &place, text),
        });
    }
    out
}
