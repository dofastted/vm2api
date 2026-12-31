use std::sync::Arc;

use bytes::Bytes;
use gateway_ir::{CollectedFlatResponse, FlatBlock, FlatStopReason, FlatStreamEvent, SealedBlob};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::codex_ws::CancelToken;
use crate::prompt_translation::ReplyInjection;

const MAX_BLOCK: usize = 512 * 1024;

async fn translate(reply: &dyn ReplyInjection, text: &str, cancelled: bool) -> String {
    if text.is_empty() || text.len() >= MAX_BLOCK || cancelled {
        return String::new();
    }
    reply.translate(text, cancelled).await
}

pub(crate) async fn suffix(reply: &dyn ReplyInjection, text: &str, cancelled: bool) -> String {
    let translated = translate(reply, text, cancelled).await;
    if translated.is_empty() {
        return translated;
    }
    reply.segment(text, &translated)
}

pub(crate) async fn translate_collected(
    response: &mut CollectedFlatResponse,
    reply: &dyn ReplyInjection,
    cancelled: bool,
) {
    let echo = reply.echo();
    let model_blocks_start = usize::from(!echo.is_empty());
    if !echo.is_empty() {
        response.blocks.insert(0, FlatBlock::text(echo));
        response.text_citations = std::mem::take(&mut response.text_citations)
            .into_iter()
            .map(|(k, v)| (k + 1, v))
            .collect();
        response.reasoning_item_ids = std::mem::take(&mut response.reasoning_item_ids)
            .into_iter()
            .map(|(k, v)| (k + 1, v))
            .collect();
        response.tool_namespaces = std::mem::take(&mut response.tool_namespaces)
            .into_iter()
            .map(|(k, v)| (k + 1, v))
            .collect();
        response.custom_tool_blocks = std::mem::take(&mut response.custom_tool_blocks)
            .into_iter()
            .map(|k| k + 1)
            .collect();
    }
    if reply.final_only() {
        if response.stop_reason != FlatStopReason::EndTurn {
            return;
        }
        let mut turn = FinalTurn::default();
        let mut shown = String::new();
        for (position, block) in response.blocks.iter().enumerate().skip(model_blocks_start) {
            match block {
                FlatBlock::ToolCall { .. }
                | FlatBlock::ToolResult { .. }
                | FlatBlock::InlineToolOp(_) => return,
                FlatBlock::Thinking {
                    sealed: Some(sealed),
                    ..
                } if is_server_tool(sealed) => {
                    return;
                }
                FlatBlock::Text {
                    text,
                    signature,
                    phase,
                } => {
                    if !turn.append(
                        position as u32,
                        text,
                        phase.as_deref(),
                        signature.is_some() || response.text_citations.contains_key(&position),
                    ) {
                        return;
                    }
                    shown.push_str(text);
                }
                _ => {}
            }
        }
        let translated = translate(reply, &turn.translation_source(), cancelled).await;
        if !translated.is_empty() {
            let tail = reply.segment(&shown, &translated);
            if !tail.is_empty() {
                response.blocks.push(FlatBlock::text(tail));
            }
        }
        return;
    }
    for (position, block) in response
        .blocks
        .iter_mut()
        .enumerate()
        .skip(model_blocks_start)
    {
        let FlatBlock::Text {
            text, signature, ..
        } = block
        else {
            continue;
        };
        if signature.is_some() || response.text_citations.contains_key(&position) {
            continue;
        }
        let tail = suffix(reply, text, cancelled).await;
        if !tail.is_empty() {
            text.push_str(&tail);
        }
    }
}

#[derive(Default)]
struct FinalTurn {
    blocks: std::collections::BTreeMap<u32, Option<String>>,
    bytes: usize,
}

impl FinalTurn {
    // Cap block count so citation/signature-only blocks cannot bypass `MAX_BLOCK`.
    fn within_budget(&self) -> bool {
        self.blocks.len() <= 4096 && self.bytes < MAX_BLOCK
    }

    fn append(&mut self, index: u32, text: &str, phase: Option<&str>, protected: bool) -> bool {
        if protected || phase == Some("commentary") {
            self.blocks.insert(index, None);
        }
        if text.is_empty() {
            return self.within_budget();
        }
        self.bytes = self.bytes.saturating_add(text.len());
        if self.bytes >= MAX_BLOCK {
            return false;
        }
        if let Some(block) = self
            .blocks
            .entry(index)
            .or_insert_with(|| Some(String::new()))
            .as_mut()
        {
            block.push_str(text);
        }
        self.within_budget()
    }

