//! Scheduled Dubias checks reuse the same in-process Responses transport as the panel.
//! Nothing from a model turn goes into the record or the tracing layer.
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) const METHOD: &str = "dubias-v1";
pub(crate) const BANK: &str = "567fb2bf";
pub(crate) const BANK_SIZE: u64 = SIZE;
const SIZE: u64 = 89;
const PYTHON: &str = "/usr/bin/python3";
fn worker_path() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("KIN_DUBIAS_WORKER_PY") {
        let p = PathBuf::from(custom.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let installed = PathBuf::from("/opt/vm2api/quality/worker.py");
    if installed.is_file() {
        return Some(installed);
    }
    let repo_worker =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../tools/dubias/worker.py");
    repo_worker.is_file().then_some(repo_worker)
}

fn parse_value(digits: &[u8]) -> i32 {
    let trimmed = if digits.len() > 3 {
        let first_nz = digits
            .iter()
            .position(|&b| b != b'0')
            .unwrap_or(digits.len());
        &digits[first_nz..]
    } else {
        digits
    };
    if trimmed.len() > 3 {
        return -1;
    }
    let mut val = 0i32;
    for &b in trimmed {
        val = val * 10 + i32::from(b - b'0');
    }
    val
}

/// Deterministic Rust port of `lmfpd/_features.py::parse_numbers`.
pub(crate) fn parse_numbers(text: &str) -> Vec<u16> {
    let bytes = text.as_bytes();
    let mut best: Vec<u16> = Vec::new();
    let mut current: Vec<u16> = Vec::new();
    let mut prev_end = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if !current.is_empty()
                && start > prev_end
                && text[prev_end..start].chars().any(char::is_alphabetic)
            {
                if current.len() > best.len() {
                    best = std::mem::take(&mut current);
                } else {
                    current.clear();
                }
            }
            let val = parse_value(&bytes[start..i]);
            if (1..=355).contains(&val) {
                current.push(val as u16);
            }
            prev_end = i;
        } else {
            i += 1;
        }
    }
    if current.len() > best.len() {
        current
    } else {
        best
    }
}

pub(crate) fn min_required_numbers(expected_count: usize) -> usize {
    ((expected_count as f64) * 0.55).ceil() as usize
}

pub(crate) fn is_retryable_sample_error(code: &str) -> bool {
    matches!(
        code,
        "too_short" | "duplicate" | "timeout" | "output_overflow" | "incomplete"
    )
}

pub(crate) async fn worker(task: Value) -> Option<Value> {
    tokio::time::timeout(Duration::from_secs(12), async {
        let data = serde_json::to_vec(&task).ok()?;
        if data.len() > 320_000 {
            return None;
        }
        let worker = worker_path()?;
        let mut child = tokio::process::Command::new(PYTHON)
            // No `-S`: the image installs numpy in the system dist-packages.
            .args(["-IB"])
            .arg(&worker)
            .env_clear()
            .current_dir("/")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdin = child.stdin.take()?;
        stdin.write_all(&data).await.ok()?;
        drop(stdin);
        let mut bytes = Vec::new();
        child
            .stdout
            .take()?
            .take(32_769)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        if bytes.len() > 32_768 || !child.wait().await.ok()?.success() {
            return None;
        }
        let reply: Value = serde_json::from_slice(&bytes).ok()?;
        Some(reply)
    })
    .await
    .ok()
    .flatten()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
    prompt: String,
    expected_count: usize,
}

pub(crate) struct Round {
    id: String,
    questions: [Question; 3],
    binding: Option<String>,
    reported: Option<String>,
    samples: Vec<Value>,
}

/// Whether this host can run the server-side scorer at all.
pub(crate) fn installed() -> bool {
    std::path::Path::new(PYTHON).is_file() && worker_path().is_some()
}

/// Shape one panel test-chat result as the fingerprint sample that [`Round`] and the browser
/// scorer accept: echo the round, prove the slot's credential binding, and report failures by
/// stable `fingerprint_*` codes.
pub fn sample_reply(slot: &str, mut out: Value, round: &str, binding: &str) -> Value {
    if out["ok"] != true {
        let code = match out["error"]["code"]
            .as_str()
            .unwrap_or("fingerprint_failed")
        {
            "aborted"
            | "stream_timeout"
            | "gateway_timeout"
            | "upstream_timeout"
            | "upstream_stream_idle_timeout"
            | "stream_idle_timeout" => "fingerprint_timeout",
            "output_overflow" => "fingerprint_output_overflow",
            "node_cooldown" => "fingerprint_cooldown",
            "account_quota_exhausted" => "fingerprint_quota_exhausted",
            "response_incomplete" | "response_not_completed" | "no_terminal_event" => {
                "fingerprint_incomplete"
            }
            other => other,
        };
        return json!({"ok": false, "vm_id": slot, "error": {"code": code}});
    }
    out["round"] = json!(round);
    out["binding"] = json!(binding);
    out["reported_model"] = out["debug"]["upstream_model"].clone();
    out
}

