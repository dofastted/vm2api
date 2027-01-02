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

    /// One answer per key, in order.
    ///
    /// A shared store is the source of truth when attached: plain history records are mutable
    /// (another replica refreshing the wording overwrites the same key), so a local hit must
    /// not shadow what the shared store holds. Local entries only fill records the shared
    /// store lost or cannot serve.
    async fn get(&self, keys: &[String]) -> Vec<Option<String>> {
        let local: Vec<Option<String>> = {
            let local = self.local.lock();
            keys.iter().map(|key| local.map.get(key).cloned()).collect()
        };
        let Some(shared) = self.shared.get() else {
            return local;
        };
        if keys.is_empty() {
            return local;
        }
        let mut updated = Vec::new();
        let mut found = Vec::with_capacity(keys.len());
        for ((key, shared), local) in keys.iter().zip(shared.get(keys).await).zip(local) {
            let text = match shared {
                Some(text) => {
                    if local.as_deref() != Some(text.as_str()) {
                        updated.push((key.clone(), text.clone()));
                    }
                    Some(text)
                }
                None => local,
            };
            found.push(text);
        }
        self.keep(&updated);
        found
    }

    /// Put back what was sent before.
    ///
    /// Reads only: the plain record of the current turn is refreshed by the engine once the
    /// request actually goes out, so a rejected or cancelled attempt cannot replace what
    /// history will replay.
    pub async fn recall(&self, items: &mut [FlatItem], slots: &[Slot]) -> Recall {
        let keys: Vec<String> = slots.iter().map(|slot| slot.key.clone()).collect();
        let mut recall = Recall::default();
        for (slot, text) in slots.iter().zip(self.get(&keys).await) {
            let (Some(text), Some(place)) = (text, body_mut(&mut items[slot.item])) else {
                continue;
            };
            // A record means the block was already handled under these settings.
            recall.done.push(slot.item);
            // Empty is the passthrough sentinel a refresh writes for a block that went out as
            // typed: it supersedes an older translation, and the client's own text stays.
            if text.is_empty() || place.as_str() == text {
                continue;
            }
            *place = text;
            recall.restored.push(slot.item);
        }
        recall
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
    /// Where the record is read: for the current turn this includes the wording settings.
    pub key: String,
    /// The same record without the wording settings, used to keep history continuous.
    pub plain: String,
    /// Address of the direction the block was first sent under, translated or not.
    origin: String,
}

/// What [`Memory::recall`] found: blocks with a record of their own, and blocks whose text it
/// actually put back.
#[derive(Default)]
pub struct Recall {
    /// Blocks with a record under their key. A passthrough record still counts as handled, so it
    /// is not mistaken for a block sent under another direction.
    pub done: Vec<usize>,
    /// Blocks whose body changed to the recorded text.
    pub restored: Vec<usize>,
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

/// Every block of the conversation that may have a record. Read before anything is rewritten.
///
/// A block of the current turn (from `turn` on) is addressed by the wording settings in force
/// as well as by the direction: after the operator changes `zh_style` or `custom_prompt`, an
/// identical turn must ask the provider again instead of reusing the old wording. Blocks before
/// `turn` keep their plain key: the conversation must stay with the bytes they were sent as,
/// whatever the setting has become.
pub fn slots(items: &[FlatItem], mode: Mode, turn: usize, scope: &str) -> Vec<Slot> {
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
        // Nothing but English in it: only `en-zh` and `zh-zh` look at ASCII text, and the
        // rewrite skips it because there is no Chinese to rewrite.
        if mode != Mode::EnZh && text.is_ascii() {
            continue;
        }
        let nth = items[run..i]
            .iter()
            .filter(|other| body(other) == Some(text))
            .count();
        let digest = digest.get_or_insert_with(|| string::sha256_hex(&string::w(&before)));
        let place = format!("{digest}\0{nth}");
        // `scope` only enters the key of the current turn; the `\0` keeps it from running
        // into the place digest.
        let kind = if i < turn {
            mode.as_str().to_owned()
        } else {
            format!("{}\0{scope}", mode.as_str())
        };
        let plain = key(mode.as_str(), &place, text);
        out.push(Slot {
            item: i,
            key: key(&kind, &place, text),
            plain,
            origin: key("origin", &place, text),
        });
    }
    out
}
