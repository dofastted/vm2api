use super::*;
use base64::Engine;
use gateway_proto::sse::{Utf8SseFrameDecoder, parse_sse_frame_event};
use gateway_upstream::{
    DEFAULT_MAX_IMAGE_DIMENSION_PX, DEFAULT_MAX_REMOTE_IMAGE_BYTES, validate_image_dimensions,
};
use std::collections::BTreeMap;

fn valid_image(data: &str) -> Option<&'static str> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    if bytes.len() > DEFAULT_MAX_REMOTE_IMAGE_BYTES {
        return None;
    }
    let mime = super::super::image_params::detect_image_magic_mime(&bytes, false).ok()?;
    validate_image_dimensions(&bytes, DEFAULT_MAX_IMAGE_DIMENSION_PX).ok()?;
    match mime {
        "image/png" if bytes.ends_with(b"IEND\xaeB`\x82") => Some(mime),
        "image/jpeg" if bytes.ends_with(&[0xff, 0xd9]) => Some(mime),
        "image/webp"
            if u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize + 8
                == bytes.len() =>
        {
            Some(mime)
        }
        _ => None,
    }
}

pub(super) fn validate_references(body: &Value) -> Option<()> {
    for entry in body["images"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(body.get("mask"))
    {
        let url = entry.as_str().or_else(|| entry["image_url"].as_str())?;
        let (mime, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
        if valid_image(data)? != mime {
            return None;
        }
    }
    Some(())
}

fn failure(kind: &str) -> bool {
    kind == "error" || kind.ends_with(".failed") || kind.ends_with(".error")
}

fn check_envelope(v: &Value, model: &str, allow_codex_label: bool) -> Result<(), &'static str> {
    if !v.is_object()
        || !v["error"].is_null()
        || !v["response"]["error"].is_null()
        || v["response"]["status"] == "failed"
        || v["errors"]
            .as_array()
            .is_some_and(|errors| !errors.is_empty())
        || v["success"] == false
        || v["ok"] == false
        || v["type"].as_str().is_some_and(failure)
        || v.get("status").is_some_and(|s| {
            matches!(
                s.as_str(),
                Some("failed" | "error" | "cancelled" | "incomplete")
            ) || s.as_u64().is_some_and(|n| n >= 400)
        })
    {
        return Err("invalid_envelope");
    }
    if let Some(reported) = v.get("model") {
        let name = reported.as_str().ok_or("invalid_model_type")?;
        if allow_codex_label && name == "gpt-image-2-codex" {
            return Ok(());
        }
        if gateway_ir::resolve_image_model(name).is_none_or(|spec| spec.id != model) {
            return Err("model_mismatch");
        }
    }
    Ok(())
}

fn product(row: &Value) -> Option<&str> {
    if [
        "preview",
        "partial_image",
        "partial_image_b64",
        "reference",
        "mask",
        "thumbnail",
    ]
    .iter()
    .any(|k| row.get(k).is_some())
        || row.get("type").is_some_and(|v| {
            !matches!(
                v.as_str(),
                Some("image" | "image_generation.completed" | "image_edit.completed")
            )
        })
    {
        return None;
    }
    match (row.get("b64_json"), row.get("url")) {
        (Some(v), None) => {
            let b64 = v.as_str()?;
            valid_image(b64)?;
            Some(b64)
        }
        (None, Some(v)) => {
            let url = url::Url::parse(v.as_str()?).ok()?;
            let host = url.host_str()?;
            (url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
                && url.path().len() > 1
                && (host.ends_with(".oaiusercontent.com")
                    || host == "oaidalleapiprodscus.blob.core.windows.net"
                    || host == "lh3.googleusercontent.com"))
                .then(|| v.as_str())
                .flatten()
        }
        _ => None,
    }
}

fn output_slot(row: &Value, fallback: Option<usize>, n: u32) -> Option<String> {
    let index = row.get("output_index").or_else(|| row.get("index"));
    if let Some(v) = index {
        let i = v.as_u64()?;
        if i >= u64::from(n) || row.get("index").is_some_and(|other| other != v) {
            return None;
        }
        return Some(format!("i{i}"));
    }
    if let Some(v) = row.get("id") {
        return Some(format!("id:{}", v.as_str().filter(|id| !id.is_empty())?));
    }
    Some(format!("i{}", fallback?))
}

pub(super) fn validate_json(payload: &mut Value, model: &str, n: u32) -> Result<(), &'static str> {
    // Codex reports a shared backend label for these two models in the JSON envelope.
    // It is not an input alias or a product identity. Billing uses the requested model.
    let allow_codex_label = matches!(model, "gpt-image-2" | "gpt-image-2.6-flare");
    check_envelope(payload, model, allow_codex_label)?;
    let mut slots = BTreeMap::new();
    let mut rows = Vec::new();
    let data = payload["data"].as_array().ok_or("invalid_data")?;
    for (idx, row) in data.iter().enumerate() {
        check_envelope(row, model, false)?;
        let content = product(row).ok_or("invalid_product")?;
        let slot = output_slot(row, Some(idx), n).ok_or("invalid_output_slot")?;
        if let Some(prev) = slots.insert(slot, content) {
            if prev != content {
                return Err("conflicting_output_slot");
            }
            continue;
        }
        rows.push(row.clone());
        if rows.len() > n as usize {
            return Err("too_many_images");
        }
    }
    if rows.is_empty() {
        return Err("no_images");
    }
    payload["data"] = Value::Array(rows);
    Ok(())
}

