//! Downstream client-facing `stop_sequences` and `max_tokens` enforcement for
//! `CcNativeCrag` / `CcNativeShm` channels.
//!
//! Under strict official Claude Code `2.1.337` CLI outbound reconstruction (Plan A),
//! the gateway intentionally strips `stop_sequences` and normalizes `max_tokens` to
//! the model's official CLI baseline (`128000` / `64000` / `32000`) on the wire to
//! Anthropic. This module enforces the caller's requested `stop_sequences` (exact
//! cross-chunk UTF-8 substring truncation) and smaller `max_tokens` cap on the
//! restored downstream [`FlatStreamEvent`] stream so all inbound protocols
//! (Anthropic, OpenAI Chat, OpenAI Responses, Gemini; streaming & non-streaming)
//! observe native `stop_reason` (`"stop_sequence"` / `"max_tokens"`) semantics while
//! aborting the upstream CRAG stream immediately to avoid wasted tokens.

use compact_str::CompactString;
use gateway_ir::{FlatStopReason, FlatStreamEvent, FlatUsage};

const UNITS_PER_TOKEN: u64 = 12;

#[derive(Clone, Debug)]
pub struct ClientOutputLimiter {
    stop_sequences: Vec<String>,
    max_stop_bytes: usize,
    max_tokens: Option<u32>,
    limit_units: u64,
    used_units: u64,
    count_thinking: bool,
    pending_text: Option<(u32, String, Option<CompactString>)>,
    open_tool_calls: Vec<(u32, String)>,
    triggered: bool,
}

impl ClientOutputLimiter {
    /// Constructs a limiter when the caller supplied non-empty `stop_sequences` or
    /// an explicit `max_tokens` strictly smaller than the outbound CLI baseline.
    /// Returns `None` when neither guard is needed (keeping the zero-copy fast path).
    pub fn new(
        raw_stop_sequences: &[String],
        requested_max_tokens: Option<u32>,
        outbound_max_tokens: Option<u32>,
        client_requested_thinking: bool,
    ) -> Option<Self> {
        let mut stop_sequences = Vec::new();
        for seq in raw_stop_sequences {
            if !seq.is_empty() && !stop_sequences.iter().any(|existing| existing == seq) {
                stop_sequences.push(seq.clone());
            }
        }
        let max_stop_bytes = stop_sequences.iter().map(String::len).max().unwrap_or(0);

        let enforced_max_tokens = match (requested_max_tokens, outbound_max_tokens) {
            (Some(req), Some(out)) if req > 0 && req < out => Some(req),
            _ => None,
        };

        if stop_sequences.is_empty() && enforced_max_tokens.is_none() {
            return None;
        }

        let limit_units = enforced_max_tokens
            .map(|m| u64::from(m).saturating_mul(UNITS_PER_TOKEN))
            .unwrap_or(u64::MAX);

        Some(Self {
            stop_sequences,
            max_stop_bytes,
            max_tokens: enforced_max_tokens,
            limit_units,
            used_units: 0,
            count_thinking: client_requested_thinking,
            pending_text: None,
            open_tool_calls: Vec::new(),
            triggered: false,
        })
    }

    #[inline]
    pub fn is_triggered(&self) -> bool {
        self.triggered
    }

    fn estimated_output_tokens(&self) -> u64 {
        let est = self.used_units.div_ceil(UNITS_PER_TOKEN).max(1);
        match self.max_tokens {
            Some(cap) => est.min(u64::from(cap)),
            None => est,
        }
    }

