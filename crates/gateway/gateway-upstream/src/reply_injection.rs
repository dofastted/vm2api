//! The response side of the optional `claude-translation` plugin: bilingual transcript
//! injection over the canonical event stream, ported from upstream PR #4058
//! (`src/lib/translation/reply.mjs`) one level up — the Node implementation walked SSE text
//! lines, this one walks [`FlatStreamEvent`]s before the client encoder, so every inbound
//! protocol shares one implementation.
//!
//! * Streaming (`zh-en`): English deltas pass through unchanged; each text block collects
//!   its source, and the block's Chinese segment (a verifiable annotation the next request
//!   projects back out) rides one final `TextDelta` when the block ends. The echo block of
//!   the translated prompt is injected ahead of the first upstream block; later blocks
//!   shift by one client index, exactly like #4058's `createAppendStream`.
//! * Non-streaming (`translateMessage`): every text block of the collected response gets
//!   its translation appended; thinking, tool calls, signatures and citations are never
//!   touched.
//!
//! A translation that fails, times out or was cancelled leaves the block unchanged: the
//! upstream answer is already committed, so nothing of Claude's is ever lost or retried.

use std::sync::Arc;

use gateway_ir::{CollectedFlatResponse, FlatBlock, FlatStreamEvent};

use crate::prompt_translation::ReplyInjection;

/// #4058's `MAX_BLOCK` of `suffix()`: a block longer than this is not translated.
const MAX_BLOCK: usize = 512 * 1024;

/// `suffix(reply, text)`: the Chinese segment to append to one English text block, or an
/// empty string when the text is empty, oversized, cancelled, or came back unchanged.
pub(crate) async fn suffix(reply: &dyn ReplyInjection, text: &str, cancelled: bool) -> String {
    if text.is_empty() || text.len() >= MAX_BLOCK || cancelled {
        return String::new();
    }
    reply.suffix(text, cancelled).await
}

