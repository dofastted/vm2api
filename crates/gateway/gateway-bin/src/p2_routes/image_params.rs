//! Pure image parameter normalizers, multipart edit parser, and Codex image stream helpers.

use super::encode_base64_std;
use axum::http::HeaderMap;
use serde_json::{Value, json};

// ============================================================================
// RFC-2046 `multipart/form-data` Parser for `POST /v1/images/edits`
// (`src/lib/protocol/image-edit-multipart.mjs`)
// ============================================================================

pub fn is_multipart_form_data(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .map(str::trim)
        .is_some_and(|ct| ct.eq_ignore_ascii_case("multipart/form-data"))
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    for param in content_type.split(';').skip(1) {
        let trimmed = param.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let b = v.trim().trim_matches('"').trim();
                if !b.is_empty() {
                    return Some(b.to_owned());
                }
            }
        }
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

pub(super) fn detect_image_magic_mime(
    bytes: &[u8],
    allow_gif: bool,
) -> Result<&'static str, &'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Ok("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Ok("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok("image/webp");
    }
    if allow_gif && bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return Ok("image/gif");
    }
    if allow_gif {
        Err("Image edit uploads must be PNG, JPEG, WebP or GIF")
    } else {
        Err("Image edit uploads must be PNG, JPEG or WebP")
    }
}

fn parse_content_disposition(hdr_val: &str) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut filename = None;
    for part in hdr_val.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('"');
            if key == "name" {
                name = Some(val.to_owned());
            } else if key == "filename" || key == "filename*" {
                // RFC 5987 `filename*=UTF-8''a.mp3`: keep the bare name after the charset prefix.
                let bare = val.rsplit_once("''").map_or(val, |(_, rest)| rest);
                filename = Some(bare.to_owned());
            }
        }
    }
    (name, filename)
}

/// One `multipart/form-data` field: `is_file` is true when the part carries a `filename` or its
/// own `Content-Type`.
pub(crate) struct MultipartField<'a> {
    pub name: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub is_file: bool,
    pub data: &'a [u8],
}

/// Splits a buffered `multipart/form-data` body into its named fields (unnamed parts are
/// skipped). `None` means the body is not a well-formed multipart body for `content_type`.
pub(crate) fn split_multipart_form<'a>(
    raw: &'a [u8],
    content_type: &str,
) -> Option<Vec<MultipartField<'a>>> {
    let boundary = extract_multipart_boundary(content_type)?;
    let delim = format!("--{boundary}").into_bytes();
    let mut pos = find_subslice(raw, &delim, 0)? + delim.len();
    let mut fields = Vec::new();
    loop {
        if raw.get(pos..pos + 2) == Some(b"--") {
            break;
        }
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        } else if raw.get(pos..pos + 1) == Some(b"\n") {
            pos += 1;
        } else {
            return None;
        }

        let (hdr_end, sep_len) = if let Some(idx) = find_subslice(raw, b"\r\n\r\n", pos) {
            (idx, 4)
        } else {
            (find_subslice(raw, b"\n\n", pos)?, 2)
        };
        let hdr_str = std::str::from_utf8(&raw[pos..hdr_end]).ok()?;
        let data_start = hdr_end + sep_len;
        let next_delim = find_subslice(raw, &delim, data_start)?;
        let mut data_end = next_delim;
        if data_end >= data_start + 2 && &raw[data_end - 2..data_end] == b"\r\n" {
            data_end -= 2;
        } else if data_end > data_start && &raw[data_end - 1..data_end] == b"\n" {
            data_end -= 1;
        }
        let data = &raw[data_start..data_end];
        pos = next_delim + delim.len();

        let mut field_name: Option<String> = None;
        let mut filename: Option<String> = None;
        let mut part_ct: Option<String> = None;
        for line in hdr_str.lines() {
            if let Some((hk, hv)) = line.split_once(':') {
                let hk_l = hk.trim().to_ascii_lowercase();
                if hk_l == "content-disposition" {
                    (field_name, filename) = parse_content_disposition(hv);
                } else if hk_l == "content-type" {
                    part_ct = Some(hv.trim().to_owned());
                }
            }
        }
        let Some(name) = field_name else {
            continue;
        };
        fields.push(MultipartField {
            name,
            is_file: filename.is_some() || part_ct.is_some(),
            filename,
            content_type: part_ct,
            data,
        });
    }
    Some(fields)
}