#[derive(Default)]
struct ImageEvents {
    slots: BTreeMap<String, String>,
    output: Vec<u8>,
    boundaries: Vec<usize>,
    done: bool,
    usage: Option<Value>,
}

impl ImageEvents {
    fn push(&mut self, frame: &[u8], model: &str, n: u32) -> Option<()> {
        let text = std::str::from_utf8(frame).ok()?;
        if text.lines().any(|line| {
            line.strip_prefix("event:")
                .is_some_and(|k| failure(k.trim()))
        }) {
            return None;
        }
        let Some((name, data)) = parse_sse_frame_event(frame) else {
            return Some(());
        };
        if data.trim() == "[DONE]" {
            self.done = true;
            return Some(());
        }
        if self.done {
            return None;
        }
        let v: Value = serde_json::from_str(&data).ok()?;
        check_envelope(&v, model, false).ok()?;
        let kind = v["type"].as_str().or(name.as_deref()).unwrap_or_default();
        if name.as_deref().is_some_and(|s| s != "message" && s != kind) {
            return None;
        }
        if let Some(usage) = v.get("usage") {
            self.usage = Some(usage.clone());
        }
        if matches!(kind, "image_generation.completed" | "image_edit.completed") {
            let slot = output_slot(&v, (n == 1).then_some(0), n)?;
            let content = product(&v)?;
            if let Some(prev) = self.slots.get(&slot) {
                return (prev == content).then_some(());
            }
            if self.slots.len() >= n as usize {
                return None;
            }
            self.slots.insert(slot, content.to_owned());
            self.output.extend_from_slice(frame);
            if !text.ends_with("\n\n") && !text.ends_with("\r\n\r\n") {
                self.output.extend_from_slice(b"\n\n");
            }
            self.boundaries.push(self.output.len());
        } else if v.get("b64_json").is_some() || v.get("url").is_some() {
            return None;
        } else if matches!(
            kind,
            "image_generation.partial_image"
                | "image_edit.partial_image"
                | "image_generation.in_progress"
                | "image_edit.in_progress"
        ) {
            self.output.extend_from_slice(frame);
        }
        Some(())
    }
}

struct EventReader {
    decoder: Utf8SseFrameDecoder,
    events: ImageEvents,
    remaining: usize,
    body: CodexBodyStream,
}

impl EventReader {
    fn new(body: CodexBodyStream) -> Self {
        Self {
            decoder: Utf8SseFrameDecoder::new(MAX_ACTION_RESPONSE_BYTES),
            events: ImageEvents::default(),
            remaining: MAX_ACTION_RESPONSE_BYTES,
            body,
        }
    }

    async fn advance(&mut self, bill: &mut Settlement) -> Result<bool, Response> {
        let next = self.body.next_chunk().await;
        let eof = next.is_none();
        let frames = if let Some(chunk) = next {
            let chunk = chunk.map_err(|_| broken())?;
            self.remaining = self.remaining.checked_sub(chunk.len()).ok_or_else(broken)?;
            self.decoder.push(&chunk).map_err(|_| broken())?
        } else {
            self.decoder.finish().into_iter().collect()
        };
        for frame in frames {
            self.events
                .push(&frame, bill.quote.model, bill.quote.requested_n)
                .ok_or_else(broken)?;
            bill.usage = self
                .events
                .usage
                .as_ref()
                .and_then(gateway_upstream::ImageTokens::openai);
        }
        if eof && self.events.slots.is_empty() {
            return Err(broken());
        }
        if eof && self.events.done {
            self.events.output.extend_from_slice(b"data: [DONE]\n\n");
        }
        Ok(eof)
    }
}

pub(super) async fn read_sse(
    body: CodexBodyStream,
    bill: &mut Settlement,
) -> Result<(Vec<u8>, Vec<usize>), Response> {
    let mut reader = EventReader::new(body);
    while !reader.advance(bill).await? {}
    Ok((reader.events.output, reader.events.boundaries))
}

