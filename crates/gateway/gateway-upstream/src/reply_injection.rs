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
//! `final_only`：保留英文流，只有无工具调用且正常结束时才合译整轮正文。
//!
//! A translation that fails, times out or was cancelled leaves the block unchanged: the
//! upstream answer is already committed, so nothing of Claude's is ever lost or retried.

use std::sync::Arc;

use bytes::Bytes;
use gateway_ir::{CollectedFlatResponse, FlatBlock, FlatStopReason, FlatStreamEvent, SealedBlob};
use serde_json::Value;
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

/// 原文按块暂存，直到 Stop 才知道是否为工具轮；迟到的引用或签名也要排除。
#[derive(Default)]
struct FinalTurn {
    blocks: std::collections::BTreeMap<u32, Option<String>>,
    bytes: usize,
}

impl FinalTurn {
    // 限制只有签名、引用或极短文本的块数，避免索引开销绕过字节上限。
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

/// Anthropic 服务端工具块以 Opaque 透传（decoder 刻意不翻 stop_reason），按工具轮对待。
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
    final_turn: Option<FinalTurn>,
    /// final_only 见到 EndTurn 后置位：本批编码完再一次性翻译整轮。
    finalizing: bool,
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

    /// 整轮译文要等流收尾才发，调用方须把 Stop 留到译文之后。
    pub(crate) fn final_only(&self) -> bool {
        self.reply.final_only()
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

    /// 下一轮用客户端存下的英文校验这一段，所以按实际发出的文本封装。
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
                // 本批剩余事件（含英文增量）先编码发出，翻译放到流收尾一次完成。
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
                // 服务端工具保持 Opaque 透传且不翻 stop_reason，须按工具轮处理。
                if is_server_tool(sealed) {
                    self.final_turn = None;
                    self.shown = None;
                }
            }
            _ => {}
        }
        None
    }

    /// final_only 的整轮翻译：流任务在收到 EndTurn 后、发送尾帧前调用。
    /// 其余模式维持逐块行为，见 [`Self::flush`]。
    pub(crate) async fn finalize_final(&mut self) -> Option<ReplyDisplay> {
        if !self.finalizing {
            return None;
        }
        self.finalizing = false;
        let turn = self.final_turn.take()?;
        self.translate_suffix(FINAL_INDEX, &turn.translation_source())
            .await
    }

    /// 正常闭块或无显式 Stop 的 EOF，至多追加一次译文。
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
        // 等待期间占着执行位：客户端一走就丢弃翻译，让调用者立刻去释放。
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

/// The reserved upstream index of the injected echo block: above every real index, so the
/// client encoder (which hands out client indexes in first-seen order) opens it first and
/// shifts every real block by one — #4058's `shift = 1`.
pub(crate) const ECHO_INDEX: u32 = u32::MAX;

/// 单独的末尾展示块，避免重开已关闭或带签名的正文块。
pub(crate) const FINAL_INDEX: u32 = u32::MAX - 1;
