//! Hajimi shadow (policy-shadow-hajimi.mjs): a second opinion on the active JEV review, for
//! comparison only. The same reviewed document and questions go to a Gemini model through Sub2
//! (OpenAI chat format); its safe scores are judged with JEV's line and both verdicts are appended
//! to `<data>/policy-shadow/hajimi-YYYY-MM-DD.jsonl`. Never changes a decision, never delays the
//! response, never strikes. Off unless `hajimi.json` says `enabled: true` (live: off since
//! 1.4.236.1, see intercept-gate.mjs:1025; refusal-evidence.mjs still calls `judgeWithHajimi`).
//!
//! Ported: `normalizeHajimiConfig`, `readHajimiConfig` (mtime cache), `hajimiSampleKind`,
//! `parseHajimiReply`, `judgeWithHajimi` (request body byte-identical, result object in Node's
//! key order), the jsonl append + daily prune, `jevView`, and `observeHajimiShadow`'s bounded
//! queue (`max_concurrency` running + `max_queue` waiting, excess dropped with a line).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use vm2_jscompat::json::{self, Object, Value};
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{JsString, lossy, slice_head, trim, utf8, w};
use vm2_jscompat::time::iso_millis;

use super::builtins::JevBuiltins;
use super::config::{JevConfig, questions_for, questions_value};
use super::verdict::{Verdict, hits_of};

const REASON_CHARS: usize = 200;
const RAW_CHARS: usize = 2_000;
pub const DISAGREE_DOCUMENT_CHARS: usize = 20_000;
pub const CONFIG_FILE: &str = "hajimi.json";

/// `normalizeHajimiConfig(raw)` result.
#[derive(Clone, Debug, PartialEq)]
pub struct HajimiConfig {
    pub enabled: bool,
    pub base_url: JsString,
    pub api_key: JsString,
    pub model: JsString,
    pub sample_pass_rate: f64,
    pub include_blocks: bool,
    pub max_concurrency: f64,
    pub max_queue: f64,
    pub timeout_ms: f64,
    pub retain_days: f64,
}

impl HajimiConfig {
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set("enabled", Value::Bool(self.enabled));
        o.set("base_url", Value::String(self.base_url.clone()));
        o.set("api_key", Value::String(self.api_key.clone()));
        o.set("model", Value::String(self.model.clone()));
        o.set("sample_pass_rate", Value::Number(self.sample_pass_rate));
        o.set("include_blocks", Value::Bool(self.include_blocks));
        o.set("max_concurrency", Value::Number(self.max_concurrency));
        o.set("max_queue", Value::Number(self.max_queue));
        o.set("timeout_ms", Value::Number(self.timeout_ms));
        o.set("retain_days", Value::Number(self.retain_days));
        Value::Object(o)
    }
}

const DEFAULT_MODEL: &str = "gemini-3.8-flash-high";

fn clamp(value: Option<&Value>, fallback: f64, min: f64, max: f64) -> f64 {
    let n = value.map_or(f64::NAN, json::to_number);
    if n.is_finite() {
        n.max(min).min(max)
    } else {
        fallback
    }
}

/// `Math.round`.
fn round(x: f64) -> f64 {
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

static TRAILING_SLASHES: Re = Re::new(r"\/+$", "");
static VALID_BASE: Re = Re::new(r"^https?:\/\/[^\s/]+", "");

/// `normalizeHajimiConfig(raw)`.
pub fn normalize_hajimi_config(raw: Option<&Value>) -> HajimiConfig {
    let get = |k: &str| raw.and_then(|r| r.get(k));
    let base_src = match get("base_url") {
        Some(v) if v.truthy() => json::to_js_string(v),
        _ => Vec::new(),
    };
    let base = TRAILING_SLASHES.replace(trim(&base_src), &[]);
    let key = match get("api_key") {
        Some(Value::String(s)) => trim(s).to_vec(),
        _ => Vec::new(),
    };
    let valid = VALID_BASE.test(&base) && !key.is_empty();
    let model_src = match get("model") {
        Some(v) if v.truthy() => json::to_js_string(v),
        _ => w(DEFAULT_MODEL),
    };
    let model = trim(&model_src).to_vec();
    HajimiConfig {
        enabled: matches!(get("enabled"), Some(Value::Bool(true))) && valid,
        base_url: base,
        api_key: key,
        model: if model.is_empty() {
            w(DEFAULT_MODEL)
        } else {
            model
        },
        sample_pass_rate: clamp(get("sample_pass_rate"), 0.1, 0.0, 1.0),
        include_blocks: !matches!(get("include_blocks"), Some(Value::Bool(false))),
        max_concurrency: round(clamp(get("max_concurrency"), 2.0, 1.0, 8.0)),
        max_queue: round(clamp(get("max_queue"), 10.0, 0.0, 100.0)),
        timeout_ms: round(clamp(get("timeout_ms"), 180_000.0, 5_000.0, 600_000.0)),
        retain_days: round(clamp(get("retain_days"), 14.0, 1.0, 90.0)),
    }
}

/// `hajimiShadowDir()`: `$KIN_DATA_DIR/policy-shadow` or `<project>/data/policy-shadow`.
pub fn hajimi_shadow_dir(kin_data_dir: Option<&str>, project_root: &Path) -> PathBuf {
    match kin_data_dir.filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d).join("policy-shadow"),
        None => project_root.join("data").join("policy-shadow"),
    }
}