    /// Processes a single restored downstream event, appending zero or more output
    /// events into `out`. Once [`Self::is_triggered`] becomes `true`, all subsequent
    /// upstream events are ignored and the caller should abort the upstream stream.
    pub fn push_event(&mut self, event: FlatStreamEvent, out: &mut Vec<FlatStreamEvent>) {
        if self.triggered {
            return;
        }

        match event {
            FlatStreamEvent::TextDelta { index, text, phase } => {
                if text.is_empty() {
                    if phase.is_some() {
                        out.push(FlatStreamEvent::TextDelta { index, text, phase });
                    }
                    return;
                }
                if self.stop_sequences.is_empty() {
                    self.emit_text_with_budget(index, &text, phase, out);
                    return;
                }
                if let Some((prev_idx, _, _)) = self.pending_text {
                    if prev_idx != index {
                        self.flush_pending_text(out);
                        if self.triggered {
                            return;
                        }
                    }
                }
                match &mut self.pending_text {
                    Some((_, b, p_slot)) => {
                        if p_slot.is_none() && phase.is_some() {
                            *p_slot = phase;
                        }
                        b.push_str(&text);
                    }
                    slot @ None => *slot = Some((index, text, phase)),
                }
                self.drain_stop_buffer(index, out);
            }
            FlatStreamEvent::ThinkingDelta { index, text } => {
                self.flush_pending_text(out);
                if self.triggered {
                    return;
                }
                if !self.count_thinking || self.max_tokens.is_none() || text.is_empty() {
                    out.push(FlatStreamEvent::ThinkingDelta { index, text });
                    return;
                }
                self.emit_thinking_with_budget(index, &text, out);
            }
            FlatStreamEvent::ToolCallStart {
                index,
                call_id,
                name,
                signature,
                is_custom,
                namespace,
            } => {
                self.flush_pending_text(out);
                if self.triggered {
                    return;
                }
                if self.max_tokens.is_some() {
                    let overhead = estimate_text_units(&name).saturating_add(UNITS_PER_TOKEN);
                    if self.used_units > 0
                        && self.used_units.saturating_add(overhead) > self.limit_units
                    {
                        self.finish_triggered(FlatStopReason::MaxTokens, None, out);
                        return;
                    }
                    self.used_units = self.used_units.saturating_add(overhead);
                }
                self.open_tool_calls.push((index, call_id.clone()));
                out.push(FlatStreamEvent::ToolCallStart {
                    index,
                    call_id,
                    name,
                    signature,
                    is_custom,
                    namespace,
                });
            }
            FlatStreamEvent::ToolCallArgsDelta {
                index,
                call_id,
                partial_json,
            } => {
                self.flush_pending_text(out);
                if self.triggered {
                    return;
                }
                if self.max_tokens.is_some() && !partial_json.is_empty() {
                    let delta_units = estimate_text_units(&partial_json);
                    if self.used_units.saturating_add(delta_units) > self.limit_units {
                        let slice_end =
                            slice_end_for_budget(&partial_json, self.used_units, self.limit_units);
                        if slice_end > 0 {
                            let prefix = partial_json[..slice_end].to_owned();
                            self.used_units =
                                self.used_units.saturating_add(estimate_text_units(&prefix));
                            out.push(FlatStreamEvent::ToolCallArgsDelta {
                                index,
                                call_id,
                                partial_json: prefix,
                            });
                        }
                        self.finish_triggered(FlatStopReason::MaxTokens, None, out);
                        return;
                    }
                    self.used_units = self.used_units.saturating_add(delta_units);
                }
                out.push(FlatStreamEvent::ToolCallArgsDelta {
                    index,
                    call_id,
                    partial_json,
                });
            }
            FlatStreamEvent::ToolCallEnd { index, call_id } => {
                self.flush_pending_text(out);
                if self.triggered {
                    return;
                }
                self.open_tool_calls
                    .retain(|(open_idx, _)| *open_idx != index);
                out.push(FlatStreamEvent::ToolCallEnd { index, call_id });
            }
            FlatStreamEvent::Stop {
                reason,
                stop_sequence,
                safeguard_results,
            } => {
                self.flush_pending_text(out);
                if self.triggered {
                    return;
                }
                out.push(FlatStreamEvent::Stop {
                    reason,
                    stop_sequence,
                    safeguard_results,
                });
            }
            FlatStreamEvent::Error(err) => {
                self.flush_pending_text(out);
                if self.triggered {
                    return;
                }
                out.push(FlatStreamEvent::Error(err));
            }
            other => {
                if !matches!(
                    other,
                    FlatStreamEvent::Usage(_)
                        | FlatStreamEvent::KeepAlive
                        | FlatStreamEvent::MessageStart { .. }
                        | FlatStreamEvent::ItemMeta { .. }
                ) {
                    self.flush_pending_text(out);
                    if self.triggered {
                        return;
                    }
                }
                out.push(other);
            }
        }
    }

    /// Flushes any remaining stop-sequence lookahead buffer at clean stream EOF.
    pub fn flush_eof(&mut self, out: &mut Vec<FlatStreamEvent>) {
        if self.triggered {
            return;
        }
        self.flush_pending_text(out);
    }