    fn translation_source(&self) -> String {
        self.blocks
            .values()
            .filter_map(Option::as_deref)
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// Server tool blocks arrive as `Opaque` without flipping `stop_reason`; treat as a tool turn.
fn is_server_tool(sealed: &SealedBlob) -> bool {
    matches!(sealed, SealedBlob::Opaque { payload, .. } if matches!(
        payload.get("type").and_then(Value::as_str),
        Some("server_tool_use" | "mcp_tool_use")
    ))
}

#[derive(Debug)]
struct OpenText {
    index: u32,
    text: String,
    frozen: bool,
}

pub(crate) enum ReplyDisplay {
    Echo(String),
    /// Raw translation only; wrapped into a verifiable segment by `ReplyStream::segment` after redaction.
    Suffix {
        index: u32,
        text: String,
    },
}

impl ReplyDisplay {
    pub(crate) fn follows(&self, event: &FlatStreamEvent) -> bool {
        if matches!(
            self,
            Self::Suffix {
                index: FINAL_INDEX,
                ..
            }
        ) {
            return !matches!(event, FlatStreamEvent::Stop { .. });
        }
        matches!((self, event), (
            Self::Suffix { index, .. },
            FlatStreamEvent::TextDelta { index: previous, .. }
        ) if index == previous)
    }
}

pub(crate) struct ReplyStream {
    reply: Arc<dyn ReplyInjection>,
    cancelled: std::sync::atomic::AtomicBool,
    pending_echo: Option<String>,
    open: Option<OpenText>,
    final_turn: Option<FinalTurn>,
    finalizing: bool,
    /// Citations/signatures can arrive before text deltas; freeze the block as soon as it opens.
    frozen: std::collections::HashSet<u32>,
    shown: Option<(u32, String)>,
    client: mpsc::Sender<Bytes>,
    client_cancel: Option<CancelToken>,
}

impl ReplyStream {
    pub(crate) fn new(
        reply: Arc<dyn ReplyInjection>,
        client: mpsc::Sender<Bytes>,
        client_cancel: Option<CancelToken>,
    ) -> Self {
        let echo = reply.echo();
        let final_only = reply.final_only();
        Self {
            final_turn: final_only.then(FinalTurn::default),
            reply,
            cancelled: std::sync::atomic::AtomicBool::new(false),
            pending_echo: (!echo.is_empty()).then_some(echo),
            open: None,
            finalizing: false,
            frozen: std::collections::HashSet::new(),
            shown: final_only.then(|| (FINAL_INDEX, String::new())),
            client,
            client_cancel,
        }
    }

    pub(crate) fn final_only(&self) -> bool {
        self.reply.final_only()
    }

    pub(crate) fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn client_gone(&self) {
        tokio::select! {
            () = self.client.closed() => {}
            () = async {
                match self.client_cancel.as_ref() {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending().await,
                }
            } => {}
        }
    }

    pub(crate) fn observe_shown(&mut self, event: &FlatStreamEvent) {
        let FlatStreamEvent::TextDelta { index, text, .. } = event else {
            return;
        };
        if self.reply.final_only() {
            let Some((_, shown)) = &mut self.shown else {
                return;
            };
            if shown.len().saturating_add(text.len()) >= MAX_BLOCK {
                self.shown = None;
                self.final_turn = None;
            } else {
                shown.push_str(text);
            }
            return;
        }
        match &mut self.shown {
            Some((open, shown)) if open == index => shown.push_str(text),
            shown => *shown = Some((*index, text.clone())),
        }
    }

    /// Next turn verifies against client-stored English text, so wrap using actually shown text.
    pub(crate) fn segment(&mut self, index: u32, translated: &str) -> String {
        let shown = self
            .shown
            .take()
            .filter(|(open, _)| *open == index)
            .map_or_else(String::new, |(_, shown)| shown);
        if index == FINAL_INDEX && shown.is_empty() {
            return String::new();
        }
        self.reply.segment(&shown, translated)
    }

    /// Translate only raw upstream text so locally restored paths/redactions never leave to the translator.
    pub(crate) async fn push(&mut self, event: &FlatStreamEvent) -> Option<ReplyDisplay> {
        let opens_block = match event {
            FlatStreamEvent::TextDelta { text, .. } => !text.is_empty(),
            FlatStreamEvent::ThinkingStart { .. }
            | FlatStreamEvent::ToolCallStart { .. }
            | FlatStreamEvent::TextCitation { .. }
            | FlatStreamEvent::SealedThinking { .. }
            | FlatStreamEvent::SearchResult { .. }
            | FlatStreamEvent::MediaOutput { .. } => true,
            _ => false,
        };
        let echo = if opens_block {
            self.pending_echo.take().map(ReplyDisplay::Echo)
        } else {
            None
        };
        if self.reply.final_only() {
            let tail = self.push_final(event).await;
            return echo.or(tail);
        }
        match event {
            FlatStreamEvent::TextDelta { index, text, .. } => {
                let tail = if self.open.as_ref().is_some_and(|open| open.index != *index) {
                    self.flush().await
                } else {
                    None
                };
                let open = self.open.get_or_insert_with(|| OpenText {
                    index: *index,
                    text: String::new(),
                    frozen: self.frozen.contains(index),
                });
                if !open.frozen {
                    open.text.push_str(text);
                }
                return echo.or(tail);
            }
            FlatStreamEvent::TextSignature { index, .. }
            | FlatStreamEvent::TextCitation { index, .. } => {
                self.frozen.insert(*index);
                if let Some(open) = &mut self.open
                    && open.index == *index
                {
                    open.frozen = true;
                }
            }
            FlatStreamEvent::ToolCallStart { .. }
            | FlatStreamEvent::ThinkingStart { .. }
            | FlatStreamEvent::SealedThinking { .. }
            | FlatStreamEvent::SearchResult { .. }
            | FlatStreamEvent::MediaOutput { .. }
            | FlatStreamEvent::Stop { .. } => return echo.or(self.flush().await),
            FlatStreamEvent::Error(_) => self.open = None,
            FlatStreamEvent::KeepAlive
            | FlatStreamEvent::Usage(_)
            | FlatStreamEvent::MessageStart { .. }
            | FlatStreamEvent::ItemMeta { .. }
            | FlatStreamEvent::ThinkingDelta { .. }
            | FlatStreamEvent::ThinkingSignature { .. }
            | FlatStreamEvent::ToolCallArgsDelta { .. }
            | FlatStreamEvent::ToolCallEnd { .. } => {}
        }
        echo
    }

    async fn push_final(&mut self, event: &FlatStreamEvent) -> Option<ReplyDisplay> {
        let turn = self.final_turn.as_mut()?;
        match event {
            FlatStreamEvent::TextDelta { index, text, phase } => {
                if !turn.append(*index, text, phase.as_deref(), false) {
                    self.shown = None;
                    self.final_turn = None;
                }
            }
            FlatStreamEvent::TextSignature { index, .. }
            | FlatStreamEvent::TextCitation { index, .. } => {
                turn.blocks.insert(*index, None);
                if !turn.within_budget() {
                    self.final_turn = None;
                    self.shown = None;
                }
            }
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                ..
            } => {
                self.finalizing = true;
            }
            FlatStreamEvent::ToolCallStart { .. }
            | FlatStreamEvent::ToolCallArgsDelta { .. }
            | FlatStreamEvent::ToolCallEnd { .. }
            | FlatStreamEvent::Error(_)
            | FlatStreamEvent::Stop { .. } => {
                self.final_turn = None;
                self.shown = None;
            }
            FlatStreamEvent::SealedThinking { sealed, .. } => {
                if is_server_tool(sealed) {
                    self.final_turn = None;
                    self.shown = None;
                }
            }
            _ => {}
        }
        None
    }

    pub(crate) async fn finalize_final(&mut self) -> Option<ReplyDisplay> {
        if !self.finalizing {
            return None;
        }
        self.finalizing = false;
        let turn = self.final_turn.take()?;
        self.translate_suffix(FINAL_INDEX, &turn.translation_source())
            .await
    }

    pub(crate) async fn flush(&mut self) -> Option<ReplyDisplay> {
        if self.finalizing {
            return None;
        }
        let open = self.open.take()?;
        if open.frozen {
            return None;
        }
        self.translate_suffix(open.index, &open.text).await
    }

    async fn translate_suffix(&self, index: u32, source: &str) -> Option<ReplyDisplay> {
        // Abort translation immediately on client disconnect so the caller can release the slot.
        let text = tokio::select! {
            biased;
            () = self.client_gone() => {
                self.cancel();
                return None;
            }
            text = translate(&*self.reply, source, self.is_cancelled()) => text,
        };
        (!text.is_empty()).then_some(ReplyDisplay::Suffix { index, text })
    }
}

/// Reserved index above all real blocks so the first-seen client encoder opens echo as block 0.
pub(crate) const ECHO_INDEX: u32 = u32::MAX;

/// Dedicated trailing block index to avoid reopening a closed or signed text block.
pub(crate) const FINAL_INDEX: u32 = u32::MAX - 1;