pub fn normalize_image_edit_body(
    raw: &[u8],
    content_type: &str,
    allow_gif: bool,
) -> Result<Value, String> {
    let fields = split_multipart_form(raw, content_type)
        .ok_or_else(|| "Image edit multipart body is invalid".to_owned())?;

    let mut body = serde_json::Map::new();
    let mut images: Vec<Value> = Vec::new();

    for field in fields {
        let MultipartField {
            name,
            is_file,
            data: part_bytes,
            ..
        } = field;

        if name == "image" || name == "image[]" {
            let mime = detect_image_magic_mime(part_bytes, allow_gif).map_err(str::to_owned)?;
            let b64 = encode_base64_std(part_bytes);
            images.push(json!({ "image_url": format!("data:{mime};base64,{b64}") }));
            continue;
        }
        if name == "mask" {
            let mime = detect_image_magic_mime(part_bytes, allow_gif).map_err(str::to_owned)?;
            let b64 = encode_base64_std(part_bytes);
            body.insert(
                "mask".to_owned(),
                json!({ "image_url": format!("data:{mime};base64,{b64}") }),
            );
            continue;
        }
        if is_file {
            return Err("Only image, image[] and mask may contain image files".to_owned());
        }
        let text = std::str::from_utf8(part_bytes)
            .map_err(|_| "Image edit multipart body is invalid".to_owned())?;
        if matches!(name.as_str(), "n" | "output_compression" | "partial_images") {
            // Keep integers as integers: later checks read these fields with `as_u64`.
            if let Ok(n) = serde_json::from_str::<u64>(text) {
                body.insert(name, Value::from(n));
                continue;
            }
            let num: f64 = serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|v| v.as_f64())
                .ok_or_else(|| "Image edit numeric fields must contain JSON numbers".to_owned())?;
            let val = serde_json::Number::from_f64(num)
                .map(Value::Number)
                .ok_or_else(|| "Image edit numeric fields must contain JSON numbers".to_owned())?;
            body.insert(name, val);
        } else if name == "stream" {
            let b = serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|v| v.as_bool())
                .ok_or_else(|| "Image edit stream field must contain a JSON boolean".to_owned())?;
            body.insert(name, Value::Bool(b));
        } else {
            body.insert(name, Value::String(text.to_owned()));
        }
    }

    if images.is_empty() {
        return Err("Image edit multipart requires an image or image[] upload".to_owned());
    }
    body.insert("images".to_owned(), Value::Array(images));
    Ok(Value::Object(body))
}

const DEFAULT_GEMINI_IMAGE_MODEL: &str = "gemini-nano-banana-3";

const AGY_IMAGE_ASPECT_RATIOS: [(&str, f64); 7] = [
    ("1:1", 1.0),
    ("2:3", 2.0 / 3.0),
    ("3:2", 3.0 / 2.0),
    ("3:4", 3.0 / 4.0),
    ("4:3", 4.0 / 3.0),
    ("9:16", 9.0 / 16.0),
    ("16:9", 16.0 / 9.0),
];
const MAX_GEMINI_IMAGE_REFERENCES: usize = 3;
const MAX_GEMINI_IMAGE_N: u64 = 4;

pub(super) fn is_gemini_routed_image_model(model: &str) -> bool {
    // A Gemini provider match alone includes text models. Mirror gemini-host.py's
    // image-output names, plus the legacy Nano Banana aliases and Imagen family.
    static IMAGE_MODEL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i-u)^(?:gemini-[a-z0-9._-]+-image(?:-[a-z0-9._-]+)?|(?:gemini-)?nano-banana-[a-z0-9._-]+|imagen-[a-z0-9._-]+)$",
        )
        .expect("valid Gemini image model pattern")
    });
    IMAGE_MODEL.is_match(model.trim().rsplit('/').next().unwrap_or_default())
}

pub(super) fn canonicalize_gemini_image_model(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return DEFAULT_GEMINI_IMAGE_MODEL.to_owned();
    }
    let bare = trimmed.rsplit('/').next().unwrap_or(trimmed).trim();
    if bare.eq_ignore_ascii_case("nano-banana-3") {
        return DEFAULT_GEMINI_IMAGE_MODEL.to_owned();
    }
    if bare.eq_ignore_ascii_case("nano-banana-2") {
        return "gemini-3.1-flash-image".to_owned();
    }
    bare.to_owned()
}

