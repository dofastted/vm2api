//! The clip the audio probe sends, how its reply is graded, and the one uploaded clip.

use std::sync::OnceLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{DEFAULT_MODEL, ProbeOutcome, char_prefix, heard_probe_digits};

/// `plugins` row holding the uploaded clip, apart from the config that every tick reads.
pub const CUSTOM_AUDIO_ID: &str = "openai-degraded/custom-audio";

/// Upload limits. ph24 upstream heard a 21 s, 4.03 MB 48 kHz stereo WAV in full.
pub const MAX_CUSTOM_AUDIO_BYTES: usize = 4_000_000;
const MIN_CUSTOM_AUDIO_MS: u64 = 500;
pub const MAX_CUSTOM_AUDIO_MS: u64 = 20_000;
const MAX_ANSWER_CHARS: usize = 500;
const MAX_PROMPT_CHARS: usize = 1_000;

/// Must not hint at the digits, or a model that never received the audio could guess them.
pub const DIGITS_PROMPT: &str =
    "写出音频里念到的数字，按顺序只回复数字，不要解释。听不到就回复 none。";
const DIGITS_WAV: &[u8] = include_bytes!("digits742.wav");
/// The token counts below hold for this prompt, this clip and [`DEFAULT_MODEL`] only.
pub const MINIMAL_PROMPT: &str = "Reply OK";
/// Input tokens of the silent probe on ph24: 23 from healthy accounts (the clip was counted),
/// 8 from degraded ones (the clip was dropped), matching the gateway's `top_p` verdict on every
/// record. Any other count is not evidence either way.
const MINIMAL_HEARD_TOKENS: u64 = 23;
const MINIMAL_DROPPED_TOKENS: u64 = 8;
/// Used when the upload carries no prompt of its own.
pub const DICTATION_PROMPT: &str = "写出音频里说的话，只回复原话，不要解释。听不到就回复 none。";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioKind {
    Minimal,
    #[default]
    Digits,
    Custom,
}

impl AudioKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Minimal => "最简音频",
            Self::Digits => "数字音频",
            Self::Custom => "自定义音频",
        }
    }
}

/// What one probe round sends. Taken once when the round starts, so switching or replacing the
/// clip never mixes two of them inside a round.
#[derive(Clone, Debug)]
pub(super) struct ProbeAudio {
    pub kind: AudioKind,
    pub block: Value,
    pub prompt: String,
    /// Expected transcript of an uploaded clip.
    answer: String,
}

fn data_url(wav: &[u8]) -> String {
    format!("data:audio/wav;base64,{}", BASE64.encode(wav))
}

fn block(url: &str) -> Value {
    json!({ "type": "input_audio", "audio_url": url })
}

/// 0.1 s of 16 kHz 16-bit mono PCM silence.
fn silent_wav() -> Vec<u8> {
    const DATA: u32 = 3_200;
    let mut out = Vec::with_capacity(44 + DATA as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + DATA).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&16_000u32.to_le_bytes());
    out.extend_from_slice(&32_000u32.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&DATA.to_le_bytes());
    out.resize(44 + DATA as usize, 0);
    out
}

/// `data:` URL of a built-in clip.
pub(super) fn builtin_url(kind: AudioKind) -> Option<&'static str> {
    static MINIMAL: OnceLock<String> = OnceLock::new();
    static DIGITS: OnceLock<String> = OnceLock::new();
    match kind {
        AudioKind::Minimal => Some(MINIMAL.get_or_init(|| data_url(&silent_wav()))),
        AudioKind::Digits => Some(DIGITS.get_or_init(|| data_url(DIGITS_WAV))),
        AudioKind::Custom => None,
    }
}

impl ProbeAudio {
    pub fn builtin(kind: AudioKind) -> Option<Self> {
        let prompt = match kind {
            AudioKind::Minimal => MINIMAL_PROMPT,
            AudioKind::Digits => DIGITS_PROMPT,
            AudioKind::Custom => return None,
        };
        Some(Self {
            kind,
            block: block(builtin_url(kind)?),
            prompt: prompt.to_owned(),
            answer: String::new(),
        })
    }

    pub fn custom(clip: &CustomAudio) -> Self {
        Self {
            kind: AudioKind::Custom,
            block: block(&clip.data_url()),
            prompt: effective_prompt(&clip.prompt).to_owned(),
            answer: clip.answer.clone(),
        }
    }

