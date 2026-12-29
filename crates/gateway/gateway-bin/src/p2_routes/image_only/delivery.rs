use super::*;
use base64::Engine;
use gateway_proto::sse::{Utf8SseFrameDecoder, parse_sse_frame_event};
use gateway_upstream::{
    DEFAULT_MAX_IMAGE_DIMENSION_PX, DEFAULT_MAX_REMOTE_IMAGE_BYTES, validate_image_dimensions,
};
use std::collections::BTreeMap;

fn valid_image(data: &str, allow_gif: bool) -> Option<&'static str> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    if bytes.len() > DEFAULT_MAX_REMOTE_IMAGE_BYTES {
        return None;
    }
    let mime = super::super::image_params::detect_image_magic_mime(&bytes, allow_gif).ok()?;
    validate_image_dimensions(&bytes, DEFAULT_MAX_IMAGE_DIMENSION_PX).ok()?;
    match mime {
        "image/png" if bytes.ends_with(b"IEND\xaeB`\x82") => Some(mime),
        "image/jpeg" if bytes.ends_with(&[0xff, 0xd9]) => Some(mime),
        // The last block's terminator, then the GIF trailer.
        "image/gif" if bytes.ends_with(&[0x00, 0x3b]) => Some(mime),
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
        if valid_image(data, false)? != mime {
            return None;
        }
    }
    Some(())
}

fn failure(kind: &str) -> bool {
    kind == "error" || kind.ends_with(".failed") || kind.ends_with(".error")
}

fn log_label(value: &Value) -> String {
    clean_label(value.as_str().unwrap_or_default())
}

fn clean_label(value: &str) -> String {
    let label: String = value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
        .take(64)
        .collect();
    if label.is_empty() {
        return "-".to_owned();
    }
    label
}

pub(in crate::p2_routes) fn media_type(headers: &HeaderMap) -> &str {
    // Parameters can contain arbitrary strings (e.g. multipart boundaries).
    let mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(str::trim)
        .unwrap_or_default();
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b))
    };
    match mime.split_once('/') {
        Some((kind, subtype)) if mime.len() <= 64 && valid(kind) && valid(subtype) => mime,
        _ => "-",
    }
}

// Carry only bounded labels across the async read boundary, never the rejected payload.
#[derive(Debug)]
pub(super) struct Rejection {
    reason: &'static str,
    upstream_model: String,
    error_code: String,
    error_type: String,
}

impl Rejection {
    fn new(reason: &'static str, value: &Value) -> Self {
        let error = if value["error"].is_object() {
            &value["error"]
        } else {
            &value["response"]["error"]
        };
        Self {
            reason,
            upstream_model: log_label(&value["model"]),
            error_code: log_label(&error["code"]),
            error_type: log_label(&error["type"]),
        }
    }

    pub(super) fn warn(
        &self,
        bill: &Settlement,
        format: &'static str,
        reader: Option<&EventReader>,
    ) {
        let eof = reader.filter(|_| self.reason == "eof_without_image");
        tracing::warn!(
            request_id = bill.row.request_id.as_str(),
            model = bill.quote.model,
            reason = self.reason,
            upstream_model = self.upstream_model.as_str(),
            error_code = self.error_code.as_str(),
            error_type = self.error_type.as_str(),
            upstream_content_type = eof.map(|e| e.content_type.as_str()),
            frame_count = eof.map(|r| r.events.frame_count),
            data_frame_count = eof.map(|r| r.events.data_frame_count),
            event_names = eof.map(|r| r.events.event_names.join(",")),
            "rejected upstream image {format}"
        );
    }
}

impl From<&'static str> for Rejection {
    fn from(reason: &'static str) -> Self {
        Self::new(reason, &Value::Null)
    }
}

fn check_result(v: &Value) -> Result<(), &'static str> {
    if v["type"].as_str().is_some_and(failure) {
        return Err("failure_event");
    }
    if !v.is_object()
        || !v["error"].is_null()
        || !v["response"]["error"].is_null()
        || v["response"]["status"] == "failed"
        || v["errors"]
            .as_array()
            .is_some_and(|errors| !errors.is_empty())
        || v["success"] == false
        || v["ok"] == false
        || v.get("status").is_some_and(|s| {
            matches!(
                s.as_str(),
                Some("failed" | "error" | "cancelled" | "incomplete")
            ) || s.as_u64().is_some_and(|n| n >= 400)
        })
    {
        return Err("invalid_envelope");
    }
    Ok(())
}

