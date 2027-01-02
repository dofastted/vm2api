use super::{
    Bytes, CompactString, PathRestoreBlockKind, PersonaTextStreamMasker, SseStreamProcessor, Value,
    serialize_sse_frame,
};
use serde_json::Map;

fn restore_json_value_paths_and_shas(
    val: &mut Value,
    id_map: &gateway_ir::AttemptIdMap,
    force_win_forward_slash: bool,
) -> bool {
    match val {
        Value::String(s) => {
            let restored =
                id_map.restore_virtual_paths_in_text_with_style(s, force_win_forward_slash);
            let restored = id_map.restore_git_shas_in_text(&restored);
            let restored = id_map.restore_brand_aliases_in_text(&restored);
            if restored != *s {
                *s = restored;
                true
            } else {
                false
            }
        }
        Value::Array(arr) => {
            let mut changed = false;
            for item in arr {
                changed |= restore_json_value_paths_and_shas(item, id_map, force_win_forward_slash);
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            for v in map.values_mut() {
                changed |= restore_json_value_paths_and_shas(v, id_map, force_win_forward_slash);
            }
            changed
        }
        _ => false,
    }
}

impl SseStreamProcessor {
    pub(super) fn apply_text_path_restore_to_event(
        &mut self,
        event_type: &str,
        event: &mut Value,
    ) -> (bool, bool, Vec<Bytes>) {
        let Some(id_map) = self.text_path_id_map.clone() else {
            return (false, false, Vec::new());
        };
        let idx = event
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());

        match event_type {
            "content_block_start" => {
                let Some(idx) = idx else {
                    return (false, false, Vec::new());
                };
                let Some(cb_val) = event.get_mut("content_block") else {
                    return (false, false, Vec::new());
                };
                let btype = cb_val
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                match btype.as_str() {
                    "text" | "thinking" => {
                        let Some(cb) = cb_val.as_object_mut() else {
                            return (false, false, Vec::new());
                        };
                        let kind = if btype == "text" {
                            PathRestoreBlockKind::Text
                        } else {
                            PathRestoreBlockKind::Thinking
                        };
                        self.path_block_kinds.insert(idx, kind);
                        let field = if btype == "text" { "text" } else { "thinking" };
                        if let Some(orig) = cb.get(field).and_then(Value::as_str).map(str::to_owned)
                        {
                            if !orig.is_empty() {
                                let restorer = self.path_restorers.entry(idx).or_default();
                                let next = restorer.push(&orig, &id_map, false);
                                if next != orig {
                                    cb.insert(field.to_owned(), Value::String(next));
                                    return (true, false, Vec::new());
                                }
                            }
                        }
                    }
                    "tool_use" => {
                        self.path_block_kinds
                            .insert(idx, PathRestoreBlockKind::ToolUse);
                        let force_win_forward =
                            cb_val.get("name").and_then(Value::as_str).is_some_and(|n| {
                                gateway_ir::tool_prefers_win_forward_slash(
                                    id_map.to_client_tool_name(n),
                                )
                            });
                        if force_win_forward {
                            self.path_tool_win_forward_slash.insert(idx, true);
                        } else {
                            self.path_tool_win_forward_slash.remove(&idx);
                        }
                        if let Some(input) = cb_val.as_object_mut().and_then(|o| o.get_mut("input"))
                            && restore_json_value_paths_and_shas(input, &id_map, force_win_forward)
                        {
                            return (true, false, Vec::new());
                        }
                    }
                    "server_tool_use" | "mcp_tool_use" => {
                        self.path_block_kinds
                            .insert(idx, PathRestoreBlockKind::ToolUse);
                        if gateway_ir::restore_anthropic_opaque_tool_block(cb_val, &id_map) {
                            return (true, false, Vec::new());
                        }
                    }
                    "code_execution_tool_result"
                    | "bash_code_execution_tool_result"
                    | "text_editor_code_execution_tool_result"
                    | "mcp_tool_result" => {
                        if gateway_ir::restore_anthropic_opaque_tool_block(cb_val, &id_map) {
                            return (true, false, Vec::new());
                        }
                    }
                    _ => {}
                }
                (false, false, Vec::new())
            }
            "content_block_delta" => {
                let Some(idx) = idx else {
                    return (false, false, Vec::new());
                };
                let Some(delta) = event.get_mut("delta").and_then(Value::as_object_mut) else {
                    return (false, false, Vec::new());
                };
                let dtype = delta
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let (kind, field, is_json) = match dtype.as_str() {
                    "text_delta" => (PathRestoreBlockKind::Text, "text", false),
                    "thinking_delta" => (PathRestoreBlockKind::Thinking, "thinking", false),
                    "input_json_delta" => (PathRestoreBlockKind::ToolUse, "partial_json", true),
                    // Flush any held thinking tail BEFORE emitting `signature_delta` so a
                    // `thinking_delta` can never be reordered after `signature_delta`.
                    "signature_delta" => {
                        let extras = self.flush_path_restorer(idx).into_iter().collect();
                        return (false, false, extras);
                    }
                    _ => return (false, false, Vec::new()),
                };
                self.path_block_kinds.insert(idx, kind);
                if let Some(orig) = delta.get(field).and_then(Value::as_str).map(str::to_owned) {
                    if !orig.is_empty() {
                        let force_win_forward = is_json
                            && self
                                .path_tool_win_forward_slash
                                .get(&idx)
                                .copied()
                                .unwrap_or(false);
                        let restorer = self.path_restorers.entry(idx).or_default();
                        let next = restorer.push_with_win_forward_slash(
                            &orig,
                            &id_map,
                            is_json,
                            force_win_forward,
                        );
                        if next.is_empty() {
                            return (true, true, Vec::new());
                        }
                        if next != orig {
                            delta.insert(field.to_owned(), Value::String(next));
                            return (true, false, Vec::new());
                        }
                    }
                }
                (false, false, Vec::new())
            }
            "content_block_stop" => {
                let extras = idx
                    .and_then(|i| self.flush_path_restorer(i))
                    .into_iter()
                    .collect();
                (false, false, extras)
            }
            "message_stop" | "error" => {
                let extras = self.flush_all_path_restorers();
                (false, false, extras)
            }
            _ => (false, false, Vec::new()),
        }
    }

    fn flush_path_restorer(&mut self, idx: usize) -> Option<Bytes> {
        let id_map = self.text_path_id_map.clone()?;
        let force_win_forward = self
            .path_tool_win_forward_slash
            .remove(&idx)
            .unwrap_or(false);
        let mut restorer = self.path_restorers.remove(&idx)?;
        let kind = self
            .path_block_kinds
            .remove(&idx)
            .unwrap_or(PathRestoreBlockKind::Text);
        let is_json = kind == PathRestoreBlockKind::ToolUse;
        let tail =
            restorer.flush_with_win_forward_slash(&id_map, is_json, is_json && force_win_forward);
        if tail.is_empty() {
            return None;
        }
        // If persona masking is also active on text/thinking blocks, feed the flushed path-restored
        // tail through the block's persona masker so masked phrases cannot split across the flush.
        let tail = if let Some(cfg) = self.config.persona_mask.clone() {
            match kind {
                PathRestoreBlockKind::Text | PathRestoreBlockKind::Thinking => {
                    let btype = if kind == PathRestoreBlockKind::Thinking {
                        "thinking"
                    } else {
                        "text"
                    };
                    self.persona_block_types
                        .insert(idx, CompactString::const_new(btype));
                    let masker = self
                        .persona_maskers
                        .entry(idx)
                        .or_insert_with(|| PersonaTextStreamMasker::new(cfg));
                    let masked = masker.push(&tail);
                    if masked.is_empty() {
                        return None;
                    }
                    masked
                }
                PathRestoreBlockKind::ToolUse => tail,
            }
        } else {
            tail
        };
        let delta = match kind {
            PathRestoreBlockKind::Text => {
                serde_json::json!({ "type": "text_delta", "text": tail })
            }
            PathRestoreBlockKind::Thinking => {
                serde_json::json!({ "type": "thinking_delta", "thinking": tail })
            }
            PathRestoreBlockKind::ToolUse => {
                serde_json::json!({ "type": "input_json_delta", "partial_json": tail })
            }
        };
        let mut payload = Map::new();
        payload.insert(
            "type".to_owned(),
            Value::String("content_block_delta".to_owned()),
        );
        payload.insert("index".to_owned(), Value::from(idx as u64));
        payload.insert("delta".to_owned(), delta);
        Some(serialize_sse_frame(
            "content_block_delta",
            &Value::Object(payload),
        ))
    }

    pub(super) fn flush_all_path_restorers(&mut self) -> Vec<Bytes> {
        let indices: Vec<usize> = self.path_restorers.keys().copied().collect();
        let mut out = Vec::new();
        for idx in indices {
            if let Some(frame) = self.flush_path_restorer(idx) {
                out.push(frame);
            }
        }
        out
    }

    pub(super) fn apply_persona_mask_to_event(
        &mut self,
        event_type: &str,
        event: &mut Value,
    ) -> (bool, bool, Vec<Bytes>) {
        let Some(cfg) = self.config.persona_mask.clone() else {
            return (false, false, Vec::new());
        };
        let idx = event
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok());

        match event_type {
            "content_block_start" => {
                let Some(idx) = idx else {
                    return (false, false, Vec::new());
                };
                let Some(cb) = event
                    .get_mut("content_block")
                    .and_then(Value::as_object_mut)
                else {
                    return (false, false, Vec::new());
                };
                let btype = cb
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if btype == "text" || btype == "thinking" {
                    self.persona_block_types
                        .insert(idx, CompactString::from(btype.as_str()));
                    let masker = self
                        .persona_maskers
                        .entry(idx)
                        .or_insert_with(|| PersonaTextStreamMasker::new(cfg));
                    let field = if btype == "text" { "text" } else { "thinking" };
                    if let Some(orig) = cb.get(field).and_then(Value::as_str).map(str::to_owned) {
                        if !orig.is_empty() {
                            let next = masker.push(&orig);
                            if next != orig {
                                cb.insert(field.to_owned(), Value::String(next));
                                return (true, false, Vec::new());
                            }
                        }
                    }
                }
                (false, false, Vec::new())
            }
            "content_block_delta" => {
                let Some(idx) = idx else {
                    return (false, false, Vec::new());
                };
                let Some(delta) = event.get_mut("delta").and_then(Value::as_object_mut) else {
                    return (false, false, Vec::new());
                };
                let dtype = delta
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let (btype, field) = match dtype.as_str() {
                    "text_delta" => ("text", "text"),
                    "thinking_delta" => ("thinking", "thinking"),
                    "signature_delta" => {
                        let extras = self.flush_persona_masker(idx).into_iter().collect();
                        return (false, false, extras);
                    }
                    _ => return (false, false, Vec::new()),
                };
                self.persona_block_types
                    .insert(idx, CompactString::const_new(btype));
                let masker = self
                    .persona_maskers
                    .entry(idx)
                    .or_insert_with(|| PersonaTextStreamMasker::new(cfg));
                if let Some(orig) = delta.get(field).and_then(Value::as_str).map(str::to_owned) {
                    if !orig.is_empty() {
                        let next = masker.push(&orig);
                        if next.is_empty() {
                            return (true, true, Vec::new());
                        }
                        if next != orig {
                            delta.insert(field.to_owned(), Value::String(next));
                            return (true, false, Vec::new());
                        }
                    }
                }
                (false, false, Vec::new())
            }
            "content_block_stop" => {
                let extras = idx
                    .and_then(|i| self.flush_persona_masker(i))
                    .into_iter()
                    .collect();
                (false, false, extras)
            }
            "message_stop" | "error" => {
                let extras = self.flush_all_persona_maskers();
                (false, false, extras)
            }
            _ => (false, false, Vec::new()),
        }
    }

    fn flush_persona_masker(&mut self, idx: usize) -> Option<Bytes> {
        let mut masker = self.persona_maskers.remove(&idx)?;
        let btype = self.persona_block_types.remove(&idx);
        let tail = masker.flush();
        if tail.is_empty() {
            return None;
        }
        let delta = if btype.as_deref() == Some("thinking") {
            serde_json::json!({ "type": "thinking_delta", "thinking": tail })
        } else {
            serde_json::json!({ "type": "text_delta", "text": tail })
        };
        let mut payload = Map::new();
        payload.insert(
            "type".to_owned(),
            Value::String("content_block_delta".to_owned()),
        );
        payload.insert("index".to_owned(), Value::from(idx as u64));
        payload.insert("delta".to_owned(), delta);
        Some(serialize_sse_frame(
            "content_block_delta",
            &Value::Object(payload),
        ))
    }

    pub(super) fn flush_all_persona_maskers(&mut self) -> Vec<Bytes> {
        let indices: Vec<usize> = self.persona_maskers.keys().copied().collect();
        let mut out = Vec::new();
        for idx in indices {
            if let Some(frame) = self.flush_persona_masker(idx) {
                out.push(frame);
            }
        }
        out
    }
}