/// At most one unacknowledged batch. An upstream failure invalidates even previously
/// written products, while a downstream cancellation retains the confirmed subset.
pub(super) async fn stream_fixed(
    body: CodexBodyStream,
    mut bill: Settlement,
    connection: GatewayConnection,
    deadline: Instant,
    lease: LeaseGuard,
) -> Result<Response, Response> {
    let mut reader = EventReader::new(body);
    let mut eof = false;
    while !eof && reader.events.output.is_empty() {
        eof = reader.advance(&mut bill).await?;
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(1);
    tokio::spawn(async move {
        let mut count = 0;
        let result = tokio::time::timeout_at(deadline, async {
            loop {
                if !reader.events.output.is_empty() {
                    let data = std::mem::take(&mut reader.events.output);
                    let size = data.len();
                    let boundaries = std::mem::take(&mut reader.events.boundaries);
                    let (bytes, receipt) = connection.track(data, deadline);
                    if tx.send(Ok(bytes)).await.is_err() {
                        return "cancelled";
                    }
                    let written = receipt.await.unwrap_or(0);
                    count += boundaries.partition_point(|end| *end <= written) as u32;
                    if written < size {
                        return "cancelled";
                    }
                }
                if eof {
                    return "success";
                }
                tokio::select! {
                    biased;
                    _=tx.closed()=>return "cancelled",
                    next=reader.advance(&mut bill)=>match next {
                        Ok(done)=>eof=done,
                        Err(_)=>return "failed",
                    }
                }
            }
        })
        .await
        .unwrap_or("failed");
        bill.outcome = result;
        if result == "success" {
            lease.commit();
            lease.release_ok(None, None, None);
        } else if result == "failed" {
            lease.release_failure(
                scheduler_proto::ReleaseOutcome::Error,
                action_failure_report(502, Some("image_stream_failed"), None, None, None, None),
                None,
            );
            let _ = tx.try_send(Ok(bytes::Bytes::from_static(
                b"event: error\ndata: {\"type\":\"error\",\"code\":\"image_stream_failed\"}\n\n",
            )));
        }
        bill.finish(count);
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    });
    Ok((
        [
            (header::CONTENT_TYPE, "text/event-stream; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_codex_backend_label_is_scoped_to_the_json_envelope() {
        let label = "gpt-image-2-codex";
        let model = "gpt-image-2.6-flare";
        let row = json!({"url":"https://files.oaiusercontent.com/test.png"});
        let mut payload = json!({"model": label, "data": [row]});
        assert!(gateway_ir::resolve_image_model(label).is_none());
        for other in ["gemini-3.1-flash-image", "gpt-image-2.6-sunburst"] {
            assert_eq!(validate_json(&mut payload, other, 1), Err("model_mismatch"));
        }
        payload["data"][0]["model"] = json!(label);
        assert_eq!(validate_json(&mut payload, model, 1), Err("model_mismatch"));
        payload["data"] = json!([row, row]);
        assert_eq!(
            validate_json(&mut payload, model, 1),
            Err("too_many_images")
        );
        payload["data"] = json!([{"b64_json":""}]);
        assert_eq!(
            validate_json(&mut payload, model, 1),
            Err("invalid_product")
        );
    }

    #[test]
    fn image_delivery_split_unicode_duplicate_preview_and_failures() {
        let mut decoder = Utf8SseFrameDecoder::new(8192);
        let model = "gpt-image-2.6-flare";
        let mut events = ImageEvents::default();
        let preview =
            b"data: {\"type\":\"image_generation.partial_image\",\"partial_image_b64\":\"a\"}\n\n";
        events.push(preview, model, 1).unwrap();
        assert!(events.boundaries.is_empty());
        let frame = "event: image_generation.completed\r\ndata: {\"revised_prompt\":\"图\",\r\ndata: \"url\":\"https://files.oaiusercontent.com/test.png\"}\r\n\r\n";
        for byte in frame.repeat(2).bytes() {
            for complete in decoder.push(&[byte]).unwrap() {
                events.push(&complete, model, 1).unwrap();
            }
        }
        assert_eq!(events.boundaries.len(), 1);
        assert!(
            events
                .push(b"event: image_generation.failed\ndata: {}\n\n", model, 1)
                .is_none()
        );
        for entry in [
            json!({"b64_json":""}),
            json!({"b64_json":"iVBORw0KGgo="}),
            json!({"url":"http://untrusted.test/"}),
            json!({"type":"preview","url":"https://files.oaiusercontent.com/x"}),
        ] {
            assert!(validate_json(&mut json!({"data":[entry]}), model, 1).is_err());
        }
    }
}
