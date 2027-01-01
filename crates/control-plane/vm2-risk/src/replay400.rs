use crate::js::{Obj, vs};
use crate::upstream::classify_upstream_400;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use vm2_jscompat::json::{self, Value};
use vm2_jscompat::string::{JsString, utf8};

pub const UPSTREAM_400_REPLAY_TTL_MS: i64 = 10 * 60_000;
pub const UPSTREAM_400_REPLAY_MAX_ENTRIES: usize = 20_000;
pub const UPSTREAM_400_REPLAY_CODE: &str = "upstream_400_replay";

#[derive(Clone, Copy, Debug)]
pub enum ReplayBody<'a> {
    Raw(&'a [u8]),
    Digest(&'a str),
    Parsed(&'a Value),
}

pub fn upstream_400_replay_key(
    api_key_id: Option<&str>,
    protocol: &str,
    path: &str,
    bodies: &[ReplayBody<'_>],
) -> Option<String> {
    let mut bytes: Option<Vec<u8>> = None;
    for b in bodies {
        match *b {
            ReplayBody::Raw(raw) => {
                bytes = Some(raw.to_vec());
                break;
            }
            ReplayBody::Digest(d)
                if d.len() == 64
                    && d.bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) =>
            {
                bytes = Some(format!("sha256:{d}").into_bytes());
                break;
            }
            ReplayBody::Digest(_) => {}
            ReplayBody::Parsed(v) => {
                bytes = Some(utf8(&json::stringify(v)));
                break;
            }
        }
    }
    let bytes = bytes.filter(|b| !b.is_empty())?;
    let mut h = Sha256::new();
    h.update(
        api_key_id
            .filter(|k| !k.is_empty())
            .unwrap_or("master")
            .as_bytes(),
    );
    h.update(b"\0");
    h.update(protocol.as_bytes());
    h.update(b"\0");
    h.update(path.split('?').next().unwrap_or("").as_bytes());
    h.update(b"\0");
    h.update(&bytes);
    Some(hex::encode(h.finalize()))
}

pub fn request_body_digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReplayEntry {
    pub category: String,
    pub label: String,
    pub request_id: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RememberOutcome {
    NotUpstream400,
    Skipped(String),
    Remembered(ReplayEntry),
}

#[derive(Default)]
struct Ordered {
    map: HashMap<String, (u64, ReplayEntry)>,
    order: VecDeque<(u64, String)>,
    seq: u64,
}

impl Ordered {
    fn len(&self) -> usize {
        self.map.len()
    }
    fn get(&self, k: &str) -> Option<&ReplayEntry> {
        self.map.get(k).map(|(_, e)| e)
    }
    fn delete(&mut self, k: &str) {
        self.map.remove(k);
        self.compact();
    }
    fn set(&mut self, k: String, e: ReplayEntry) {
        self.seq += 1;
        self.order.push_back((self.seq, k.clone()));
        self.map.insert(k, (self.seq, e));
    }
    fn compact(&mut self) {
        if self.order.len() > 2 * self.map.len() + 64 {
            let map = &self.map;
            self.order
                .retain(|(s, k)| map.get(k).is_some_and(|(seq, _)| seq == s));
        }
    }
    fn oldest(&mut self) -> Option<String> {
        while let Some((s, k)) = self.order.front() {
            if self.map.get(k).is_some_and(|(seq, _)| seq == s) {
                return Some(k.clone());
            }
            self.order.pop_front();
        }
        None
    }
    fn sweep(&mut self, now: i64, max: usize) {
        self.map.retain(|_, (_, e)| e.expires_at > now);
        self.compact();
        while self.map.len() > max {
            match self.oldest() {
                Some(k) => {
                    self.map.remove(&k);
                }
                None => break,
            }
        }
    }
}

pub struct Upstream400Replay {
    inner: Mutex<Ordered>,
    max_entries: usize,
}

impl Default for Upstream400Replay {
    fn default() -> Self {
        Self::new(UPSTREAM_400_REPLAY_MAX_ENTRIES)
    }
}

impl Upstream400Replay {
    pub fn new(max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(Ordered::default()),
            max_entries,
        }
    }

    pub fn find(&self, key: Option<&str>, now: i64) -> Option<ReplayEntry> {
        let key = key.filter(|k| !k.is_empty())?;
        let mut g = self.inner.lock();
        let e = g.get(key)?.clone();
        if e.expires_at <= now {
            g.delete(key);
            return None;
        }
        Some(e)
    }

    pub fn remember(
        &self,
        key: Option<&str>,
        result: &Value,
        classifier: Option<&Value>,
        phrases: &[JsString],
        request_id: Option<&str>,
        now: i64,
    ) -> RememberOutcome {
        let Some(key) = key.filter(|k| !k.is_empty()) else {
            return RememberOutcome::NotUpstream400;
        };
        let Some(verdict) = classify_upstream_400(result, phrases, classifier) else {
            return RememberOutcome::NotUpstream400;
        };
        if !verdict.block_session || verdict.category == "policy_refusal" {
            return RememberOutcome::Skipped(verdict.category.to_string());
        }
        let entry = ReplayEntry {
            category: verdict.category.to_string(),
            label: if verdict.label.is_empty() {
                verdict.category.to_string()
            } else {
                verdict.label.to_string()
            },
            request_id: request_id.filter(|r| !r.is_empty()).map(str::to_string),
            created_at: now,
            expires_at: now + UPSTREAM_400_REPLAY_TTL_MS,
        };
        let mut g = self.inner.lock();
        g.delete(key);
        g.set(key.to_string(), entry.clone());
        if g.len() > self.max_entries || g.len() % 256 == 0 {
            g.sweep(now, self.max_entries);
        }
        RememberOutcome::Remembered(entry)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn reset(&self) {
        *self.inner.lock() = Ordered::default();
    }
}

pub fn upstream_400_replay_error(entry: Option<&ReplayEntry>, now: i64) -> (u16, Value) {
    let expires = entry.map_or(now, |e| if e.expires_at == 0 { now } else { e.expires_at });
    let ttl = ((expires - now) as f64 / 1000.0).ceil().max(1.0);
    let category = entry
        .map(|e| e.category.as_str())
        .filter(|c| !c.is_empty())
        .unwrap_or("unknown");
    let body = Obj::new()
        .str("type", "error")
        .set(
            "error",
            Obj::new()
                .str("type", "invalid_request_error")
                .str("code", UPSTREAM_400_REPLAY_CODE)
                .str(
                    "message",
                    "这个请求和刚才被上游以 400 拒绝的请求完全相同，已直接拒绝（10 分钟内不再转发同样的内容）；请修改请求后再试。",
                )
                .set(
                    "details",
                    Obj::new().bool("retryable", false).set("category", vs(category)).num("retry_after_seconds", ttl).done(),
                )
                .done(),
        )
        .done();
    (400, body)
}