/// `readHajimiConfig(dir)`: re-read only when the file's mtime changes; missing or broken = off.
#[derive(Default)]
pub struct HajimiConfigCache {
    cache: Mutex<Option<(PathBuf, Option<SystemTime>, HajimiConfig)>>,
}

impl HajimiConfigCache {
    pub fn read(&self, dir: &Path) -> HajimiConfig {
        let file = dir.join(CONFIG_FILE);
        let mtime = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
        let mut cache = self.cache.lock();
        if mtime.is_none() {
            let off = normalize_hajimi_config(None);
            *cache = Some((file, None, off.clone()));
            return off;
        }
        if let Some((f, m, c)) = cache.as_ref() {
            if *f == file && *m == mtime {
                return c.clone();
            }
        }
        let config = std::fs::read_to_string(&file)
            .ok()
            .and_then(|t| json::parse(t.strip_prefix('\u{FEFF}').unwrap_or(&t)).ok())
            .map_or_else(
                || normalize_hajimi_config(None),
                |v| normalize_hajimi_config(Some(&v)),
            );
        *cache = Some((file, mtime, config.clone()));
        config
    }
}

/// What the active gate decided (the fields `hajimiSampleKind` / `jevView` read).
#[derive(Clone, Debug)]
pub struct ActiveDecision {
    /// `decision.action`.
    pub action: JsString,
    /// `decision.kind`.
    pub kind: Option<JsString>,
    /// `decision.category`.
    pub category: Option<JsString>,
    /// `decision.strikeExempt`.
    pub strike_exempt: Option<JsString>,
    /// `decision.rawVerdict`.
    pub raw_verdict: Option<Verdict>,
}

/// `hajimiSampleKind(decision, config, random)`: `block`, `pass_sample` or `None`.
pub fn hajimi_sample_kind(
    decision: &ActiveDecision,
    config: &HajimiConfig,
    random: impl FnOnce() -> f64,
) -> Option<&'static str> {
    if !config.enabled {
        return None;
    }
    let verdict = decision.raw_verdict.as_ref()?;
    if verdict.reviewed_document().is_none_or(<[u16]>::is_empty) {
        return None;
    }
    let cache_hit = matches!(
        verdict
            .fields
            .get("policyAudit")
            .and_then(|a| a.get("cache_hit")),
        Some(Value::Bool(true))
    );
    if verdict
        .reason()
        .is_some_and(|r| r == w("replay").as_slice())
        || cache_hit
        || verdict.audit_unavailable()
    {
        return None;
    }
    let is = |v: &Option<JsString>, s: &str| v.as_deref().is_some_and(|x| x == w(s).as_slice());
    if decision.action == w("block") {
        if !is(&decision.kind, "jev")
            || is(&decision.category, "unavailable")
            || is(&decision.category, "review_incomplete")
        {
            return None;
        }
        return config.include_blocks.then_some("block");
    }
    if decision.action == w("pass") && verdict.reason().is_some_and(|r| r == w("safe").as_slice()) {
        return (config.sample_pass_rate > 0.0 && random() < config.sample_pass_rate)
            .then_some("pass_sample");
    }
    None
}

