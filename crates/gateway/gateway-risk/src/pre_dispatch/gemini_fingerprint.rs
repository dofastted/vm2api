use crate::text_prepare::normalize_text;
use gateway_store::RiskPrincipal;
use sha2::{Digest, Sha256};

pub(super) fn gemini_principal_scope(principal: &RiskPrincipal) -> String {
    if let Some(ak) = principal
        .api_key_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return ak.to_owned();
    }
    if let Some(owner) = principal
        .owner_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("user:{owner}");
    }
    if let Some(ip) = principal
        .client_ip
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return ip.to_owned();
    }
    "anon".to_owned()
}

/// Normalizes a Gemini model identifier to its family key (`geminiModelFamilyKey` in
/// `src/lib/core/refusal-guard.mjs:1641-1649`).
pub fn gemini_model_family_key(model: &str) -> String {
    let raw = model.trim().to_ascii_lowercase();
    let raw = raw.strip_prefix("models/").unwrap_or(&raw);
    if raw.is_empty()
        || raw.starts_with("gemini")
        || raw.starts_with("anti-claude-")
        || (raw.starts_with("ag-") && !raw.starts_with("ag-claude-"))
        || raw.contains("gemini")
    {
        return "gemini".to_owned();
    }
    for suffix in [
        "-minimal",
        "-low",
        "-medium",
        "-high",
        "-max",
        "-thinking",
        "-preview",
        "-latest",
    ] {
        if let Some(stripped) = raw.strip_suffix(suffix) {
            return if stripped.is_empty() {
                "gemini".to_owned()
            } else {
                stripped.to_owned()
            };
        }
    }
    raw.to_owned()
}

fn prefix_text_from_json_value(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(arr) => arr
            .iter()
            .map(prefix_text_from_json_value)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        serde_json::Value::Object(obj) => {
            if let Some(t) = obj.get("text").and_then(serde_json::Value::as_str) {
                return t.to_owned();
            }
            if let Some(c) = obj.get("content") {
                let s = prefix_text_from_json_value(c);
                if !s.is_empty() {
                    return s;
                }
            }
            if let Some(p) = obj.get("parts") {
                return prefix_text_from_json_value(p);
            }
            String::new()
        }
        _ => String::new(),
    }
}

pub(super) const GEMINI_PREFIX_SEED_MAX_CHARS: usize = 8_192;
const GEMINI_PREFIX_SYS_OVERFLOW_BUDGET: usize = 2_048;

fn is_gemini_system_role(role: &str) -> bool {
    role == "system" || role == "developer"
}

fn is_gemini_system_prefix_piece(piece: &str) -> bool {
    if piece.starts_with("sys:") {
        return true;
    }
    let bytes = piece.as_bytes();
    if !matches!(bytes.first(), Some(b'c' | b'm' | b'i')) {
        return false;
    }
    let digits_end = 1 + bytes[1..].iter().take_while(|b| b.is_ascii_digit()).count();
    if digits_end == 1 {
        return false;
    }
    let rest = &piece[digits_end..];
    rest.starts_with(":system:") || rest.starts_with(":developer:")
}

fn collect_gemini_prefix_turns<F>(
    items: &[serde_json::Value],
    tag: char,
    extract_text: F,
    pieces: &mut Vec<String>,
) where
    F: Fn(&serde_json::Value) -> String,
{
    let mut non_system_count = 0usize;
    for (i, item) in items.iter().enumerate() {
        if non_system_count >= 2 {
            break;
        }
        let role = item
            .get("role")
            .and_then(serde_json::Value::as_str)
            .map(|r| r.trim().to_ascii_lowercase())
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "user".to_owned());
        let text = extract_text(item);
        if text.is_empty() {
            continue;
        }
        pieces.push(format!("{tag}{i}:{role}:{text}"));
        if !is_gemini_system_role(&role) {
            non_system_count += 1;
        }
    }
}