fn clamp_to_agy_aspect_ratio(w: f64, h: f64) -> &'static str {
    let target = (w / h).ln();
    let mut best = AGY_IMAGE_ASPECT_RATIOS[0].0;
    let mut best_dist = f64::INFINITY;
    for (label, ratio) in AGY_IMAGE_ASPECT_RATIOS {
        let dist = (ratio.ln() - target).abs();
        if dist < best_dist {
            best = label;
            best_dist = dist;
        }
    }
    best
}

pub(super) fn parse_aspect_or_size_to_agy_ratio(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return None;
    }
    let sep = if trimmed.contains(':') {
        ':'
    } else if trimmed.contains('x') {
        'x'
    } else if trimmed.contains('X') {
        'X'
    } else if trimmed.contains('×') {
        '×'
    } else {
        return None;
    };
    let (w_raw, h_raw) = trimmed.split_once(sep)?;
    let w: f64 = w_raw.trim().parse().ok()?;
    let h: f64 = h_raw.trim().parse().ok()?;
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return None;
    }
    Some(clamp_to_agy_aspect_ratio(w, h))
}

fn normalize_gemini_image_ref_entry(entry: &Value) -> Option<Value> {
    if let Some(s) = entry.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(json!({ "image_url": trimmed }));
        }
        return None;
    }
    if let Some(obj) = entry.as_object() {
        if let Some(u) = obj
            .get("image_url")
            .or_else(|| obj.get("url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut next = obj.clone();
            next.remove("url");
            next.insert("image_url".to_owned(), Value::String(u.to_owned()));
            return Some(Value::Object(next));
        }
        if let Some(src) = obj.get("source").and_then(Value::as_object) {
            if src
                .get("data")
                .and_then(Value::as_str)
                .is_some_and(|d| !d.trim().is_empty())
            {
                return Some(Value::Object(obj.clone()));
            }
        }
    }
    None
}

pub(super) fn normalize_gemini_image_outbound_body(
    outbound: &mut Value,
    effective_model: &str,
) -> Result<(), String> {
    let Some(map) = outbound.as_object_mut() else {
        return Err("Images request body must be a JSON object".to_owned());
    };

    map.insert(
        "model".to_owned(),
        Value::String(canonicalize_gemini_image_model(effective_model)),
    );

    let explicit_ratio = map
        .get("aspect_ratio")
        .or_else(|| map.get("aspectRatio"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    map.remove("aspectRatio");
    if let Some(raw_ratio) = explicit_ratio {
        if let Some(mapped) = parse_aspect_or_size_to_agy_ratio(&raw_ratio) {
            map.insert("aspect_ratio".to_owned(), Value::String(mapped.to_owned()));
        }
    } else if let Some(raw_size) = map.get("size").and_then(Value::as_str).map(str::to_owned) {
        if let Some(mapped) = parse_aspect_or_size_to_agy_ratio(&raw_size) {
            map.insert("aspect_ratio".to_owned(), Value::String(mapped.to_owned()));
        }
    }

    if let Some(n_val) = map.get("n").filter(|v| !v.is_null()).cloned() {
        let parsed = if let Some(u) = n_val.as_u64() {
            Some(u)
        } else if let Some(f) = n_val.as_f64() {
            if f.is_finite() && f >= 1.0 && f.fract() == 0.0 && f <= (u64::MAX as f64) {
                Some(f as u64)
            } else {
                None
            }
        } else {
            None
        };
        let Some(n_int) = parsed.filter(|&n| n >= 1) else {
            return Err("Image parameter 'n' must be an integer >= 1".to_owned());
        };
        map.insert("n".to_owned(), Value::from(n_int.min(MAX_GEMINI_IMAGE_N)));
    }

    let has_ref_keys = map.contains_key("images")
        || map.contains_key("image")
        || map.contains_key("reference_images");
    if has_ref_keys {
        let mut refs: Vec<Value> = Vec::new();
        for key in ["images", "image", "reference_images"] {
            if let Some(val) = map.remove(key) {
                match val {
                    Value::Array(arr) => {
                        for item in &arr {
                            if let Some(norm) = normalize_gemini_image_ref_entry(item) {
                                refs.push(norm);
                            }
                        }
                    }
                    other => {
                        if let Some(norm) = normalize_gemini_image_ref_entry(&other) {
                            refs.push(norm);
                        }
                    }
                }
            }
        }
        let mask_count = usize::from(
            map.get("mask")
                .is_some_and(|m| normalize_gemini_image_ref_entry(m).is_some()),
        );
        if refs.len().saturating_add(mask_count) > MAX_GEMINI_IMAGE_REFERENCES {
            return Err(format!(
                "Gemini image generation supports at most {MAX_GEMINI_IMAGE_REFERENCES} reference images"
            ));
        }
        if !refs.is_empty() {
            map.insert("images".to_owned(), Value::Array(refs));
        }
    }

    Ok(())
}

pub(super) fn body_has_gif_data_url(body: &Value) -> bool {
    let images_has = body
        .get("images")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|img| {
                img.get("image_url")
                    .and_then(Value::as_str)
                    .is_some_and(|u| u.starts_with("data:image/gif;"))
            })
        });
    let mask_has = body
        .get("mask")
        .and_then(|m| m.get("image_url"))
        .and_then(Value::as_str)
        .is_some_and(|u| u.starts_with("data:image/gif;"));
    images_has || mask_has
}