    /// Grade a completed 2xx reply. The status code alone proves nothing: a degraded account
    /// answers 200 and drops the audio.
    pub fn grade_reply(&self, res: &Value, ms: i64) -> ProbeOutcome {
        let reply = res.get("text").and_then(Value::as_str).unwrap_or("").trim();
        let tokens = res.pointer("/usage/input_tokens").and_then(Value::as_u64);
        let model = res
            .pointer("/debug/upstream_model")
            .and_then(Value::as_str)
            .unwrap_or("?");
        let said = if self.kind == AudioKind::Minimal {
            "回复"
        } else {
            "听到"
        };
        let evidence = format!(
            "{} · {said}「{}」 · 输入 {} token · {model} ({ms}ms)",
            self.kind.label(),
            char_prefix(reply, 60),
            tokens.map_or_else(|| "?".to_owned(), |n| n.to_string()),
        );
        let (heard, yes, no) = match self.kind {
            AudioKind::Digits => (Some(heard_probe_digits(reply)), "听写正确", "听写错误"),
            AudioKind::Custom => (
                Some(normalize(reply) == normalize(&self.answer)),
                "听写正确",
                "听写错误",
            ),
            AudioKind::Minimal => (
                match tokens {
                    _ if model != DEFAULT_MODEL => None,
                    Some(MINIMAL_HEARD_TOKENS) => Some(true),
                    Some(MINIMAL_DROPPED_TOKENS) => Some(false),
                    _ => None,
                },
                "音频已计入",
                "音频被丢弃",
            ),
        };
        match heard {
            Some(true) => ProbeOutcome::Normal {
                detail: format!("200/{yes} · {evidence}"),
            },
            Some(false) => ProbeOutcome::Degraded {
                detail: format!("200/{no} · {evidence}"),
            },
            None => ProbeOutcome::TransientError {
                error: format!("200/无法判定 · {evidence}"),
                retryable: false,
                is_busy: false,
            },
        }
    }
}

/// Transcripts differ from what was typed in punctuation, spacing, case and character width.
fn normalize(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            _ => c,
        })
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn effective_prompt(own: &str) -> &str {
    if own.is_empty() {
        DICTATION_PROMPT
    } else {
        own
    }
}

/// The one uploaded clip, as stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomAudio {
    /// Base64 of the WAV file.
    pub data: String,
    pub answer: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub filename: String,
    pub bytes: usize,
    pub duration_ms: u64,
    pub updated_at: String,
}

impl CustomAudio {
    pub(super) fn from_stored(raw: Option<&Value>) -> Option<Self> {
        let clip: Self = serde_json::from_value(raw?.clone()).ok()?;
        (!clip.data.is_empty() && !clip.answer.is_empty()).then_some(clip)
    }

    pub fn data_url(&self) -> String {
        format!("data:audio/wav;base64,{}", self.data)
    }

    /// Everything the panel shows; the audio itself is fetched separately.
    pub(super) fn meta(&self) -> Value {
        json!({
            "filename": self.filename,
            "bytes": self.bytes,
            "duration_ms": self.duration_ms,
            "answer": self.answer,
            "prompt": self.prompt,
            "updated_at": self.updated_at,
        })
    }

    /// Build the next stored clip from an upload request. Without `data` the current file is kept
    /// and only its answer and prompt change.
    pub(super) fn from_request(
        body: &Value,
        current: Option<Self>,
        now: String,
    ) -> Result<Self, String> {
        let text = |key: &str| {
            body.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned()
        };
        let answer = text("answer");
        if normalize(&answer).is_empty() || answer.chars().count() > MAX_ANSWER_CHARS {
            return Err(format!(
                "请填写正确答案（音频里说的内容，最多 {MAX_ANSWER_CHARS} 字）"
            ));
        }
        if normalize(&answer) == "none" {
            return Err("正确答案不能是 none，它表示没听到".into());
        }
        let prompt = text("prompt");
        if prompt.chars().count() > MAX_PROMPT_CHARS {
            return Err(format!("提示词最多 {MAX_PROMPT_CHARS} 字"));
        }
        // Only the administrator's own prompt can leak the answer; the built-in one is fixed.
        if normalize(&prompt).contains(&normalize(&answer)) {
            return Err("提示词里不能出现正确答案".into());
        }
        let (data, filename, bytes, duration_ms) = match body.get("data").and_then(Value::as_str) {
            Some(data) => {
                let wav = BASE64
                    .decode(data.trim())
                    .map_err(|_| "音频数据不是有效的 base64".to_owned())?;
                let duration_ms = wav_duration_ms(&wav)?;
                (
                    BASE64.encode(&wav),
                    char_prefix(&text("filename"), 120),
                    wav.len(),
                    duration_ms,
                )
            }
            None => {
                let cur = current.ok_or("请选择要上传的 WAV 文件")?;
                (cur.data, cur.filename, cur.bytes, cur.duration_ms)
            }
        };
        Ok(Self {
            data,
            answer,
            prompt,
            filename,
            bytes,
            duration_ms,
            updated_at: now,
        })
    }
}