fn check_envelope(v: &Value, model: &str, allow_codex_label: bool) -> Result<(), &'static str> {
    check_result(v)?;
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
            valid_image(b64, true)?;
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

pub(super) fn validate_json(payload: &mut Value, model: &str, n: u32) -> Result<(), Rejection> {
    // Codex reports a shared backend label in the JSON envelope.
    // It is not an input alias or a product identity. Billing uses the requested model.
    let allow_codex_label = gateway_ir::IMAGE_MODELS
        .iter()
        .any(|spec| spec.id == model && spec.adapter == gateway_ir::ImageAdapter::CodexImages);
    let reject = |reason| Rejection::new(reason, payload);
    check_envelope(payload, model, allow_codex_label).map_err(reject)?;
    let mut slots = BTreeMap::new();
    let mut rows = Vec::new();
    let data = payload["data"]
        .as_array()
        .ok_or_else(|| reject("invalid_data"))?;
    for (idx, row) in data.iter().enumerate() {
        let reject_row = |reason| {
            let mut rejection = Rejection::new(reason, row);
            if row.get("model").is_none() {
                rejection.upstream_model = log_label(&payload["model"]);
            }
            rejection
        };
        check_envelope(row, model, false).map_err(reject_row)?;
        let content = product(row).ok_or_else(|| reject_row("invalid_product"))?;
        let slot =
            output_slot(row, Some(idx), n).ok_or_else(|| reject_row("invalid_output_slot"))?;
        if let Some(prev) = slots.insert(slot, content) {
            if prev != content {
                return Err(reject_row("conflicting_output_slot"));
            }
            continue;
        }
        rows.push(row.clone());
        if rows.len() > n as usize {
            return Err(reject_row("too_many_images"));
        }
    }
    if rows.is_empty() {
        return Err(reject("no_images"));
    }
    payload["data"] = Value::Array(rows);
    Ok(())
}

pub(in crate::p2_routes) fn has_completed_images(payload: &Value) -> bool {
    check_result(payload).is_ok()
        && payload["data"].as_array().is_some_and(|rows| {
            !rows.is_empty()
                && rows
                    .iter()
                    .all(|row| check_result(row).is_ok() && product(row).is_some())
        })
}

pub(in crate::p2_routes) fn render_json_stream(
    mut payload: Value,
    kind: &str,
) -> Result<(Vec<u8>, Vec<usize>), Response> {
    let name = if kind == "edits" {
        "image_edit.completed"
    } else {
        "image_generation.completed"
    };
    let prefix = format!("event: {name}\ndata: ");
    let Value::Array(rows) = payload["data"].take() else {
        return Err(broken());
    };
    let count = rows.len();
    // Deduplication can shift a row onto an explicit index already in use.
    let reserved: Vec<_> = rows
        .iter()
        .filter_map(|row| row.get("output_index").or_else(|| row.get("index")))
        .filter_map(Value::as_u64)
        .collect();
    let mut available = (0..count as u64).filter(|i| !reserved.contains(i));
    let mut output = Vec::new();
    let mut boundaries = Vec::with_capacity(count);
    for (index, mut row) in rows.into_iter().enumerate() {
        let event = row.as_object_mut().ok_or_else(broken)?;
        event.insert("type".into(), name.into());
        if !event.contains_key("index")
            && !event.contains_key("output_index")
            && !event.contains_key("id")
        {
            event.insert(
                "output_index".into(),
                available.next().ok_or_else(broken)?.into(),
            );
        }
        if let Some(created) = payload.get("created") {
            event.entry("created_at").or_insert_with(|| created.clone());
        }
        for field in ["size", "quality", "background", "output_format"] {
            if let Some(value) = payload.get(field) {
                event.entry(field).or_insert_with(|| value.clone());
            }
        }
        // The JSON envelope reports usage for the whole request.
        event.remove("usage");
        if index + 1 == count && !payload["usage"].is_null() {
            event.insert("usage".into(), payload["usage"].take());
        }
        output.extend_from_slice(prefix.as_bytes());
        serde_json::to_writer(&mut output, event).map_err(|_| broken())?;
        output.extend_from_slice(b"\n\n");
        boundaries.push(output.len());
    }
    Ok((output, boundaries))
}