// Serde borrows directly on Cow fields but would allocate for Option<Cow>.
#[derive(serde::Deserialize)]
struct ImagePayload<'a>(#[serde(borrow)] std::borrow::Cow<'a, str>);

#[derive(serde::Deserialize)]
struct CodexImageStreamEnvelope<'a> {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default, borrow)]
    b64_json: Option<ImagePayload<'a>>,
    #[serde(default, borrow)]
    url: Option<ImagePayload<'a>>,
    #[serde(default)]
    usage: Option<Value>,
    #[serde(default)]
    error: Option<serde::de::IgnoredAny>,
}

pub(super) fn payload_image_count(payload: &Value) -> u32 {
    payload["data"]
        .as_array()
        .map_or(0, |rows| rows.len() as u32)
}

#[derive(Default)]
pub(super) struct CodexImageStreamEvidence {
    pub(super) usage: Option<Value>,
    pub(super) completed: u32,
    failed: bool,
}

impl CodexImageStreamEvidence {
    pub(super) fn observe(&mut self, name: Option<&str>, data: &str) {
        let failed = |k: &str| k == "error" || k.ends_with(".failed") || k.ends_with(".error");
        self.failed |= name.is_some_and(failed);
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return;
        }
        let Ok(env) = serde_json::from_str::<CodexImageStreamEnvelope<'_>>(data) else {
            self.failed = true;
            return;
        };
        let kind = env.kind.as_deref().or(name).unwrap_or_default();
        self.failed |= env.error.is_some() || failed(kind);
        if matches!(kind, "image_generation.completed" | "image_edit.completed")
            && [env.b64_json, env.url]
                .into_iter()
                .flatten()
                .any(|s| !s.0.trim().is_empty())
        {
            self.completed += 1;
        }
        if let Some(usage) = env.usage.filter(Value::is_object) {
            self.usage = Some(usage);
        }
    }

    pub(super) fn delivered(&self) -> bool {
        self.completed > 0 && !self.failed
    }
}

#[test]
fn image_payload_borrows_unescaped_base64() {
    let frame = r#"{"b64_json":"a+/=","url":null}"#;
    let env: CodexImageStreamEnvelope<'_> = serde_json::from_str(frame).unwrap();
    assert!(matches!(
        env.b64_json,
        Some(ImagePayload(std::borrow::Cow::Borrowed("a+/=")))
    ));
}

/// Forward verbatim Codex image quota headers (`x-image-gen-*`, `x-imagegen-premium-*`, etc.)
/// from upstream response headers onto the downstream client response.
pub(crate) fn forward_codex_image_quota_headers(src: &HeaderMap, dst: &mut HeaderMap) {
    for (name, val) in src {
        if gateway_upstream::is_codex_image_quota_header(name.as_str()) {
            dst.append(name.clone(), val.clone());
        }
    }
}
