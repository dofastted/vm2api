use super::{HealthProbeDecision, HealthProbeProtocol};
use crate::wire::anthropic::{
    AnthropicResponseRenderer, AnthropicStreamEncoder, generate_warmup_message_id,
};
use crate::wire::gemini::{GeminiResponseRenderer, GeminiStreamEncoder};
use crate::wire::openai_chat::{OpenAiChatResponseRenderer, OpenAiChatStreamEncoder};
use crate::wire::openai_responses::{
    OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder,
};
use crate::wire::{
    ClientResponseRenderer, ClientStreamEncoder, RenderedClientResponse, ResponseIds, WireError,
};
use bytes::{Bytes, BytesMut};
use gateway_ir::{
    CollectedFlatResponse, FlatBlock, FlatRole, FlatStopReason, FlatStreamEvent, FlatUsage,
};
use http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000)
}

fn build_collected_response(
    protocol: HealthProbeProtocol,
    decision: &HealthProbeDecision,
) -> CollectedFlatResponse {
    let message_id = match protocol {
        HealthProbeProtocol::AnthropicMessages => generate_warmup_message_id(),
        HealthProbeProtocol::OpenAiChat => ResponseIds::default().synth("chatcmpl-", 0),
        HealthProbeProtocol::OpenAiCompletions => ResponseIds::default().synth("cmpl-", 0),
        HealthProbeProtocol::OpenAiResponses | HealthProbeProtocol::GoogleGemini => {
            ResponseIds::default().synth("resp_", 0)
        }
    };
    CollectedFlatResponse {
        message_id,
        model: decision.model.clone(),
        role: FlatRole::Assistant,
        blocks: vec![FlatBlock::Text {
            text: decision.reply_text.clone(),
            signature: None,
            phase: None,
        }],
        stop_reason: FlatStopReason::EndTurn,
        usage: FlatUsage {
            input_tokens: Some(decision.input_tokens),
            output_tokens: Some(decision.output_tokens),
            ..FlatUsage::default()
        },
        ..CollectedFlatResponse::default()
    }
}

fn encode_stream_with_encoder(
    mut encoder: Box<dyn ClientStreamEncoder>,
    decision: &HealthProbeDecision,
    message_id: String,
) -> Result<RenderedClientResponse, WireError> {
    let mut out = BytesMut::new();
    let usage = FlatUsage {
        input_tokens: Some(decision.input_tokens),
        output_tokens: Some(decision.output_tokens),
        ..FlatUsage::default()
    };
    encoder.encode(
        FlatStreamEvent::MessageStart {
            message_id,
            model: decision.model.clone(),
            role: FlatRole::Assistant,
        },
        &mut out,
    )?;
    encoder.encode(FlatStreamEvent::Usage(usage), &mut out)?;
    encoder.encode(
        FlatStreamEvent::TextDelta {
            index: 0,
            text: decision.reply_text.clone(),
            phase: None,
        },
        &mut out,
    )?;
    encoder.encode(
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
        &mut out,
    )?;
    encoder.finish(&mut out)?;

    let mut headers = HeaderMap::new();
    if let Ok(ct) = HeaderValue::from_str(encoder.content_type()) {
        headers.insert(http::header::CONTENT_TYPE, ct);
    }
    if encoder.content_type().starts_with("text/event-stream") {
        headers.insert(
            http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        );
        headers.insert(
            http::header::CONNECTION,
            HeaderValue::from_static("keep-alive"),
        );
    }
    Ok(RenderedClientResponse {
        status: StatusCode::OK,
        headers,
        body: out.freeze(),
    })
}

pub fn render_health_probe_http_response(
    protocol: HealthProbeProtocol,
    decision: &HealthProbeDecision,
    stream: bool,
    gemini_alt_sse: bool,
) -> Result<RenderedClientResponse, WireError> {
    let collected = build_collected_response(protocol, decision);
    if !stream {
        return match protocol {
            HealthProbeProtocol::AnthropicMessages => AnthropicResponseRenderer.render(&collected),
            HealthProbeProtocol::OpenAiChat => OpenAiChatResponseRenderer.render(&collected),
            HealthProbeProtocol::OpenAiResponses => {
                OpenAiResponsesResponseRenderer.render(&collected)
            }
            HealthProbeProtocol::GoogleGemini => GeminiResponseRenderer.render(&collected),
            HealthProbeProtocol::OpenAiCompletions => {
                let body = Bytes::from(
                    serde_json::to_vec(&json!({
                        "id": collected.message_id,
                        "object": "text_completion",
                        "created": unix_timestamp_secs(),
                        "model": decision.model,
                        "choices": [{
                            "text": decision.reply_text,
                            "index": 0,
                            "logprobs": Value::Null,
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": decision.input_tokens,
                            "completion_tokens": decision.output_tokens,
                            "total_tokens": decision.input_tokens + decision.output_tokens
                        }
                    }))
                    .unwrap_or_default(),
                );
                Ok(RenderedClientResponse::json(StatusCode::OK, body))
            }
        };
    }

    match protocol {
        HealthProbeProtocol::AnthropicMessages => encode_stream_with_encoder(
            Box::new(AnthropicStreamEncoder::new()),
            decision,
            collected.message_id,
        ),
        HealthProbeProtocol::OpenAiChat => encode_stream_with_encoder(
            Box::new(OpenAiChatStreamEncoder::new()),
            decision,
            collected.message_id,
        ),
        HealthProbeProtocol::OpenAiResponses => encode_stream_with_encoder(
            Box::new(OpenAiResponsesStreamEncoder::new_sse()),
            decision,
            collected.message_id,
        ),
        HealthProbeProtocol::GoogleGemini => encode_stream_with_encoder(
            Box::new(GeminiStreamEncoder::new(gemini_alt_sse)),
            decision,
            collected.message_id,
        ),
        HealthProbeProtocol::OpenAiCompletions => {
            let chunk = serde_json::to_string(&json!({
                "id": collected.message_id,
                "object": "text_completion",
                "model": decision.model,
                "choices": [{
                    "text": decision.reply_text,
                    "index": 0,
                    "finish_reason": "stop"
                }]
            }))
            .unwrap_or_default();
            let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            let mut headers = HeaderMap::new();
            headers.insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream; charset=utf-8"),
            );
            headers.insert(
                http::header::CACHE_CONTROL,
                HeaderValue::from_static("no-cache"),
            );
            headers.insert(
                http::header::CONNECTION,
                HeaderValue::from_static("keep-alive"),
            );
            Ok(RenderedClientResponse {
                status: StatusCode::OK,
                headers,
                body: Bytes::from(sse.into_bytes()),
            })
        }
    }
}

pub fn render_health_probe_ws_frames(
    decision: &HealthProbeDecision,
) -> Result<Vec<Bytes>, WireError> {
    let rendered = encode_stream_with_encoder(
        Box::new(OpenAiResponsesStreamEncoder::new_websocket()),
        decision,
        String::new(),
    )?;
    let raw = String::from_utf8_lossy(&rendered.body);
    let frames = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| Bytes::from(format!("{line}\n").into_bytes()))
        .collect();
    Ok(frames)
}
