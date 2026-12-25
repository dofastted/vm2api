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

use bytes::Bytes;
use gateway_ir::{CollectedFlatResponse, FlatBlock, FlatStreamEvent};
use tokio::sync::mpsc;

use crate::codex_ws::CancelToken;
use crate::prompt_translation::ReplyInjection;

/// #4058's `MAX_BLOCK` of `suffix()`: a block longer than this is not translated.
const MAX_BLOCK: usize = 512 * 1024;

/// The translation of one English text block, or an empty string when the text is empty,
/// oversized, cancelled, or came back unchanged.
async fn translate(reply: &dyn ReplyInjection, text: &str, cancelled: bool) -> String {
    if text.is_empty() || text.len() >= MAX_BLOCK || cancelled {
        return String::new();
    }
    reply.translate(text, cancelled).await
}

/// `suffix(reply, text)`: the Chinese segment to append to one English text block whose text
/// is already what the client receives.
pub(crate) async fn suffix(reply: &dyn ReplyInjection, text: &str, cancelled: bool) -> String {
    let translated = translate(reply, text, cancelled).await;
    if translated.is_empty() {
        return translated;
    }
    reply.segment(text, &translated)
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

/// 仅供客户端展示。原事件始终由调用者持有，不能从展开后的数组位置猜来源。
pub(crate) enum ReplyDisplay {
    Echo(String),
    /// 只有译文；等还原、遮罩后再由 [`ReplyStream::segment`] 封成可校验的段。
    Suffix {
        index: u32,
        text: String,
    },
}

impl ReplyDisplay {
    /// 原事件可能先排出上一块被恢复器、遮罩或限额器暂存的英文尾字。
    pub(crate) fn follows(&self, event: &FlatStreamEvent) -> bool {
        matches!((self, event), (
            Self::Suffix { index, .. },
            FlatStreamEvent::TextDelta { index: previous, .. }
        ) if index == previous)
    }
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
    pending_echo: Option<String>,
    open: Option<OpenText>,
    /// Indexes that carried a signature or citations before their text: a citation can
    /// arrive ahead of the deltas, so the block freezes the moment it opens.
    frozen: std::collections::HashSet<u32>,
    /// 客户端在当前块里实际收到的英文；还原、遮罩后可能与上游原文不同。
    shown: Option<(u32, String)>,
    client: mpsc::Sender<Bytes>,
    client_cancel: Option<CancelToken>,
}

impl ReplyStream {
    /// `client` and `client_cancel` are the stream task's own disconnect signals.
    pub(crate) fn new(
        reply: Arc<dyn ReplyInjection>,
        client: mpsc::Sender<Bytes>,
        client_cancel: Option<CancelToken>,
    ) -> Self {
        let echo = reply.echo();
        Self {
            reply,
            cancelled: std::sync::atomic::AtomicBool::new(false),
            pending_echo: (!echo.is_empty()).then_some(echo),
            open: None,
            frozen: std::collections::HashSet::new(),
            shown: None,
            client,
            client_cancel,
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

    /// 记下一条真正发给客户端的事件。
    pub(crate) fn observe_shown(&mut self, event: &FlatStreamEvent) {
        let FlatStreamEvent::TextDelta { index, text, .. } = event else {
            return;
        };
        match &mut self.shown {
            Some((open, shown)) if open == index => shown.push_str(text),
            shown => *shown = Some((*index, text.clone())),
        }
    }

    /// 下一轮用客户端存下的英文校验这一段，所以按实际发出的文本封装。
    pub(crate) fn segment(&mut self, index: u32, translated: &str) -> String {
        let shown = self
            .shown
            .take()
            .filter(|(open, _)| *open == index)
            .map_or_else(String::new, |(_, shown)| shown);
        self.reply.segment(&shown, translated)
    }

    /// 只借用上游原文，避免把本地还原的路径和脱敏值交给翻译服务。
    /// 首块前插回显；有非空正文待译时，首块必然已经打开，两者不会同时出现。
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
            | FlatStreamEvent::ThinkingDelta { .. }
            | FlatStreamEvent::ThinkingSignature { .. }
            | FlatStreamEvent::ToolCallArgsDelta { .. }
            | FlatStreamEvent::ToolCallEnd { .. } => {}
        }
        echo
    }

    /// 正常闭块或无显式 Stop 的 EOF，至多追加一次译文。
    pub(crate) async fn flush(&mut self) -> Option<ReplyDisplay> {
        let open = self.open.take()?;
        if open.frozen {
            return None;
        }
        // 等待期间占着执行位：客户端一走就丢弃翻译，让调用者立刻去释放。
        let text = tokio::select! {
            biased;
            () = self.client_gone() => {
                self.cancel();
                return None;
            }
            text = translate(&*self.reply, &open.text, self.is_cancelled()) => text,
        };
        (!text.is_empty()).then_some(ReplyDisplay::Suffix {
            index: open.index,
            text,
        })
    }
}

/// The reserved upstream index of the injected echo block: above every real index, so the
/// client encoder (which hands out client indexes in first-seen order) opens it first and
/// shifts every real block by one — #4058's `shift = 1`.
pub(crate) const ECHO_INDEX: u32 = u32::MAX;
