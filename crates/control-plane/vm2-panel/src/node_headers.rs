//! Request headers as Node's `IncomingMessage.headers` sees them.
//!
//! Node folds duplicate request headers before any panel code runs (verified by the
//! `header_folding` golden, which round-trips raw requests through `node:http`):
//! * a fixed set (authorization, host, user-agent, ...) keeps the first value;
//! * `cookie` joins with `"; "`; `set-cookie` stays a list;
//! * everything else joins with `", "`.
//!
//! Values are decoded as latin1, as Node does.

use http::HeaderMap;
use std::collections::BTreeMap;

const FIRST_WINS: &[&str] = &[
    "age",
    "authorization",
    "content-length",
    "content-type",
    "etag",
    "expires",
    "from",
    "host",
    "if-modified-since",
    "if-unmodified-since",
    "last-modified",
    "location",
    "max-forwards",
    "proxy-authorization",
    "referer",
    "retry-after",
    "server",
    "user-agent",
];

/// Lower-cased header name -> folded value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NodeHeaders {
    map: BTreeMap<String, String>,
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

impl NodeHeaders {
    pub fn from_header_map(headers: &HeaderMap) -> Self {
        let mut map: BTreeMap<String, String> = BTreeMap::new();
        for name in headers.keys() {
            let key = name.as_str().to_ascii_lowercase();
            let mut values = headers.get_all(name).iter().map(|v| latin1(v.as_bytes()));
            let folded = if FIRST_WINS.contains(&key.as_str()) {
                values.next().unwrap_or_default()
            } else if key == "cookie" {
                values.collect::<Vec<_>>().join("; ")
            } else {
                values.collect::<Vec<_>>().join(", ")
            };
            map.insert(key, folded);
        }
        Self { map }
    }

    /// Build from already-folded pairs (tests / golden replays).
    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Self {
            map: pairs
                .into_iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.to_owned()))
                .collect(),
        }
    }

    /// `req.headers[name]` (`undefined` -> `None`).
    /// Case-insensitive remove (used when viewer roles strip `if-none-match`).
    pub fn remove(&mut self, name: &str) {
        self.map.remove(&name.to_ascii_lowercase());
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.map.get(name).map(String::as_str)
    }

    /// `req.headers[name] || ''`.
    pub fn get_or_empty(&self, name: &str) -> &str {
        self.get(name).unwrap_or("")
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.map.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}
