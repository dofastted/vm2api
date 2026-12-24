//! Environment: a frozen snapshot of the process env (read once at boot, injectable in tests) and the
//! JS idioms Node uses to read it.

use crate::jscompat_local::number::string_to_number;
use std::collections::HashMap;

/// Frozen environment snapshot.
#[derive(Debug, Clone, Default)]
pub struct EnvMap {
    vars: HashMap<String, String>,
}

impl EnvMap {
    /// Snapshot of `std::env::vars_os()` (non-UTF-8 values are converted lossily, as Node does).
    pub fn from_process() -> Self {
        let vars = std::env::vars_os()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        Self { vars }
    }

    pub fn from_pairs<K: Into<String>, V: Into<String>>(
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        Self {
            vars: pairs
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        }
    }

    /// `process.env.NAME` (`None` = undefined).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// `process.env.NAME || default` (empty string falls through).
    pub fn or<'a>(&'a self, name: &str, default: &'a str) -> &'a str {
        self.get(name).filter(|v| !v.is_empty()).unwrap_or(default)
    }

    /// `process.env.A || process.env.B` → `None` when both are empty/unset.
    pub fn first_truthy(&self, names: &[&str]) -> Option<&str> {
        names
            .iter()
            .find_map(|n| self.get(n).filter(|v| !v.is_empty()))
    }

    /// `process.env.NAME ?? default`.
    pub fn nullish<'a>(&'a self, name: &str, default: &'a str) -> &'a str {
        self.get(name).unwrap_or(default)
    }

    /// `Number(process.env.NAME || default)` — NaN when the value is not numeric.
    pub fn number_or(&self, name: &str, default: f64) -> f64 {
        match self.get(name).filter(|v| !v.is_empty()) {
            Some(v) => string_to_number(v),
            None => default,
        }
    }

    /// `Number(process.env.NAME)` (undefined → NaN).
    pub fn number(&self, name: &str) -> f64 {
        self.get(name).map_or(f64::NAN, string_to_number)
    }

    /// `process.env.NAME === '1'`.
    pub fn flag(&self, name: &str) -> bool {
        self.get(name) == Some("1")
    }

    /// `raw == null || String(raw).trim() === ''` is false.
    pub fn is_set_non_blank(&self, name: &str) -> bool {
        self.get(name)
            .is_some_and(|v| !crate::jscompat_local::js_trim(v).is_empty())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.vars.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}