#[derive(Default)]
struct ImageEvents {
    slots: BTreeMap<String, String>,
    output: Vec<u8>,
    boundaries: Vec<usize>,
    done: bool,
    usage: Option<Value>,
    frame_count: usize,
    data_frame_count: usize,
    event_names: Vec<String>,
}

impl ImageEvents {
    fn record_event(&mut self, name: &str) {
        if self.event_names.len() < 8 && !name.is_empty() {
            let label = clean_label(name);
            if !self.event_names.contains(&label) {
                self.event_names.push(label);
            }
        }
    }

    fn push(&mut self, frame: &[u8], model: &str, n: u32) -> Result<(), Rejection> {
        self.frame_count += 1;
        let text = std::str::from_utf8(frame).map_err(|_| "invalid_utf8")?;
        let event = parse_sse_frame_event(frame);
        if text.lines().any(|line| {
            line.strip_prefix("event:")
                .is_some_and(|k| failure(k.trim()))
        }) {
            // Even an empty or malformed failure event is terminal.
            let value = event.and_then(|(_, data)| serde_json::from_str(&data).ok());
            return Err(Rejection::new(
                "failure_event",
                &value.unwrap_or(Value::Null),
            ));
        }
        let Some((name, data)) = event else {
            if let Some(name) = text.lines().find_map(|line| line.strip_prefix("event:")) {
                self.record_event(name.trim());
            }
            return Ok(());
        };
        self.data_frame_count += 1;
        if data.trim() == "[DONE]" {
            self.record_event(name.as_deref().unwrap_or("[DONE]"));
            self.done = true;
            return Ok(());
        }
        let parsed = serde_json::from_str::<Value>(&data);
        if self.done {
            return Err(Rejection::new(
                "data_after_done",
                &parsed.unwrap_or(Value::Null),
            ));
        }
        let v = parsed.map_err(|_| "bad_json")?;
        let reject = |reason| Rejection::new(reason, &v);
        check_envelope(&v, model, false).map_err(reject)?;
        let kind = v["type"].as_str().or(name.as_deref()).unwrap_or_default();
        if name.as_deref().is_some_and(|s| s != "message" && s != kind) {
            return Err(reject("event_name_mismatch"));
        }
        self.record_event(kind);
        if let Some(usage) = v.get("usage") {
            self.usage = Some(usage.clone());
        }
        if matches!(kind, "image_generation.completed" | "image_edit.completed") {
            let slot = output_slot(&v, (n == 1).then_some(0), n)
                .ok_or_else(|| reject("invalid_output_slot"))?;
            let content = product(&v).ok_or_else(|| {
                if v.get("b64_json").is_none() && v.get("url").is_none() {
                    return reject("missing_product");
                }
                reject("invalid_product")
            })?;
            if let Some(prev) = self.slots.get(&slot) {
                if prev != content {
                    return Err(reject("conflicting_output_slot"));
                }
                return Ok(());
            }
            if self.slots.len() >= n as usize {
                return Err(reject("too_many_images"));
            }
            self.slots.insert(slot, content.to_owned());
            self.output.extend_from_slice(frame);
            if !text.ends_with("\n\n") && !text.ends_with("\r\n\r\n") {
                self.output.extend_from_slice(b"\n\n");
            }
            self.boundaries.push(self.output.len());
        } else if v.get("b64_json").is_some() || v.get("url").is_some() {
            return Err(reject("unexpected_product"));
        } else if matches!(
            kind,
            "image_generation.partial_image"
                | "image_edit.partial_image"
                | "image_generation.in_progress"
                | "image_edit.in_progress"
        ) {
            self.output.extend_from_slice(frame);
        }
        Ok(())
    }
}

