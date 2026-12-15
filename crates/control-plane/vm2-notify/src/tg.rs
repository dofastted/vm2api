//! telegram-client.mjs text helpers the templates use (`escapeTelegramHtml`, `stripTelegramHtml`,
//! `splitTelegramMessage`), the same code as vm2d `wire::telegram` (FIX2, golden-tested there).

pub const TELEGRAM_MAX_CHARS: f64 = 4096.0;

/// `escapeTelegramHtml(text)`.
pub fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `stripTelegramHtml(html)`.
pub fn strip_html(html: &str) -> String {
    static A: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)<a\s+href="([^"]*)"[^>]*>(.*?)</a>"#).unwrap()
    });
    static TAGS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)</?(?:b|strong|i|em|u|ins|s|strike|del|code|pre|blockquote)>")
            .unwrap()
    });
    let s = A.replace_all(html, "$2 ($1)");
    let s = TAGS.replace_all(&s, "");
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

/// `splitTelegramMessage(text, maxLen)`: lengths and cuts in UTF-16 code units like JS.
pub fn split_message(text: &str, max_len: Option<f64>) -> Vec<String> {
    // `Math.max(64, Math.floor(Number(maxLen) || 4096))`.
    let limit = max_len
        .filter(|m| *m != 0.0 && !m.is_nan())
        .unwrap_or(TELEGRAM_MAX_CHARS)
        .floor()
        .max(64.0);
    let input: Vec<u16> = text.encode_utf16().collect();
    if (input.len() as f64) <= limit {
        return vec![text.to_owned()];
    }
    let limit = if limit.is_finite() {
        limit as usize
    } else {
        usize::MAX
    };
    let s = |u: &[u16]| String::from_utf16_lossy(u);
    let lines: Vec<&[u16]> = input.split(|c| *c == u16::from(b'\n')).collect();
    let mut chunks: Vec<String> = Vec::new();
    let mut current: Vec<u16> = Vec::new();
    for line in lines {
        if line.len() > limit {
            if !current.is_empty() {
                chunks.push(s(&current));
                current.clear();
            }
            let mut rest = line;
            while rest.len() > limit {
                chunks.push(s(&rest[..limit]));
                rest = &rest[limit..];
            }
            current = rest.to_vec();
            continue;
        }
        let cand_len = if current.is_empty() {
            line.len()
        } else {
            current.len() + 1 + line.len()
        };
        if cand_len > limit {
            if !current.is_empty() {
                chunks.push(s(&current));
            }
            current = line.to_vec();
        } else {
            if !current.is_empty() {
                current.push(u16::from(b'\n'));
            }
            current.extend_from_slice(line);
        }
    }
    if !current.is_empty() {
        chunks.push(s(&current));
    }
    if chunks.is_empty() {
        vec![String::new()]
    } else {
        chunks
    }
}