/// `translateMessage(message, reply, signal)`: the non-streaming shape. Every text block of
/// the collected response gets its translation appended; blocks with citations, signatures,
/// thinking, tool calls and tool results pass through. The segment is the plugin's to shape
/// (the same annotation format the next request projects out); this layer only decides where.
pub(crate) async fn translate_collected(
    response: &mut CollectedFlatResponse,
    reply: &dyn ReplyInjection,
    cancelled: bool,
) {
    // `appendMessage`: the echo block leads the content (`reply.echo ? [{ type: 'text',
    // text: reply.echo }] : []`), then every text block with its segment appended. The
    // keyed positions (citations, reasoning ids, namespaces) shift with the insert.
    let echo = reply.echo();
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
    for (position, block) in response.blocks.iter_mut().enumerate() {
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

/// The text block currently being collected on the stream.
#[derive(Debug)]
struct OpenText {
    index: u32,
    text: String,
    /// The block carries a signature or citations; its text is never rewritten.
    frozen: bool,
}

/// Streaming state machine over [`FlatStreamEvent`]s (`createAppendStream`). Deltas pass
/// through; the Chinese segment of each text block rides one final delta just before the
/// block ends (the next event on another index, `Stop`, `Error`, or stream end); the echo
/// block opens ahead of the first upstream block.
///
/// The echo rides a reserved index of its own (`u32::MAX`): the client encoder hands out
/// client indexes in first-seen order, so a delta on the reserved index opened first becomes
/// client block 0 and every real block shifts by one — #4058's `shift = 1` without this
/// state machine knowing the client numbering.
pub(crate) struct ReplyStream {
    reply: Arc<dyn ReplyInjection>,
    /// Asked once per stream; the client's cancellation is the gateway's to observe.
    cancelled: std::sync::atomic::AtomicBool,
    /// The echo is still to be injected ahead of the first block-opening event.
    pending_echo: bool,
    open: Option<OpenText>,
    /// Indexes that carried a signature or citations before their text: a citation can
    /// arrive ahead of the deltas, so the block freezes the moment it opens.
    frozen: std::collections::HashSet<u32>,
}

impl ReplyStream {
    pub(crate) fn new(reply: Arc<dyn ReplyInjection>) -> Self {
        let pending_echo = !reply.echo().is_empty();
        Self {
            reply,
            cancelled: std::sync::atomic::AtomicBool::new(false),
            pending_echo,
            open: None,
            frozen: std::collections::HashSet::new(),
        }
    }

    /// Mark the client as gone: blocks pass through untranslated from here on.
    pub(crate) fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Feed one event; returns the events to emit in its place. The English passes through
    /// unchanged; the Chinese segment of a text block is emitted just before the block ends.
    pub(crate) async fn push(&mut self, event: FlatStreamEvent) -> Vec<FlatStreamEvent> {
        let mut out = Vec::with_capacity(3);
        if self.pending_echo {
            let opens_block = match &event {
                FlatStreamEvent::TextDelta { text, .. } => !text.is_empty(),
                FlatStreamEvent::ThinkingStart { .. }
                | FlatStreamEvent::ToolCallStart { .. }
                | FlatStreamEvent::TextCitation { .. }
                | FlatStreamEvent::SealedThinking { .. }
                | FlatStreamEvent::SearchResult { .. }
                | FlatStreamEvent::MediaOutput { .. } => true,
                _ => false,
            };
            if opens_block {
                self.pending_echo = false;
                let echo = self.reply.echo();
                if !echo.is_empty() {
                    out.push(FlatStreamEvent::TextDelta {
                        index: ECHO_INDEX,
                        text: echo,
                        phase: None,
                    });
                }
            }
        }
        match event {
            FlatStreamEvent::TextDelta { index, text, phase } => {
                match &mut self.open {
                    Some(open) if open.index == index && !open.frozen => {
                        open.text.push_str(&text);
                    }
                    Some(open) if open.index != index => {
                        let frozen = self.frozen.contains(&index);
                        let closed = std::mem::replace(
                            open,
                            OpenText {
                                index,
                                text: text.clone(),
                                frozen,
                            },
                        );
                        push_tail(&mut out, &*self.reply, &closed, self.is_cancelled()).await;
                    }
                    Some(open) => {
                        // Frozen (a signature or citations arrived): pass through.
                        open.text.push_str(&text);
                    }
                    None => {
                        self.open = Some(OpenText {
                            index,
                            text: text.clone(),
                            frozen: self.frozen.contains(&index),
                        });
                    }
                }
                out.push(FlatStreamEvent::TextDelta { index, text, phase });
            }
            FlatStreamEvent::TextSignature { index, signature } => {
                self.frozen.insert(index);
                if let Some(open) = &mut self.open {
                    if open.index == index {
                        open.frozen = true;
                    }
                }
                out.push(FlatStreamEvent::TextSignature { index, signature });
            }
            FlatStreamEvent::TextCitation { index, citation } => {
                self.frozen.insert(index);
                if let Some(open) = &mut self.open {
                    if open.index == index {
                        open.frozen = true;
                    }
                }
                out.push(FlatStreamEvent::TextCitation { index, citation });
            }
            FlatStreamEvent::ToolCallStart { .. }
            | FlatStreamEvent::ThinkingStart { .. }
            | FlatStreamEvent::SealedThinking { .. }
            | FlatStreamEvent::SearchResult { .. }
            | FlatStreamEvent::MediaOutput { .. }
            | FlatStreamEvent::Stop { .. } => {
                if let Some(open) = self.open.take() {
                    push_tail(&mut out, &*self.reply, &open, self.is_cancelled()).await;
                }
                out.push(event);
            }
            FlatStreamEvent::Error(_) => {
                // The answer failed; a segment of a broken reply is meaningless. Drop the
                // open block and let the error through untouched.
                let _ = self.open.take();
                out.push(event);
            }
            FlatStreamEvent::KeepAlive
            | FlatStreamEvent::Usage(_)
            | FlatStreamEvent::MessageStart { .. }
            | FlatStreamEvent::ThinkingDelta { .. }
            | FlatStreamEvent::ThinkingSignature { .. }
            | FlatStreamEvent::ToolCallArgsDelta { .. }
            | FlatStreamEvent::ToolCallEnd { .. } => out.push(event),
        }
        out
    }

    /// Stream end: the last open text block gets its segment here.
    pub(crate) async fn flush(&mut self) -> Vec<FlatStreamEvent> {
        let mut out = Vec::new();
        if let Some(open) = self.open.take() {
            push_tail(&mut out, &*self.reply, &open, self.is_cancelled()).await;
        }
        out
    }
}

/// The reserved upstream index of the injected echo block: above every real index, so the
/// client encoder (which hands out client indexes in first-seen order) opens it first and
/// shifts every real block by one — #4058's `shift = 1`.
const ECHO_INDEX: u32 = u32::MAX;

/// Close one open text block: its Chinese segment rides one final delta ahead of whatever
/// ends the block.
async fn push_tail(
    out: &mut Vec<FlatStreamEvent>,
    reply: &dyn ReplyInjection,
    open: &OpenText,
    cancelled: bool,
) {
    if open.frozen {
        return;
    }
    let tail = suffix(reply, &open.text, cancelled).await;
    if !tail.is_empty() {
        out.push(FlatStreamEvent::TextDelta {
            index: open.index,
            text: tail,
            phase: None,
        });
    }
}