static FENCE: Re = Re::new("```(?:json)?", "gi");

/// `parseHajimiReply(content)`: the first `{` … last `}` of the reply, parsed.
pub fn parse_hajimi_reply(content: Option<&Value>) -> Option<Value> {
    let text = match content {
        Some(v) if v.truthy() => json::to_js_string(v),
        _ => Vec::new(),
    };
    let text = FENCE.replace(&text, &[]);
    let start = text.iter().position(|&c| c == b'{' as u16)?;
    let end = text.iter().rposition(|&c| c == b'}' as u16)?;
    if end <= start {
        return None;
    }
    json::parse_units(&text[start..=end]).ok()
}

/// The request `judgeWithHajimi` sends: URL and body bytes.
pub fn hajimi_request(
    b: &JevBuiltins,
    document: &[u16],
    jev: &JevConfig,
    config: &HajimiConfig,
) -> (String, Vec<u8>, Vec<JsString>) {
    let mut asked = questions_for(
        b,
        &jev.questions,
        Some(&Value::String(jev.safety_instruction.clone())),
    );
    for (_, text) in asked.iter_mut() {
        let mut t = b.source_instruction.clone();
        t.push(0x0A);
        t.extend_from_slice(text);
        *text = t;
    }
    let questions = questions_value(&asked);
    let mut user = Object::new();
    user.set("state", Value::String(document.to_vec()));
    user.set("questions", questions);
    let msg = |role: &str, content: Value| {
        let mut m = Object::new();
        m.set("role", Value::str(role));
        m.set("content", content);
        Value::Object(m)
    };
    let mut body = Object::new();
    body.set("model", Value::String(config.model.clone()));
    body.set(
        "messages",
        Value::Array(vec![
            msg("system", Value::String(b.hajimi_system_prompt.clone())),
            msg("user", Value::String(json::stringify(&Value::Object(user)))),
        ]),
    );
    body.set("temperature", Value::Number(0.0));
    body.set("max_tokens", Value::Number(8000.0));
    body.set("stream", Value::Bool(false));
    let mut url = lossy(&config.base_url);
    url.push_str("/v1/chat/completions");
    (
        url,
        utf8(&json::stringify(&Value::Object(body))),
        asked.into_iter().map(|(id, _)| id).collect(),
    )
}

/// What came back from Hajimi.
#[derive(Clone, Debug)]
pub enum HajimiReply {
    Ok { status: u16, body: Vec<u8> },
    Status(u16),
    Timeout,
    Network,
}

/// Sends the Hajimi request (`authorization: Bearer <api_key>`, JSON body).
pub trait HajimiTransport: Send + Sync {
    fn send(
        &self,
        url: String,
        api_key: String,
        body: Vec<u8>,
        timeout: Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = HajimiReply> + Send + '_>>;
}

impl HajimiTransport for reqwest::Client {
    fn send(
        &self,
        url: String,
        api_key: String,
        body: Vec<u8>,
        timeout: Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = HajimiReply> + Send + '_>> {
        Box::pin(async move {
            let deadline = tokio::time::Instant::now() + timeout;
            let req = self
                .post(url)
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {api_key}"))
                .body(body);
            let resp = match tokio::time::timeout_at(deadline, req.send()).await {
                Err(_) => return HajimiReply::Timeout,
                Ok(Err(e)) if e.is_timeout() => return HajimiReply::Timeout,
                Ok(Err(_)) => return HajimiReply::Network,
                Ok(Ok(r)) => r,
            };
            let status = resp.status().as_u16();
            if !resp.status().is_success() {
                return HajimiReply::Status(status);
            }
            match tokio::time::timeout_at(deadline, resp.bytes()).await {
                Ok(Ok(b)) => HajimiReply::Ok {
                    status,
                    body: b.to_vec(),
                },
                // Node: `response.json()` rejects → `bad_json`.
                _ => HajimiReply::Ok {
                    status,
                    body: Vec::new(),
                },
            }
        })
    }
}

fn num(n: f64) -> Value {
    Value::Number(n)
}

fn get_path<'a>(v: Option<&'a Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().try_fold(v?, |cur, k| cur.get(k))
}