pub(super) struct EventReader {
    content_type: String,
    decoder: Utf8SseFrameDecoder,
    events: ImageEvents,
    remaining: usize,
    body: CodexBodyStream,
}

impl EventReader {
    pub(super) fn new(body: CodexBodyStream, headers: &HeaderMap) -> Self {
        Self {
            decoder: Utf8SseFrameDecoder::new(MAX_ACTION_RESPONSE_BYTES),
            content_type: media_type(headers).to_owned(),
            events: ImageEvents::default(),
            remaining: MAX_ACTION_RESPONSE_BYTES,
            body,
        }
    }

    async fn advance(&mut self, bill: &mut Settlement) -> Result<bool, Response> {
        self.read_batch(bill).await.map_err(|rejection| {
            rejection.warn(bill, "SSE", Some(self));
            broken()
        })
    }

    async fn read_batch(&mut self, bill: &mut Settlement) -> Result<bool, Rejection> {
        let next = self.body.next_chunk().await;
        let eof = next.is_none();
        let frames = if let Some(chunk) = next {
            let chunk = chunk.map_err(|_| "body_read_failed")?;
            self.remaining = self
                .remaining
                .checked_sub(chunk.len())
                .ok_or("body_too_large")?;
            self.decoder
                .push(&chunk)
                .map_err(|_| "frame_decode_failed")?
        } else {
            self.decoder.finish().into_iter().collect()
        };
        for frame in frames {
            self.events
                .push(&frame, bill.quote.model, bill.quote.requested_n)?;
            bill.usage = self
                .events
                .usage
                .as_ref()
                .and_then(gateway_upstream::ImageTokens::openai);
        }
        if eof && self.events.slots.is_empty() {
            return Err("eof_without_image".into());
        }
        if eof && self.events.done {
            self.events.output.extend_from_slice(b"data: [DONE]\n\n");
        }
        Ok(eof)
    }
}

pub(super) async fn read_sse(
    mut reader: EventReader,
    bill: &mut Settlement,
) -> Result<(Vec<u8>, Vec<usize>), Response> {
    while !reader.advance(bill).await? {}
    Ok((reader.events.output, reader.events.boundaries))
}