    fn drain_stop_buffer(&mut self, index: u32, out: &mut Vec<FlatStreamEvent>) {
        let Some((_, mut buf, phase)) = self.pending_text.take() else {
            return;
        };

        if let Some((match_start, matched_seq)) =
            find_earliest_stop_match(&buf, &self.stop_sequences)
        {
            let prefix = &buf[..match_start];
            if !prefix.is_empty() {
                self.emit_text_with_budget(index, prefix, phase, out);
                if self.triggered {
                    return;
                }
            }
            self.finish_triggered(FlatStopReason::StopSequence, Some(matched_seq), out);
            return;
        }

        let holdback = self.max_stop_bytes.saturating_sub(1);
        if buf.len() > holdback {
            let split = floor_char_boundary(&buf, buf.len() - holdback);
            if split > 0 {
                let tail = buf.split_off(split);
                self.emit_text_with_budget(index, &buf, phase.clone(), out);
                if self.triggered {
                    return;
                }
                if !tail.is_empty() {
                    self.pending_text = Some((index, tail, phase));
                }
                return;
            }
        }

        if !buf.is_empty() {
            self.pending_text = Some((index, buf, phase));
        }
    }

    fn flush_pending_text(&mut self, out: &mut Vec<FlatStreamEvent>) {
        let Some((index, buf, phase)) = self.pending_text.take() else {
            return;
        };
        if buf.is_empty() {
            return;
        }
        if let Some((match_start, matched_seq)) =
            find_earliest_stop_match(&buf, &self.stop_sequences)
        {
            let prefix = &buf[..match_start];
            if !prefix.is_empty() {
                self.emit_text_with_budget(index, prefix, phase, out);
                if self.triggered {
                    return;
                }
            }
            self.finish_triggered(FlatStopReason::StopSequence, Some(matched_seq), out);
            return;
        }
        self.emit_text_with_budget(index, &buf, phase, out);
    }

    fn emit_text_with_budget(
        &mut self,
        index: u32,
        text: &str,
        phase: Option<CompactString>,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        if text.is_empty() {
            return;
        }
        if self.max_tokens.is_none() {
            self.used_units = self.used_units.saturating_add(estimate_text_units(text));
            out.push(FlatStreamEvent::TextDelta {
                index,
                text: text.to_owned(),
                phase,
            });
            return;
        }

        let delta_units = estimate_text_units(text);
        if self.used_units.saturating_add(delta_units) <= self.limit_units {
            self.used_units = self.used_units.saturating_add(delta_units);
            out.push(FlatStreamEvent::TextDelta {
                index,
                text: text.to_owned(),
                phase,
            });
            return;
        }

        let slice_end = slice_end_for_budget(text, self.used_units, self.limit_units);
        if slice_end > 0 {
            let prefix = &text[..slice_end];
            self.used_units = self.used_units.saturating_add(estimate_text_units(prefix));
            out.push(FlatStreamEvent::TextDelta {
                index,
                text: prefix.to_owned(),
                phase,
            });
        }
        self.finish_triggered(FlatStopReason::MaxTokens, None, out);
    }

    fn emit_thinking_with_budget(
        &mut self,
        index: u32,
        text: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        let delta_units = estimate_text_units(text);
        if self.used_units.saturating_add(delta_units) <= self.limit_units {
            self.used_units = self.used_units.saturating_add(delta_units);
            out.push(FlatStreamEvent::ThinkingDelta {
                index,
                text: text.to_owned(),
            });
            return;
        }

        let slice_end = slice_end_for_budget(text, self.used_units, self.limit_units);
        if slice_end > 0 {
            let prefix = &text[..slice_end];
            self.used_units = self.used_units.saturating_add(estimate_text_units(prefix));
            out.push(FlatStreamEvent::ThinkingDelta {
                index,
                text: prefix.to_owned(),
            });
        }
        self.finish_triggered(FlatStopReason::MaxTokens, None, out);
    }

    fn finish_triggered(
        &mut self,
        reason: FlatStopReason,
        stop_sequence: Option<String>,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        self.pending_text = None;
        for (idx, call_id) in self.open_tool_calls.drain(..) {
            out.push(FlatStreamEvent::ToolCallEnd {
                index: idx,
                call_id: Some(call_id),
            });
        }
        let est_tokens = if reason == FlatStopReason::MaxTokens {
            self.max_tokens
                .map(u64::from)
                .unwrap_or_else(|| self.estimated_output_tokens())
        } else {
            self.estimated_output_tokens()
        };
        out.push(FlatStreamEvent::Usage(FlatUsage {
            output_tokens: Some(est_tokens),
            ..FlatUsage::default()
        }));
        out.push(FlatStreamEvent::Stop {
            reason,
            stop_sequence,
            safeguard_results: None,
        });
        self.triggered = true;
    }
}