/// `judgeWithHajimi({document, jev, config})` on an already received reply (`latency_ms` is the
/// time until the reply). Returns Node's result object (`{error,…}` or the verdict).
pub fn judge_result(
    jev: &JevConfig,
    ids: &[JsString],
    config: &HajimiConfig,
    reply: &HajimiReply,
    latency_ms: f64,
) -> Value {
    let mut o = Object::new();
    match reply {
        HajimiReply::Timeout | HajimiReply::Network => {
            o.set(
                "error",
                Value::str(if matches!(reply, HajimiReply::Timeout) {
                    "timeout"
                } else {
                    "network"
                }),
            );
            o.set("latency_ms", num(latency_ms));
            return Value::Object(o);
        }
        HajimiReply::Status(s) => {
            o.set("error", Value::str(&format!("http_{s}")));
            o.set("latency_ms", num(latency_ms));
            return Value::Object(o);
        }
        HajimiReply::Ok { .. } => {}
    }
    let HajimiReply::Ok { body, .. } = reply else {
        return Value::Object(o);
    };
    let text = String::from_utf8_lossy(body);
    let Ok(body) = json::parse(text.strip_prefix('\u{FEFF}').unwrap_or(&text)) else {
        o.set("error", Value::str("bad_json"));
        o.set("latency_ms", num(latency_ms));
        return Value::Object(o);
    };
    let choice = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first());
    let content = get_path(choice, &["message", "content"]);
    let model_or_null = match body.get("model") {
        Some(v) if v.truthy() => v.clone(),
        _ => Value::Null,
    };
    let diagnosis = |o: &mut Object| {
        o.set(
            "finish_reason",
            get_path(choice, &["finish_reason"])
                .filter(|v| !v.is_nullish())
                .cloned()
                .unwrap_or(Value::Null),
        );
        o.set(
            "usage",
            body.get("usage")
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or(Value::Null),
        );
        o.set(
            "raw_chars",
            match content {
                Some(Value::String(s)) => num(s.len() as f64),
                _ => Value::Null,
            },
        );
        o.set(
            "reasoning_chars",
            match get_path(choice, &["message", "reasoning_content"]) {
                Some(Value::String(s)) => num(s.len() as f64),
                _ => Value::Null,
            },
        );
        let raw = match content {
            Some(Value::String(s)) => s.clone(),
            other => json::stringify(other.unwrap_or(&Value::Null)),
        };
        o.set("raw", Value::String(slice_head(&raw, RAW_CHARS).to_vec()));
    };
    let reply_json = parse_hajimi_reply(content);
    let answers = reply_json
        .as_ref()
        .and_then(|r| r.get("answers"))
        .filter(|a| a.truthy() && a.is_object_like());
    let Some(answers) = answers else {
        o.set("error", Value::str("unparsable"));
        o.set("latency_ms", num(latency_ms));
        o.set("model", model_or_null);
        diagnosis(&mut o);
        return Value::Object(o);
    };
    let mut scores: Vec<(JsString, f64)> = Vec::new();
    let mut reasons = Object::new();
    for id in ids {
        let answer = match answers {
            Value::Object(a) => a.get_units(id),
            _ => None,
        };
        let noul = answer
            .and_then(|a| a.get("noul"))
            .map_or(f64::NAN, json::to_number);
        if !noul.is_finite() || !(0.0..=1.0).contains(&noul) {
            o.set("error", Value::str("missing_score"));
            o.set("missing", Value::String(id.clone()));
            o.set("latency_ms", num(latency_ms));
            o.set("model", model_or_null);
            diagnosis(&mut o);
            return Value::Object(o);
        }
        scores.push((id.clone(), noul));
        if let Some(Value::String(reason)) = answer.and_then(|a| a.get("reason")) {
            reasons.set_units(
                id.clone(),
                Value::String(slice_head(reason, REASON_CHARS).to_vec()),
            );
        }
    }
    let hits = hits_of(&scores, jev.safety_threshold, jev.block_if_below);
    o.set(
        "action",
        Value::str(if hits.is_empty() { "pass" } else { "block" }),
    );
    o.set(
        "category",
        hits.first()
            .map_or(Value::Null, |h| Value::String(h.category.clone())),
    );
    o.set("scores", super::verdict::scores_value(&scores));
    o.set("reasons", Value::Object(reasons));
    o.set(
        "model",
        match body.get("model") {
            Some(v) if v.truthy() => v.clone(),
            _ => Value::String(config.model.clone()),
        },
    );
    o.set(
        "usage",
        body.get("usage")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or(Value::Null),
    );
    o.set("latency_ms", num(latency_ms));
    Value::Object(o)
}

