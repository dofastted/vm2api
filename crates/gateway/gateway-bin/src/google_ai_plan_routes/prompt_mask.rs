use bytes::Bytes;
use gateway_ir::FlatUsage;
use gateway_platform::gemini_native::native_plan_prompt_audit;
use gateway_platform::google_interactions::GoogleAiPlanConfig;
use gateway_proto::{
    PersonaHideConfig, PersonaResponseMaskConfig, PersonaTextStreamMasker,
    mask_persona_response_text, parse_sse_frame_event,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct NativePromptMask {
    hide: Option<PersonaHideConfig>,
    mask: Option<PersonaResponseMaskConfig>,
    pending: BTreeMap<(u64, bool), PersonaTextStreamMasker>,
}

impl NativePromptMask {
    pub(super) fn new(enabled: bool, cfg: &GoogleAiPlanConfig, caller: Option<&str>) -> Self {
        if !enabled {
            return Self::default();
        }
        let (hide, mask) = native_plan_prompt_audit(cfg, caller);
        Self {
            hide,
            mask,
            ..Self::default()
        }
    }

    pub(super) fn interaction(&self, interaction: &mut Value) {
        if let Some(mask) = &self.mask {
            mask_output(interaction, mask);
        }
        let Some(hide) = &self.hide else { return };
        let (input, _, cached) = super::extract_interactions_usage(interaction);
        let mut usage = FlatUsage {
            input_tokens: Some(input),
            cache_read_input_tokens: Some(cached),
            ..Default::default()
        };
        if !gateway_upstream::apply_persona_hide_to_flat_usage(&mut usage, hide) {
            return;
        }
        let net_cached = usage.cache_read_input_tokens.unwrap_or_default();
        let net_input = usage
            .input_tokens
            .unwrap_or_default()
            .saturating_add(net_cached);
        let removed = input.saturating_add(cached).saturating_sub(net_input);
        let wire = &mut interaction["usage"];
        wire["total_input_tokens"] = net_input.into();
        if cached > 0 {
            wire["total_cached_tokens"] = net_cached.into();
        }
        if let Some(total) = wire["total_tokens"].as_u64() {
            wire["total_tokens"] = total.saturating_sub(removed).into();
        }
    }

    pub(super) fn error_message(&self, text: &str) -> String {
        match &self.mask {
            Some(mask) => mask_persona_response_text(text, mask).0,
            None => text.to_owned(),
        }
    }

    pub(super) fn error_body(&self, body: &mut Vec<u8>) {
        let Some(mask) = &self.mask else { return };
        if let Ok(mut value) = serde_json::from_slice::<Value>(body) {
            mask_output(&mut value, mask);
            *body = value.to_string().into_bytes();
        } else {
            *body = self
                .error_message(&String::from_utf8_lossy(body))
                .into_bytes();
        }
    }

    pub(super) fn frame(
        &mut self,
        frame: Bytes,
        observe: impl FnOnce(&Value),
    ) -> Result<Bytes, ()> {
        let Some((_, data)) = parse_sse_frame_event(&frame) else {
            return Ok(frame);
        };
        if data.trim() == "[DONE]" || data.trim().is_empty() {
            return Ok(frame);
        }
        let Ok(mut event) = serde_json::from_str::<Value>(&data) else {
            return if self.mask.is_some() {
                Err(())
            } else {
                Ok(frame)
            };
        };
        if self.mask.is_none() && self.hide.is_none() {
            observe(&event);
            return Ok(frame);
        }
        let index = event["index"].as_u64().unwrap_or_default();
        let mut output = String::new();
        if let Some(interaction) = event.get_mut("interaction") {
            self.interaction(interaction);
        }
        if let Some(mask) = &self.mask {
            match event["event_type"].as_str() {
                Some("step.start") => {
                    let thought = event["step"]["type"] == "thought";
                    let field = if thought { "summary" } else { "content" };
                    if let Some(parts) = event["step"][field].as_array_mut() {
                        for part in parts {
                            if let Some(Value::String(text)) = part.get_mut("text") {
                                push_text(&mut self.pending, mask, index, thought, text)?;
                            }
                        }
                    }
                }
                Some("step.delta" | "content.delta") => {
                    let thought = event["delta"]["type"] == "thought_summary";
                    let path = if thought {
                        "/delta/content/text"
                    } else {
                        "/delta/text"
                    };
                    if let Some(Value::String(text)) = event.pointer_mut(path) {
                        push_text(&mut self.pending, mask, index, thought, text)?;
                    }
                }
                Some("step.stop" | "content.stop" | "interaction.completed") => {
                    let complete = event["event_type"] == "interaction.completed";
                    self.pending.retain(|&(idx, thought), masker| {
                        if !complete && idx != index { return true; }
                        let tail = masker.flush();
                        if !tail.is_empty() {
                            let delta = if thought {
                                json!({"type":"thought_summary","content":{"type":"text","text":tail}})
                            } else { json!({"type":"text","text":tail}) };
                            let flush = json!({"event_type":"step.delta","index":idx,"delta":delta});
                            output.push_str(&format!("data: {flush}\n\n"));
                        }
                        false
                    });
                }
                _ => {}
            }
            for key in ["step", "content", "error"] {
                if key == "step" && event["event_type"] == "step.start" {
                    continue;
                }
                if let Some(value) = event.get_mut(key) {
                    mask_output(value, mask);
                }
            }
        }
        observe(&event);
        for line in std::str::from_utf8(&frame).map_err(|_| ())?.lines() {
            if !line.is_empty() && !line.trim_start().starts_with("data:") {
                output.push_str(line);
                output.push('\n');
            }
        }
        output.push_str(&format!("data: {event}\n\n"));
        Ok(Bytes::from(output))
    }
}

fn push_text(
    pending: &mut BTreeMap<(u64, bool), PersonaTextStreamMasker>,
    mask: &PersonaResponseMaskConfig,
    index: u64,
    thought: bool,
    text: &mut String,
) -> Result<(), ()> {
    let key = (index, thought);
    if pending.len() >= 64 && !pending.contains_key(&key) {
        return Err(());
    }
    let masker = pending
        .entry(key)
        .or_insert_with(|| PersonaTextStreamMasker::new(mask.clone()));
    *text = masker.push(text);
    Ok(())
}

// Only visit output-bearing fields. Tool arguments, signatures and caller input are opaque.
fn mask_output(value: &mut Value, mask: &PersonaResponseMaskConfig) {
    match value {
        Value::String(text) => *text = mask_persona_response_text(text, mask).0,
        Value::Array(items) => {
            for item in items {
                mask_output(item, mask);
            }
        }
        Value::Object(obj) => {
            for key in [
                "outputs",
                "steps",
                "content",
                "summary",
                "thought",
                "text",
                "system_instruction",
                "message",
                "error",
            ] {
                if let Some(item) = obj.get_mut(key) {
                    mask_output(item, mask);
                }
            }
        }
        _ => {}
    }
}