/// At most one unacknowledged batch. An upstream failure, a timeout and a downstream
/// cancellation all retain, and charge, the images confirmed as written.
pub(super) async fn stream_fixed(
    mut reader: EventReader,
    mut bill: Settlement,
    connection: GatewayConnection,
    deadline: Instant,
    lease: LeaseGuard,
    mut beat: Heartbeat,
) -> Result<Response, Response> {
    let mut eof = false;
    while !eof && reader.events.output.is_empty() {
        bill.outcome = "cancelled";
        let read = reader.advance(&mut bill).await;
        bill.outcome = "failed";
        eof = read?;
    }
    // One slot for a batch or a heartbeat, and one which is always left for the error event.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(2);
    tokio::spawn(async move {
        let mut count = 0;
        let mut unconfirmed = None;
        let result = tokio::time::timeout_at(deadline, async {
            loop {
                if !reader.events.output.is_empty() {
                    let data = std::mem::take(&mut reader.events.output);
                    let size = data.len();
                    let boundaries = std::mem::take(&mut reader.events.boundaries);
                    let start = data.as_ptr() as usize;
                    let (bytes, receipt) = connection.track(data, deadline);
                    let (boundaries, _, receipt) = unconfirmed.insert((boundaries, start, receipt));
                    if tx.send(Ok(bytes)).await.is_err() {
                        return "cancelled";
                    }
                    let written = receipt.await.unwrap_or(0);
                    count += boundaries.partition_point(|end| *end <= written) as u32;
                    unconfirmed = None;
                    if written < size {
                        return "cancelled";
                    }
                    beat.reset();
                }
                if eof {
                    return "success";
                }
                tokio::select! {
                    biased;
                    _=tx.closed()=>return "cancelled",
                    next=beat.during(reader.advance(&mut bill), &tx, true)=>match next {
                        Ok(done)=>eof=done,
                        Err(_)=>return "failed",
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            Rejection::from("stream_timeout").warn(&bill, "SSE", None);
            "failed"
        });
        bill.outcome = result;
        if result == "success" {
            lease.commit_images(count);
            lease.release_ok(None, None, None);
        } else if result == "failed" {
            lease.release_failure(
                scheduler_proto::ReleaseOutcome::Error,
                action_failure_report(502, Some("image_stream_failed"), None, None, None, None),
                None,
            );
            let _ = tx.try_send(Ok(image_keepalive::error_event(
                "image_stream_failed",
                "Image request could not be completed",
            )));
        }
        // The time ran out during a write, which may have delivered some images.
        // The data is either still tracked or gone with a receipt.
        if let Some((boundaries, start, mut receipt)) = unconfirmed {
            let written = connection
                .written(start)
                .or_else(|| receipt.try_recv().ok())
                .unwrap_or(0);
            count += boundaries.partition_point(|end| *end <= written) as u32;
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
    fn image_log_labels_are_bounded_ascii() {
        assert_eq!(log_label(&json!("A.z_1:- \n/图")), "A.z_1:-");
        assert_eq!(log_label(&json!("a".repeat(80))), "a".repeat(64));
        for value in [Value::Null, json!(42), json!("\r\n")] {
            assert_eq!(log_label(&value), "-");
        }
    }

    #[test]
    fn image_eof_diagnostics_count_frames_and_bound_event_names() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );
        assert_eq!(media_type(&headers), "text/event-stream");
        let mut events = ImageEvents::default();
        let model = "gpt-image-2";
        for frame in [
            ": keep-alive\n\n",
            "event: stage /1\n\n",
            "data: {\"type\":\"image_generation.partial_image\"}\n\n",
            "data: {\"type\":\"image_generation.partial_image\"}\n\n",
            "data: [DONE]\n\n",
        ] {
            events.push(frame.as_bytes(), model, 1).unwrap();
        }
        assert_eq!(events.frame_count, 5);
        assert_eq!(events.data_frame_count, 3);
        assert_eq!(
            events.event_names,
            ["stage1", "image_generation.partial_image", "DONE"]
        );
        for i in 0..10 {
            events.record_event(&format!("{i}{}", "a".repeat(80)));
        }
        assert_eq!(events.event_names.len(), 8);
        assert_eq!(events.event_names[7], format!("4{}", "a".repeat(63)));
    }

    #[test]
    fn image_sse_rejections_keep_the_reason_and_only_sanitized_labels() {
        let model = "gpt-image-2";
        let mut events = ImageEvents::default();
        let failed = b"event: error\ndata: {\"model\":\"test/v1\",\"error\":{\"code\":\"limit!\",\"type\":\"test error\"}}\n\n";
        let rejection = events.push(failed, model, 1).unwrap_err();
        assert_eq!(rejection.reason, "failure_event");
        assert_eq!(rejection.upstream_model, "testv1");
        assert_eq!(rejection.error_code, "limit");
        assert_eq!(rejection.error_type, "testerror");
        for (frame, reason) in [
            ("event: error\n\n", "failure_event"),
            ("data: {", "bad_json"),
            (r#"data: {"model":"gpt-image-2-codex"}"#, "model_mismatch"),
            ("event: a\ndata: {\"type\":\"b\"}", "event_name_mismatch"),
            (
                r#"data: {"type":"image_generation.completed"}"#,
                "missing_product",
            ),
            (r#"data: {"url":""}"#, "unexpected_product"),
        ] {
            assert_eq!(
                events.push(frame.as_bytes(), model, 1).unwrap_err().reason,
                reason
            );
        }
        events.push(b"data: [DONE]", model, 1).unwrap();
        assert_eq!(
            events.push(b"data: {}", model, 1).unwrap_err().reason,
            "data_after_done"
        );
    }

    #[test]
    fn image_codex_backend_label_is_scoped_to_the_json_envelope() {
        let label = "gpt-image-2-codex";
        let model = "gpt-image-2.6-flare";
        let row = json!({"url":"https://files.oaiusercontent.com/test.png"});
        let mut payload = json!({"model": label, "data": [row]});
        assert!(gateway_ir::resolve_image_model(label).is_none());
        for codex in [
            "gpt-image-2",
            "gpt-image-2.6-flare",
            "gpt-image-2.6-sunburst",
            "gpt-image-2.5-flare",
            "gpt-image-2.5-sunburst",
        ] {
            validate_json(&mut payload, codex, 1).unwrap();
            for top_level in [codex, label] {
                let mut with_row = json!({"model": top_level, "data": [row]});
                with_row["data"][0]["model"] = json!(label);
                let rejection = validate_json(&mut with_row, codex, 1).unwrap_err();
                assert_eq!(rejection.reason, "model_mismatch");
                assert_eq!(rejection.upstream_model, label);
            }
        }
        for other in ["gemini-3.1-flash-image", "gemini-nano-banana-3"] {
            let rejection = validate_json(&mut payload, other, 1).unwrap_err();
            assert_eq!(rejection.reason, "model_mismatch");
            assert_eq!(rejection.upstream_model, label);
        }
        let mut prefixed = json!({"model":"gpt-image-2-codex-extra", "data":[row]});
        assert_eq!(
            validate_json(&mut prefixed, model, 1).unwrap_err().reason,
            "model_mismatch"
        );
        payload["data"] = json!([row, row]);
        assert_eq!(
            validate_json(&mut payload, model, 1).unwrap_err().reason,
            "too_many_images"
        );
        payload["data"] = json!([{"b64_json":""}]);
        assert_eq!(
            validate_json(&mut payload, model, 1).unwrap_err().reason,
            "invalid_product"
        );
    }

    #[test]
    fn json_edits_end_each_image_at_a_frame_boundary_and_report_usage_once() {
        let usage = json!({"total_tokens": 110});
        let payload = json!({
            "data": [
                {"url":"https://files.oaiusercontent.com/1.png", "revised_prompt":"图", "index":1},
                {"url":"https://files.oaiusercontent.com/2.png"}
            ],
            "usage": usage
        });
        let (bytes, ends) = render_json_stream(payload, "edits").unwrap();
        assert_eq!(ends.len(), 2);
        assert_eq!(ends[1], bytes.len());
        let (first, second) = bytes.split_at(ends[0]);
        let mut events = ImageEvents::default();
        for frame in [first, second] {
            assert!(frame.starts_with(b"event: image_edit.completed\n"));
            assert!(frame.ends_with(b"\n\n"));
        }
        events.push(first, "gpt-image-2", 2).unwrap();
        assert!(events.usage.is_none());
        events.push(second, "gpt-image-2", 2).unwrap();
        assert_eq!(events.slots.len(), 2);
        assert_eq!(events.boundaries, ends);
        assert_eq!(events.usage, Some(usage));
    }

    #[test]
    fn complete_gif_is_a_product_but_never_a_reference() {
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let gif =
            b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";
        let model = "gpt-image-2";
        let json_result =
            |b64: &str| validate_json(&mut json!({"data":[{"b64_json":b64}]}), model, 1);
        let sse_result = |b64: &str| {
            let event = json!({"type":"image_generation.completed","b64_json":b64});
            ImageEvents::default().push(format!("data: {event}\n\n").as_bytes(), model, 1)
        };
        let complete = encode(gif);
        json_result(&complete).unwrap();
        sse_result(&complete).unwrap();
        let truncated = encode(&gif[..gif.len() - 1]);
        for result in [json_result(&truncated), sse_result(&truncated)] {
            assert_eq!(result.unwrap_err().reason, "invalid_product");
        }
        let reference = json!({"images":[format!("data:image/gif;base64,{complete}")]});
        assert!(validate_references(&reference).is_none());
    }

    #[test]
    fn frame_params_are_limited_to_openai_image_endpoints() {
        for spec in gateway_ir::IMAGE_MODELS {
            for (field, max) in [("frame_count", 60), ("frame_duration_ms", 10_000)] {
                let accepts = |value: u64| {
                    let body = json!({"model":spec.id,"prompt":"draw",field:value});
                    ImageRequest::parse(body, spec, "/v1/images/generations").is_ok()
                };
                let openai = spec.provider == ImageProvider::Openai;
                assert_eq!(accepts(max), openai, "{} {field}", spec.id);
                assert!(!accepts(0) && !accepts(max + 1));
            }
        }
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
                .is_err()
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