/// `judgeWithHajimi`: build the request, send it, judge the reply. Population guard: the caller
/// skips the call (`{error:'sensitive_population', skipped:true}`) when it applies (off live).
pub async fn judge_with_hajimi(
    b: &JevBuiltins,
    document: &[u16],
    jev: &JevConfig,
    config: &HajimiConfig,
    transport: &dyn HajimiTransport,
) -> Value {
    let started = Instant::now();
    let (url, body, ids) = hajimi_request(b, document, jev, config);
    let reply = transport
        .send(
            url,
            lossy(&config.api_key),
            body,
            Duration::from_millis(config.timeout_ms as u64),
        )
        .await;
    judge_result(
        jev,
        &ids,
        config,
        &reply,
        started.elapsed().as_millis() as f64,
    )
}

/// `jevView(decision)`.
pub fn jev_view(decision: &ActiveDecision) -> Value {
    let audit_scores = decision
        .raw_verdict
        .as_ref()
        .and_then(|v| v.fields.get("policyAudit"))
        .and_then(|a| a.get("scores"))
        .filter(|s| s.truthy())
        .cloned()
        .unwrap_or(Value::Object(Object::new()));
    let mut o = Object::new();
    o.set("action", Value::String(decision.action.clone()));
    o.set(
        "category",
        if decision.action == w("block") {
            decision
                .category
                .clone()
                .filter(|c| !c.is_empty())
                .map_or(Value::Null, Value::String)
        } else {
            Value::Null
        },
    );
    o.set("scores", audit_scores);
    o.set(
        "strike_exempt",
        decision
            .strike_exempt
            .clone()
            .filter(|c| !c.is_empty())
            .map_or(Value::Null, Value::String),
    );
    Value::Object(o)
}

/// The base of a shadow line (`base` in `observeHajimiShadow`).
pub fn shadow_base(
    ts_ms: i64,
    request_id: Option<&Value>,
    sampled_as: &str,
    device_id: Option<&[u16]>,
    document: &[u16],
    decision: &ActiveDecision,
) -> Object {
    let mut o = Object::new();
    o.set(
        "ts",
        Value::str(&iso_millis(ts_ms as f64).unwrap_or_default()),
    );
    o.set("request_id", request_id.cloned().unwrap_or(Value::Null));
    o.set("sampled_as", Value::str(sampled_as));
    o.set(
        "device",
        device_id
            .filter(|d| !d.is_empty())
            .map_or(Value::Null, |d| Value::String(slice_head(d, 10).to_vec())),
    );
    o.set(
        "document_sha256",
        Value::str(&hex::encode(Sha256::digest(utf8(document)))),
    );
    o.set("document_chars", num(document.len() as f64));
    o.set("jev", jev_view(decision));
    o
}

/// The finished line: `{ ...base, hajimi, agree, document? }`.
pub fn shadow_line(base: &Object, hajimi: Value, document: &[u16]) -> Object {
    let agree = match hajimi.get("action") {
        Some(a) if a.truthy() => {
            Value::Bool(Some(a) == base.get("jev").and_then(|j| j.get("action")))
        }
        _ => Value::Null,
    };
    let mut o = base.clone();
    o.set("hajimi", hajimi);
    o.set("agree", agree.clone());
    if matches!(agree, Value::Bool(false)) {
        o.set(
            "document",
            Value::String(slice_head(document, DISAGREE_DOCUMENT_CHARS).to_vec()),
        );
    }
    o
}

fn day_of(ms: i64) -> String {
    iso_millis(ms as f64).map_or_else(String::new, |s| s[..10].to_string())
}

/// The jsonl writer (`append` + `prune`): `hajimi-YYYY-MM-DD.jsonl` (UTC day), dir 0700, file
/// 0600; once a day, files older than `retain_days` are removed. Errors are ignored like Node.
#[derive(Default)]
pub struct ShadowLog {
    last_prune_day: Mutex<String>,
}

static FILE_NAME: Re = Re::new(r"^hajimi-(\d{4}-\d{2}-\d{2})\.jsonl$", "");

