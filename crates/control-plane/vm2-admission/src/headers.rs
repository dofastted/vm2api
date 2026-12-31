//! Fold duplicate headers like Node (cookie "; ", fixed set first-only, others ", ") so repeated relay headers fail format check.

use crate::js;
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NodeHeaders {
    map: BTreeMap<String, String>,
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

impl NodeHeaders {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_header_map(headers: &HeaderMap) -> Self {
        Self::from_raw_pairs(headers.iter().map(|(k, v)| (k.as_str(), v.as_bytes())))
    }

    pub fn from_raw_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> Self {
        let mut map: BTreeMap<String, String> = BTreeMap::new();
        for (name, value) in pairs {
            let key = name.to_ascii_lowercase();
            let value = latin1(value);
            match map.get_mut(&key) {
                None => {
                    map.insert(key, value);
                }
                Some(_) if FIRST_WINS.contains(&key.as_str()) => {}
                Some(existing) => {
                    existing.push_str(if key == "cookie" { "; " } else { ", " });
                    existing.push_str(&value);
                }
            }
        }
        Self { map }
    }

    pub fn insert(&mut self, name: &str, value: impl Into<String>) {
        self.map.insert(name.to_ascii_lowercase(), value.into());
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.map.get(name).map(String::as_str)
    }

    pub fn text(&self, name: &str) -> &str {
        self.get(name).map(js::trim).unwrap_or("")
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.map.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

impl<K: AsRef<str>, V: Into<String>> FromIterator<(K, V)> for NodeHeaders {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let mut out = Self::new();
        for (k, v) in iter {
            out.insert(k.as_ref(), v);
        }
        out
    }
}