impl Round {
    pub(crate) async fn prepare(model: &str) -> Result<Self, String> {
        let ready = worker(json!({"model":model})).await.unwrap_or_default();
        Self::from_ready(ready)
            .ok_or_else(|| "离线评分器自检失败或不支持该模型，未发送模型请求".into())
    }

    fn from_ready(mut ready: Value) -> Option<Self> {
        if ready["code"] != "ready" || ready["bank"] != BANK || ready["candidates"] != SIZE {
            return None;
        }
        let questions: [Question; 3] = serde_json::from_value(ready["challenges"].take()).ok()?;
        for (i, q) in questions.iter().enumerate() {
            if !(292..=332).contains(&q.expected_count)
                || q.prompt.len() > 4096
                || q.prompt.contains('\0')
                || !q.prompt.contains(&q.expected_count.to_string())
                || questions[..i]
                    .iter()
                    .any(|p| p.expected_count == q.expected_count || p.prompt == q.prompt)
            {
                return None;
            }
        }
        Some(Self {
            id: uuid::Uuid::new_v4().to_string(),
            questions,
            binding: None,
            reported: None,
            samples: Vec::new(),
        })
    }

    pub(crate) fn request(&self, model: &str) -> Value {
        let q = &self.questions[self.samples.len()];
        let mut args = json!({"model":model,"reasoning_effort":"low","prompt":q.prompt,
            "fingerprint":{"method":METHOD,"round":self.id}});
        if let Some(binding) = &self.binding {
            args["fingerprint"]["binding"] = json!(binding);
        }
        args
    }

    pub(crate) fn accept(
        &mut self,
        slot: &str,
        model: &str,
        mut out: Value,
    ) -> Result<(), &'static str> {
        let Some(q) = self.questions.get(self.samples.len()) else {
            return Err("invalid_sample");
        };
        if out["ok"] != true {
            return Err(match out["error"]["code"].as_str() {
                Some("fingerprint_stale") => "stale",
                Some("fingerprint_incomplete") => "incomplete",
                Some("aborted" | "fingerprint_timeout" | "fingerprint_stream_idle_timeout") => {
                    "timeout"
                }
                Some("fingerprint_output_overflow") => "output_overflow",
                Some(
                    "fingerprint_unavailable"
                    | "fingerprint_quota_exhausted"
                    | "fingerprint_cooldown",
                ) => "busy",
                _ => "sample_failed",
            });
        }
        if out["vm_id"] != slot
            || out["model"] != model
            || out["round"] != self.id
            || !matches!(out["status"].as_u64(), Some(200..=299))
            || out["stop_reason"] != "completed"
            || !out["text"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 16384)
        {
            return Err("incomplete");
        }
        let binding = out["binding"].as_str().ok_or("stale")?;
        if binding.len() != 64
            || !binding
                .as_bytes()
                .iter()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            || self.binding.as_deref().is_some_and(|v| v != binding)
        {
            return Err("stale");
        }
        let name = |k: &str| {
            if out[k].is_null() {
                Some("")
            } else {
                out[k].as_str()
            }
        };
        let request = name("request_model").ok_or("model_changed")?;
        let reported = name("reported_model").ok_or("model_changed")?;
        if (!request.is_empty() && request != model)
            || reported.len() > 128
            || self.reported.as_deref().is_some_and(|v| v != reported)
        {
            return Err("model_changed");
        }
        self.binding = Some(binding.to_owned());
        self.reported = Some(reported.to_owned());
        self.samples
            .push(json!({"expected_count":q.expected_count,"text":out["text"].take()}));
        Ok(())
    }

    pub(crate) fn accepted_count(&self) -> u64 {
        self.samples.len() as u64
    }

    pub(crate) fn accept_checked(
        &mut self,
        slot: &str,
        model: &str,
        out: Value,
    ) -> Result<(), &'static str> {
        let Some(q) = self.questions.get(self.samples.len()) else {
            return Err("invalid_sample");
        };
        if out["ok"] != true {
            return Err(match out["error"]["code"].as_str() {
                Some("fingerprint_stale") => "stale",
                Some("fingerprint_incomplete") => "incomplete",
                Some("aborted" | "fingerprint_timeout" | "fingerprint_stream_idle_timeout") => {
                    "timeout"
                }
                Some("fingerprint_output_overflow") => "output_overflow",
                Some(
                    "fingerprint_unavailable"
                    | "fingerprint_quota_exhausted"
                    | "fingerprint_cooldown",
                ) => "busy",
                _ => "sample_failed",
            });
        }
        let text = out["text"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.chars().count() <= 16384);
        if out["vm_id"] != slot
            || out["model"] != model
            || out["round"] != self.id
            || !matches!(out["status"].as_u64(), Some(200..=299))
            || out["stop_reason"] != "completed"
            || text.is_none()
        {
            return Err("incomplete");
        }
        let binding = out["binding"].as_str().ok_or("stale")?;
        if binding.len() != 64
            || !binding
                .as_bytes()
                .iter()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            || self.binding.as_deref().is_some_and(|v| v != binding)
        {
            return Err("stale");
        }
        let name = |k: &str| {
            if out[k].is_null() {
                Some("")
            } else {
                out[k].as_str()
            }
        };
        let request = name("request_model").ok_or("model_changed")?;
        let reported = name("reported_model").ok_or("model_changed")?;
        if (!request.is_empty() && request != model)
            || reported.len() > 128
            || self.reported.as_deref().is_some_and(|v| v != reported)
        {
            return Err("model_changed");
        }
        let mut seq = parse_numbers(text.unwrap_or(""));
        seq.truncate(q.expected_count);
        if seq.len() < min_required_numbers(q.expected_count) {
            return Err("too_short");
        }
        for prev in &self.samples {
            let prev_exp = prev["expected_count"].as_u64().unwrap_or(0) as usize;
            let mut prev_seq = parse_numbers(prev["text"].as_str().unwrap_or(""));
            prev_seq.truncate(prev_exp);
            let n = seq.len().min(prev_seq.len());
            if seq[..n] == prev_seq[..n] {
                return Err("duplicate");
            }
        }
        self.accept(slot, model, out)
    }

    pub(crate) fn complete(&self) -> bool {
        self.samples.len() == 3
    }
    pub(crate) fn reported_model(&self) -> Option<&str> {
        self.reported.as_deref().filter(|s| !s.is_empty())
    }
    pub(crate) async fn score_raw(self, model: &str) -> Value {
        if self.samples.len() != 3 {
            return empty("incomplete");
        }
        worker(json!({"model": model, "samples": self.samples}))
            .await
            .unwrap_or_default()
    }
}