/// Finds the stop sequence that completes earliest in left-to-right decoding order
/// (smallest `start + seq.len()`; tie-break by smallest `start`).
fn find_earliest_stop_match(buf: &str, sequences: &[String]) -> Option<(usize, String)> {
    let mut best: Option<(usize, usize, &str)> = None;
    for seq in sequences {
        if let Some(start) = buf.find(seq.as_str()) {
            let end = start + seq.len();
            let is_better = match best {
                None => true,
                Some((best_end, best_start, _)) => {
                    end < best_end || (end == best_end && start < best_start)
                }
            };
            if is_better {
                best = Some((end, start, seq.as_str()));
            }
        }
    }
    best.map(|(_, start, seq)| (start, seq.to_owned()))
}

#[inline]
fn char_token_units(ch: char) -> u64 {
    if ch.is_ascii() {
        match ch {
            ' ' | '\t' => 2,
            '\n' | '\r' => 4,
            '0'..='9' => 4,
            'a'..='z' | 'A'..='Z' => 3,
            _ => 4,
        }
    } else {
        match ch.len_utf8() {
            2 => 6,
            3 => 8,
            _ => 12,
        }
    }
}

fn estimate_text_units(text: &str) -> u64 {
    text.chars().map(char_token_units).sum()
}

fn slice_end_for_budget(text: &str, used_units: u64, limit_units: u64) -> usize {
    let mut acc = used_units;
    let mut end = 0;
    for (byte_idx, ch) in text.char_indices() {
        let u = char_token_units(ch);
        if acc.saturating_add(u) > limit_units {
            if acc == 0 && byte_idx == 0 {
                // Allow at least one scalar when limit_units is tiny (e.g. max_tokens=1 + emoji)
                return ch.len_utf8();
            }
            break;
        }
        acc = acc.saturating_add(u);
        end = byte_idx + ch.len_utf8();
    }
    end
}