fn join_bounded_gemini_prefix_pieces(pieces: &[String]) -> String {
    let full = normalize_text(&pieces.join("\n"));
    let full_chars: Vec<char> = full.chars().collect();
    if full_chars.len() <= GEMINI_PREFIX_SEED_MAX_CHARS {
        return full;
    }
    let norm_pieces: Vec<String> = pieces
        .iter()
        .map(|p| normalize_text(p))
        .filter(|p| !p.is_empty())
        .collect();
    if norm_pieces.len() <= 1 {
        return full_chars
            .into_iter()
            .take(GEMINI_PREFIX_SEED_MAX_CHARS)
            .collect();
    }
    let char_pieces: Vec<Vec<char>> = norm_pieces.iter().map(|p| p.chars().collect()).collect();
    let Some(total_budget) = GEMINI_PREFIX_SEED_MAX_CHARS.checked_sub(char_pieces.len() - 1) else {
        return full_chars
            .into_iter()
            .take(GEMINI_PREFIX_SEED_MAX_CHARS)
            .collect();
    };
    if total_budget == 0 {
        return full_chars
            .into_iter()
            .take(GEMINI_PREFIX_SEED_MAX_CHARS)
            .collect();
    }
    let is_sys: Vec<bool> = norm_pieces
        .iter()
        .map(|p| is_gemini_system_prefix_piece(p))
        .collect();
    let has_non_sys = is_sys.iter().any(|v| !*v);
    let mut limits = vec![0usize; char_pieces.len()];
    let mut remaining = total_budget;
    let sys_indices: Vec<usize> = if has_non_sys {
        is_sys
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.then_some(i))
            .collect()
    } else {
        Vec::new()
    };
    if has_non_sys && !sys_indices.is_empty() {
        let sys_cap = GEMINI_PREFIX_SYS_OVERFLOW_BUDGET.min(total_budget / 4);
        let per_sys = (sys_cap / sys_indices.len()).max(1);
        for &idx in &sys_indices {
            let take = char_pieces[idx].len().min(per_sys).min(remaining);
            limits[idx] = take;
            remaining -= take;
        }
    }
    let water_fill = |initial: Vec<usize>, limits: &mut [usize], remaining: &mut usize| {
        let mut pending = initial;
        while !pending.is_empty() && *remaining > 0 {
            let share = (*remaining / pending.len()).max(1);
            let mut next_pending = Vec::new();
            let mut progressed = false;
            for idx in pending {
                let need = char_pieces[idx].len().saturating_sub(limits[idx]);
                if need == 0 {
                    continue;
                }
                let grant = need.min(share).min(*remaining);
                if grant == 0 {
                    continue;
                }
                limits[idx] += grant;
                *remaining -= grant;
                progressed = true;
                if limits[idx] < char_pieces[idx].len() {
                    next_pending.push(idx);
                }
            }
            if !progressed {
                break;
            }
            pending = next_pending;
        }
    };
    let non_sys_indices: Vec<usize> = (0..char_pieces.len())
        .filter(|&i| !(has_non_sys && is_sys[i]))
        .collect();
    water_fill(non_sys_indices, &mut limits, &mut remaining);
    if has_non_sys && remaining > 0 && !sys_indices.is_empty() {
        water_fill(sys_indices, &mut limits, &mut remaining);
    }
    normalize_text(
        &char_pieces
            .into_iter()
            .zip(limits)
            .filter_map(|(chars, lim)| {
                if lim == 0 {
                    return None;
                }
                let seg: String = chars.into_iter().take(lim).collect();
                let trimmed = seg.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Extracts the normalized `turns[0..2]` prefix seed (`<= 8192` chars) from an inbound JSON body,
/// matching `geminiConversationPrefixSeed` in `src/lib/core/refusal-guard.mjs`.
pub fn derive_gemini_prefix_seed_from_json(raw_body: &[u8]) -> Option<String> {
    let root: serde_json::Value = serde_json::from_slice(raw_body).ok()?;
    let source = root.as_object()?;
    let gemini_target = if source.contains_key("contents")
        || source.contains_key("systemInstruction")
        || source.contains_key("system_instruction")
    {
        Some(source)
    } else {
        source
            .get("request")
            .and_then(serde_json::Value::as_object)
            .filter(|nested| {
                nested.contains_key("contents")
                    || nested.contains_key("systemInstruction")
                    || nested.contains_key("system_instruction")
            })
    };

    let mut pieces: Vec<String> = Vec::new();
    if let Some(gemini) = gemini_target {
        for key in ["systemInstruction", "system_instruction"] {
            if let Some(sys) = gemini.get(key) {
                let t = prefix_text_from_json_value(sys);
                if !t.is_empty() {
                    pieces.push(format!("sys:{t}"));
                }
            }
        }
        if let Some(c_str) = gemini.get("contents").and_then(serde_json::Value::as_str) {
            if !c_str.trim().is_empty() {
                pieces.push(format!("c0:{c_str}"));
            }
        } else if let Some(arr) = gemini.get("contents").and_then(serde_json::Value::as_array) {
            collect_gemini_prefix_turns(arr, 'c', prefix_text_from_json_value, &mut pieces);
        }
    }

    if pieces.is_empty() {
        if let Some(arr) = source.get("messages").and_then(serde_json::Value::as_array) {
            if let Some(sys) = source.get("system") {
                let t = prefix_text_from_json_value(sys);
                if !t.is_empty() {
                    pieces.push(format!("sys:{t}"));
                }
            }
            collect_gemini_prefix_turns(
                arr,
                'm',
                |msg| {
                    msg.get("content")
                        .filter(|v| !v.is_null())
                        .map(prefix_text_from_json_value)
                        .unwrap_or_else(|| prefix_text_from_json_value(msg))
                },
                &mut pieces,
            );
        }
    }

    if pieces.is_empty() {
        if let Some(inp) = source.get("input") {
            if let Some(inst) = source.get("instructions") {
                let t = prefix_text_from_json_value(inst);
                if !t.is_empty() {
                    pieces.push(format!("sys:{t}"));
                }
            }
            if let Some(s) = inp.as_str() {
                if !s.trim().is_empty() {
                    pieces.push(format!("i0:{s}"));
                }
            } else if let Some(arr) = inp.as_array() {
                collect_gemini_prefix_turns(arr, 'i', prefix_text_from_json_value, &mut pieces);
            }
        }
    }

    if pieces.is_empty() {
        if let Some(p) = source.get("prompt").and_then(serde_json::Value::as_str) {
            if !p.trim().is_empty() {
                pieces.push(format!("p0:{p}"));
            }
        }
    }

    if pieces.is_empty() {
        return None;
    }
    let normalized = join_bounded_gemini_prefix_pieces(&pieces);
    (!normalized.is_empty()).then_some(normalized)
}

/// Derives `gemfp_<24hex>` matching `deriveGeminiStatelessSessionId`
/// (`src/lib/core/refusal-guard.mjs:1717-1733`).
pub fn derive_gemini_fingerprint_session_id(
    scope: Option<&str>,
    model: &str,
    prefix_seed: &str,
) -> Option<String> {
    let prefix: String = normalize_text(prefix_seed).chars().take(8_192).collect();
    if prefix.is_empty() {
        return None;
    }
    let scope_str = scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("anon");
    let family = gemini_model_family_key(model);
    let payload = serde_json::to_string(&[scope_str, family.as_str(), prefix.as_str()]).ok()?;
    let digest = hex::encode(Sha256::digest(payload.as_bytes()));
    Some(format!("gemfp_{}", &digest[..24]))
}

/// Convenience helper for `gateway-bin` (`unified.rs`) to compute a stateless Gemini session ID
/// from raw inbound JSON (with fallback to bounded preview text).
pub fn derive_gemini_stateless_session_id(
    api_key_id: Option<&str>,
    principal: Option<&str>,
    model: &str,
    raw_body: Option<&[u8]>,
    fallback_text: &str,
) -> Option<String> {
    let scope = api_key_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| principal.map(str::trim).filter(|s| !s.is_empty()));
    if let Some(raw) = raw_body {
        if let Some(seed) = derive_gemini_prefix_seed_from_json(raw) {
            return derive_gemini_fingerprint_session_id(scope, model, &seed);
        }
    }
    derive_gemini_fingerprint_session_id(scope, model, fallback_text)
}