/// Check the file's own contents (not its name) and return its duration: a 16-bit PCM WAV, mono
/// or stereo, 8–48 kHz, within the size and length limits.
pub fn wav_duration_ms(wav: &[u8]) -> Result<u64, String> {
    const UNSUPPORTED: &str = "仅支持 16-bit PCM WAV（单声道或双声道，8–48 kHz）";
    if wav.len() > MAX_CUSTOM_AUDIO_BYTES {
        return Err(format!(
            "音频文件不能超过 {} MB",
            MAX_CUSTOM_AUDIO_BYTES / 1_000_000
        ));
    }
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err(UNSUPPORTED.into());
    }
    let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let mut byte_rate = None;
    let mut data_len = None;
    let mut at = 12;
    while at + 8 <= wav.len() {
        let size = u32_at(wav, at + 4) as usize;
        let body = wav
            .get(at + 8..(at + 8).saturating_add(size))
            .ok_or("WAV 文件不完整")?;
        match &wav[at..at + 4] {
            b"fmt " if size >= 16 => {
                let (tag, channels, rate) = (u16_at(body, 0), u16_at(body, 2), u32_at(body, 4));
                let align = u32::from(channels) * 2;
                if tag != 1
                    || !(1..=2).contains(&channels)
                    || !(8_000..=48_000).contains(&rate)
                    || u16_at(body, 14) != 16
                    || u32::from(u16_at(body, 12)) != align
                    || u32_at(body, 8) != rate * align
                {
                    return Err(UNSUPPORTED.into());
                }
                byte_rate = Some(u64::from(rate * align));
            }
            b"data" => data_len = Some(size as u64),
            _ => {}
        }
        // Chunks are padded to even sizes.
        at += 8 + size + (size & 1);
    }
    let (Some(byte_rate), Some(data_len)) = (byte_rate, data_len) else {
        return Err(UNSUPPORTED.into());
    };
    let ms = data_len * 1000 / byte_rate;
    if !(MIN_CUSTOM_AUDIO_MS..=MAX_CUSTOM_AUDIO_MS).contains(&ms) {
        return Err(format!(
            "音频时长须在 {} 到 {} 秒之间",
            MIN_CUSTOM_AUDIO_MS as f64 / 1000.0,
            MAX_CUSTOM_AUDIO_MS / 1000
        ));
    }
    Ok(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PCM WAV with an extra leading chunk, as macOS `afconvert` writes them.
    pub(crate) fn wav(seconds: f64, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
        let align = channels * bits / 8;
        let data = (f64::from(rate) * seconds) as usize * usize::from(align);
        let mut out = b"RIFF\0\0\0\0WAVE".to_vec();
        out.extend_from_slice(b"FLLR");
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&[0; 4]); // 3 bytes and one pad byte
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        out.extend_from_slice(&align.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data as u32).to_le_bytes());
        out.resize(out.len() + data, 1);
        out
    }

    fn reply(text: &str, tokens: u64, model: &str) -> Value {
        json!({ "text": text, "usage": { "input_tokens": tokens }, "debug": { "upstream_model": model } })
    }

    fn verdict(audio: &ProbeAudio, res: &Value) -> &'static str {
        match audio.grade_reply(res, 1) {
            ProbeOutcome::Normal { .. } => "normal",
            ProbeOutcome::Degraded { .. } => "degraded",
            ProbeOutcome::TransientError { .. } => "error",
        }
    }

    #[test]
    fn minimal_clip_is_graded_by_counted_tokens_and_never_by_status() {
        let audio = ProbeAudio::builtin(AudioKind::Minimal).unwrap();
        // The baseline only holds for exactly this request.
        assert_eq!(audio.prompt, "Reply OK");
        assert_eq!(silent_wav().len(), 3_244);
        assert!(silent_wav()[44..].iter().all(|&b| b == 0));
        assert_eq!(audio.block["audio_url"], data_url(&silent_wav()));

        assert_eq!(verdict(&audio, &reply("OK", 23, DEFAULT_MODEL)), "normal");
        assert_eq!(verdict(&audio, &reply("OK", 8, DEFAULT_MODEL)), "degraded");
        for unsure in [
            reply("OK", 9, DEFAULT_MODEL),
            reply("OK", 40, DEFAULT_MODEL),
            reply("OK", 23, "gpt-6.2-astra"),
            json!({ "text": "OK", "debug": { "upstream_model": DEFAULT_MODEL } }),
        ] {
            assert_eq!(verdict(&audio, &unsure), "error", "{unsure}");
        }
    }

    #[test]
    fn digits_clip_is_spoken_pcm_and_its_prompt_gives_nothing_away() {
        assert!(wav_duration_ms(DIGITS_WAV).unwrap() >= 1_500);
        assert!(DIGITS_WAV[44..].iter().any(|&b| b != 0));
        assert!(!DIGITS_PROMPT.contains(|c: char| c.is_ascii_digit()));
        let audio = ProbeAudio::builtin(AudioKind::Digits).unwrap();
        assert!(
            audio.block["audio_url"]
                .as_str()
                .unwrap()
                .starts_with("data:audio/wav;base64,UklGR")
        );
        assert_eq!(verdict(&audio, &reply("742", 88, DEFAULT_MODEL)), "normal");
        assert_eq!(
            verdict(&audio, &reply("none", 32, DEFAULT_MODEL)),
            "degraded"
        );
    }

    #[test]
    fn custom_clip_passes_on_the_words_not_the_punctuation() {
        let clip = CustomAudio::from_request(
            &json!({"data": BASE64.encode(wav(1.0, 1, 16_000, 16)), "filename": "a.wav",
                "answer": "开复盘会。请提前准备, The fox."}),
            None,
            "t".into(),
        )
        .unwrap();
        let audio = ProbeAudio::custom(&clip);
        assert_eq!(audio.prompt, DICTATION_PROMPT);
        assert_eq!(audio.block["audio_url"], clip.data_url());
        assert_eq!(
            verdict(&audio, &reply("开复盘会，请提前准备，the FOX", 90, "m")),
            "normal"
        );
        for wrong in ["none", "", "开复盘会", "开复盘会，请提前准备，the dog"] {
            assert_eq!(
                verdict(&audio, &reply(wrong, 90, "m")),
                "degraded",
                "{wrong}"
            );
        }
    }

    #[test]
    fn upload_checks_contents_size_length_answer_and_prompt() {
        for ok in [wav(0.5, 1, 8_000, 16), wav(20.0, 2, 48_000, 16)] {
            assert!(wav_duration_ms(&ok).is_ok());
        }
        let mut truncated = wav(1.0, 1, 16_000, 16);
        truncated.truncate(truncated.len() - 1);
        for bad in [
            b"ID3\x04 not a wav at all".to_vec(),
            wav(0.4, 1, 16_000, 16),
            wav(21.0, 1, 16_000, 16),
            wav(1.0, 6, 16_000, 16),
            wav(1.0, 1, 96_000, 16),
            wav(1.0, 1, 16_000, 24),
            truncated,
            vec![0; MAX_CUSTOM_AUDIO_BYTES + 1],
        ] {
            assert!(wav_duration_ms(&bad).is_err());
        }

        let data = BASE64.encode(wav(1.0, 1, 16_000, 16));
        let request = |body: Value| CustomAudio::from_request(&body, None, "t".into());
        // "one" is a substring of the built-in prompt's "none", which gives nothing away.
        for answer in ["苹果", "one"] {
            assert!(request(json!({"data": data, "answer": answer})).is_ok());
        }
        for body in [
            json!({"data": data}),
            json!({"data": data, "answer": " 。 "}),
            json!({"data": data, "answer": "None."}),
            json!({"data": data, "answer": "苹果", "prompt": "听到的是苹果吗"}),
            json!({"data": "!!!", "answer": "苹果"}),
            json!({"answer": "苹果"}),
        ] {
            assert!(request(body.clone()).is_err(), "{body}");
        }

        // Editing the answer keeps the stored file.
        let first = request(json!({"data": data, "answer": "苹果"})).unwrap();
        let edited =
            CustomAudio::from_request(&json!({"answer": "香蕉"}), Some(first.clone()), "u".into())
                .unwrap();
        assert_eq!((edited.data, edited.duration_ms), (first.data, 1_000));
        assert_eq!(edited.answer, "香蕉");
    }
}