fn floor_char_boundary(s: &str, max_byte: usize) -> usize {
    let mut idx = max_byte.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_text(events: &[FlatStreamEvent]) -> String {
        events
            .iter()
            .filter_map(|e| match e {
                FlatStreamEvent::TextDelta { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn inactive_when_no_stop_sequences_and_max_tokens_not_smaller() {
        assert!(ClientOutputLimiter::new(&[], None, Some(128_000), false).is_none());
        assert!(ClientOutputLimiter::new(&[], Some(128_000), Some(128_000), false).is_none());
        assert!(
            ClientOutputLimiter::new(&["".to_owned()], Some(200_000), Some(128_000), false)
                .is_none()
        );
    }

    #[test]
    fn stop_sequence_matches_across_arbitrary_utf8_chunks() {
        let mut limiter = ClientOutputLimiter::new(
            &["STOP_NOW".to_owned(), "世界".to_owned()],
            None,
            Some(128_000),
            false,
        )
        .unwrap();
        let mut out = Vec::new();
        for chunk in ["Hel", "lo ", "ST", "OP", "_N", "OW trailing"] {
            limiter.push_event(
                FlatStreamEvent::TextDelta {
                    index: 0,
                    text: chunk.to_owned(),
                    phase: None,
                },
                &mut out,
            );
        }
        assert!(limiter.is_triggered());
        assert_eq!(collect_text(&out), "Hello ");
        assert!(out.iter().any(|e| matches!(
            e,
            FlatStreamEvent::Stop {
                reason: FlatStopReason::StopSequence,
                stop_sequence: Some(seq),
                ..
            } if seq == "STOP_NOW"
        )));

        // Multi-byte UTF-8 CJK stop sequence split char-by-char
        let mut limiter_cjk =
            ClientOutputLimiter::new(&["世界".to_owned()], None, Some(128_000), false).unwrap();
        let mut out_cjk = Vec::new();
        for chunk in ["你", "好", "世", "界", "再见"] {
            limiter_cjk.push_event(
                FlatStreamEvent::TextDelta {
                    index: 0,
                    text: chunk.to_owned(),
                    phase: None,
                },
                &mut out_cjk,
            );
        }
        assert!(limiter_cjk.is_triggered());
        assert_eq!(collect_text(&out_cjk), "你好");
        assert!(out_cjk.iter().any(|e| matches!(
            e,
            FlatStreamEvent::Stop {
                reason: FlatStopReason::StopSequence,
                stop_sequence: Some(seq),
                ..
            } if seq == "世界"
        )));
    }

    #[test]
    fn stop_sequence_flushes_unmatched_tail_before_end_turn() {
        let mut limiter =
            ClientOutputLimiter::new(&["STOP".to_owned()], None, Some(128_000), false).unwrap();
        let mut out = Vec::new();
        limiter.push_event(
            FlatStreamEvent::TextDelta {
                index: 0,
                text: "Hello ST".to_owned(),
                phase: None,
            },
            &mut out,
        );
        limiter.push_event(
            FlatStreamEvent::TextDelta {
                index: 0,
                text: "ART".to_owned(),
                phase: None,
            },
            &mut out,
        );
        limiter.push_event(
            FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: Some(serde_json::json!([{ "tool_use_ids": ["toolu_A"] }])),
            },
            &mut out,
        );
        assert!(!limiter.is_triggered());
        assert_eq!(collect_text(&out), "Hello START");
        // #4423: an untriggered limiter must pass Auto-mode approvals through.
        assert!(matches!(
            out.last(),
            Some(FlatStreamEvent::Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: Some(sg),
            }) if sg[0]["tool_use_ids"][0] == "toolu_A"
        ));
    }

    #[test]
    fn max_tokens_truncates_visible_text_ignoring_auto_injected_thinking() {
        let mut limiter = ClientOutputLimiter::new(&[], Some(10), Some(128_000), false).unwrap();
        let mut out = Vec::new();
        // Auto-injected thinking does not consume client max_tokens when client did not request thinking
        limiter.push_event(
            FlatStreamEvent::ThinkingDelta {
                index: 0,
                text: "Long internal reasoning ".repeat(50),
            },
            &mut out,
        );
        assert!(!limiter.is_triggered());

        // Visible text exceeding 10 tokens truncates and emits stop_reason=MaxTokens
        limiter.push_event(
            FlatStreamEvent::TextDelta {
                index: 1,
                text: "One two three four five six seven eight nine ten eleven twelve thirteen fourteen".to_owned(),
                phase: None,
            },
            &mut out,
        );
        assert!(limiter.is_triggered());
        let text = collect_text(&out);
        assert!(!text.is_empty());
        assert!(
            text.len() < 60,
            "expected truncated text, got len={}: {text:?}",
            text.len()
        );
        assert!(out.iter().any(|e| matches!(
            e,
            FlatStreamEvent::Stop {
                reason: FlatStopReason::MaxTokens,
                stop_sequence: None,
                ..
            }
        )));
    }

    #[test]
    fn max_tokens_closes_open_tool_call_cleanly() {
        let mut limiter = ClientOutputLimiter::new(&[], Some(8), Some(128_000), false).unwrap();
        let mut out = Vec::new();
        limiter.push_event(
            FlatStreamEvent::ToolCallStart {
                index: 0,
                call_id: "toolu_1".to_owned(),
                name: "read".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            },
            &mut out,
        );
        limiter.push_event(
            FlatStreamEvent::ToolCallArgsDelta {
                index: 0,
                call_id: Some("toolu_1".to_owned()),
                partial_json:
                    "{\"path\":\"/very/long/file/path/that/exceeds/the/small/token/budget.rs\"}"
                        .to_owned(),
            },
            &mut out,
        );
        assert!(limiter.is_triggered());
        assert!(out.iter().any(|e| matches!(
            e,
            FlatStreamEvent::ToolCallEnd { index: 0, call_id: Some(cid) } if cid == "toolu_1"
        )));
        assert!(matches!(
            out.last(),
            Some(FlatStreamEvent::Stop {
                reason: FlatStopReason::MaxTokens,
                stop_sequence: None,
                safeguard_results: None,
            })
        ));
    }

    #[test]
    fn earliest_completing_stop_sequence_wins() {
        let mut limiter = ClientOutputLimiter::new(
            &["ABC".to_owned(), "AB".to_owned()],
            None,
            Some(128_000),
            false,
        )
        .unwrap();
        let mut out = Vec::new();
        limiter.push_event(
            FlatStreamEvent::TextDelta {
                index: 0,
                text: "xABCy".to_owned(),
                phase: None,
            },
            &mut out,
        );
        assert!(limiter.is_triggered());
        assert_eq!(collect_text(&out), "x");
        assert!(out.iter().any(|e| matches!(
            e,
            FlatStreamEvent::Stop {
                reason: FlatStopReason::StopSequence,
                stop_sequence: Some(seq),
                ..
            } if seq == "AB"
        )));
    }
}