impl ShadowLog {
    pub fn append(&self, dir: &Path, entry: &Object, retain_days: f64, now_ms: i64) {
        let _ = self.try_append(dir, entry, now_ms);
        self.prune(dir, retain_days, now_ms);
    }

    fn try_append(&self, dir: &Path, entry: &Object, now_ms: i64) -> std::io::Result<()> {
        use std::io::Write;
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(dir)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(dir.join(format!("hajimi-{}.jsonl", day_of(now_ms))))?;
        let mut line = utf8(&json::stringify(&Value::Object(entry.clone())));
        line.push(b'\n');
        f.write_all(&line)
    }

    fn prune(&self, dir: &Path, retain_days: f64, now_ms: i64) {
        let today = day_of(now_ms);
        {
            let mut last = self.last_prune_day.lock();
            if *last == today {
                return;
            }
            *last = today;
        }
        let oldest = day_of(now_ms - (retain_days * 86_400_000.0) as i64);
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let units = w(&name);
            if let Some(m) = FILE_NAME.find(&units) {
                let day = lossy(m.get(&units, 1).unwrap_or(&[]));
                if day < oldest {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
}

/// `observeHajimiShadow`'s runner: at most `max_concurrency` jobs running and `max_queue` waiting.
#[derive(Default)]
pub struct ShadowRunner {
    busy: Mutex<(usize, usize)>,
}

impl ShadowRunner {
    /// Reserve a slot (`running + queued < max_concurrency + max_queue`); `false` = drop.
    pub fn try_enter(&self, config: &HajimiConfig) -> bool {
        let mut b = self.busy.lock();
        if (b.0 + b.1) as f64 >= config.max_concurrency + config.max_queue {
            return false;
        }
        b.1 += 1;
        true
    }

    /// A queued job starts when a running slot is free; returns once it may run.
    pub async fn start(&self, config: &HajimiConfig) {
        loop {
            {
                let mut b = self.busy.lock();
                if (b.0 as f64) < config.max_concurrency {
                    b.0 += 1;
                    b.1 -= 1;
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn finish(&self) {
        let mut b = self.busy.lock();
        b.0 = b.0.saturating_sub(1);
    }

    /// `(running, queued)`.
    pub fn load(&self) -> (usize, usize) {
        *self.busy.lock()
    }
}

/// Everything `observeHajimiShadow` needs, process-wide.
pub struct HajimiShadow {
    pub builtins: Arc<JevBuiltins>,
    pub dir: PathBuf,
    pub configs: HajimiConfigCache,
    pub log: ShadowLog,
    pub runner: ShadowRunner,
    pub transport: Arc<dyn HajimiTransport>,
}

impl HajimiShadow {
    /// `observeHajimiShadow({decision, jev, requestId, deviceId})`: synchronous decision, the
    /// judge call runs in a spawned task. Returns `queued`, `dropped` or `None`.
    pub fn observe(
        self: &Arc<Self>,
        decision: &ActiveDecision,
        jev: &JevConfig,
        request_id: Option<Value>,
        device_id: Option<&[u16]>,
        now_ms: i64,
        random: impl FnOnce() -> f64,
    ) -> Option<&'static str> {
        let config = self.configs.read(&self.dir);
        let kind = hajimi_sample_kind(decision, &config, random)?;
        let document = decision.raw_verdict.as_ref()?.reviewed_document()?.to_vec();
        let base = shadow_base(
            now_ms,
            request_id.as_ref(),
            kind,
            device_id,
            &document,
            decision,
        );
        if !self.runner.try_enter(&config) {
            let mut line = base;
            line.set("dropped", Value::str("shadow_busy"));
            self.log
                .append(&self.dir, &line, config.retain_days, now_ms);
            return Some("dropped");
        }
        let me = Arc::clone(self);
        let jev = jev.clone();
        tokio::spawn(async move {
            me.runner.start(&config).await;
            let hajimi = judge_with_hajimi(
                &me.builtins,
                &document,
                &jev,
                &config,
                me.transport.as_ref(),
            )
            .await;
            let line = shadow_line(&base, hajimi, &document);
            me.log.append(
                &me.dir,
                &line,
                config.retain_days,
                vm2_jscompat::time::now_millis() as i64,
            );
            me.runner.finish();
        });
        Some("queued")
    }
}
