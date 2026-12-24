//! What each translated block was sent as.
//!
//! The client replays its history as the user typed it. A turn that went out translated would
//! return in the source language on the next request: the prompt cache is lost from that turn on,
//! and the model sees a conversation it never had. The gateway therefore keeps the text it sent
//! and puts it back. A block without a record went out as typed and stays as typed.
//!
//! A record is addressed by the direction, the original text and the assistant message before it,
//! so an equal prompt elsewhere in the conversation has a record of its own.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use gateway_ir::{FlatBlock, FlatItem, FlatRole};
use parking_lot::Mutex;
use vm2_jscompat::string;

use crate::config::Mode;
use crate::prompt::{MAX_ANSWER, is_text_slot};

/// Records kept in the process, whatever the shared store does.
const MAX_LOCAL: usize = 20_000;

/// The store that outlives the process. It may lose records: a lost one only costs cache.
#[async_trait]
pub trait SentStore: Send + Sync {
    /// One answer per key, in order.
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

    /// Put back what was sent before; the indices of the restored items.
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

    /// The blocks before `turn` that have no record in `mode` and were sent under another one:
    /// the conversation came from an account with another rule, whose prompt cache is of no use
    /// here. Any other block without a record was sent as typed, and has to stay that way.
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

    /// Record under which direction the prompts of the current turn go out.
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

/// A user block that may have been translated, and the address of its record.
pub struct Slot {
    pub item: usize,
    pub key: String,
    /// Address of the direction the block was first sent under, translated or not.
    origin: String,
}

fn key(kind: &str, place: &str, text: &str) -> String {
    string::sha256_hex(&string::w(&format!("{kind}\0{place}\0{text}")))
}

/// The text of a block the plugin may rewrite: a prompt, or a typed answer inside a tool result.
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

/// Every block of the conversation that may have a record. Read before anything is rewritten.
pub fn slots(items: &[FlatItem], mode: Mode) -> Vec<Slot> {
    let mut out = Vec::new();
    // The assistant message before the current run, and where the run starts.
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
        // Nothing but English in it: only `en-zh` translates that.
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