pub(crate) fn empty(code: &'static str) -> Value {
    json!({"bank":BANK,"candidates":SIZE,"valid":0,"code":code})
}

// Persist only allowlisted fields from the fixed local reference bank. The
// confidence describes a closed set, not a server-supplied routing identifier.
pub(crate) fn model_meta(id: &str) -> Option<(String, String)> {
    static MODELS: OnceLock<HashMap<String, (String, String)>> = OnceLock::new();
    let map = MODELS.get_or_init(|| {
        let mut out = HashMap::new();
        let bank = include_str!("dubias_bank.json");
        if let Ok(v) = serde_json::from_str::<Value>(bank) {
            if let Some(rows) = v["models"].as_array() {
                if rows.len() == SIZE as usize {
                    for r in rows {
                        if let Some(mid) = r["id"].as_str() {
                            let display = r["display_name"].as_str().unwrap_or(mid).to_owned();
                            let family = r["family_name"]
                                .as_str()
                                .or_else(|| r["family"].as_str())
                                .unwrap_or("")
                                .to_owned();
                            out.insert(mid.to_owned(), (display, family));
                        }
                    }
                }
            }
        }
        out
    });
    map.get(id).cloned()
}

pub(crate) fn known_model(id: &str) -> bool {
    model_meta(id).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panel_reply_satisfies_the_round_contract() {
        let question = |n: u64| json!({"prompt": format!("list {n} numbers"), "expected_count": n});
        let mut round = Round::from_ready(json!({
            "code": "ready", "bank": BANK, "candidates": SIZE,
            "challenges": [question(300), question(301), question(302)],
        }))
        .unwrap();
        let args = round.request("gpt-6.3-astra");
        let numbers: Vec<String> = (1..=300).map(|n| n.to_string()).collect();
        let chat = json!({
            "ok": true, "vm_id": "vm-1", "model": "gpt-6.3-astra", "status": 200,
            "stop_reason": "completed", "text": numbers.join(","),
            "debug": {"upstream_model": "gpt-6.3-astra"},
        });
        let echoed = args["fingerprint"]["round"].as_str().unwrap();
        let binding = "a".repeat(64);
        let reply = sample_reply("vm-1", chat.clone(), echoed, &binding);
        assert_eq!(round.accept_checked("vm-1", "gpt-6.3-astra", reply), Ok(()));
        // The next request pins the binding; another credential invalidates the round.
        let next = round.request("gpt-6.3-astra");
        assert_eq!(next["fingerprint"]["binding"], json!(binding));
        let other = sample_reply("vm-1", chat, echoed, &"b".repeat(64));
        assert_eq!(
            round.accept_checked("vm-1", "gpt-6.3-astra", other),
            Err("stale")
        );
    }
}
