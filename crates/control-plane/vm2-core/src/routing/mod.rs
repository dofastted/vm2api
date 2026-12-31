pub mod capacity;
pub mod normalize;
mod regex_check;
pub mod tz;
pub mod vendors;

use crate::jscompat_local::json::{num, parse, stringify_pretty};
use serde_json::{Value, json};
use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};

pub use normalize::normalize_routing;
pub use regex_check::{assert_safe_tool_description_regex, compile_js_regexp};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodexMedia {
    pub video: bool,
    pub sound: bool,
    pub live: bool,
}

impl CodexMedia {
    pub const KEYS: [&str; 3] = ["video", "sound", "live"];

    pub fn of(codex: &Value) -> Self {
        let media = &codex["media"];
        let on = |key: &str, default| media[key].as_bool().unwrap_or(default);
        Self {
            video: on("video", true),
            sound: on("sound", false),
            live: on("live", true),
        }
    }

    pub fn to_json(self) -> Value {
        json!({ "video": self.video, "sound": self.sound, "live": self.live })
    }
}

/// `usage_logs.price_source` for Codex media rows; token-based repricing skips these.
pub const MEDIA_PRICE_SOURCE: &str = "media_per_call";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CodexMediaPrices {
    pub video_view: f64,
    pub live_call: f64,
    pub sound_generate: f64,
    pub sound_extend: f64,
}

impl CodexMediaPrices {
    pub const KEYS: [&str; 4] = ["video_view", "live_call", "sound_generate", "sound_extend"];

    pub fn parse_price(value: &Value) -> Option<f64> {
        value.as_f64().filter(|p| p.is_finite() && *p >= 0.0)
    }

    pub fn of(codex: &Value) -> Self {
        let prices = &codex["media_prices"];
        let price = |key: &str| Self::parse_price(&prices[key]).unwrap_or(0.0);
        Self {
            video_view: price("video_view"),
            live_call: price("live_call"),
            sound_generate: price("sound_generate"),
            sound_extend: price("sound_extend"),
        }
    }

    pub fn to_json(self) -> Value {
        json!({
            "video_view": num(self.video_view),
            "live_call": num(self.live_call),
            "sound_generate": num(self.sound_generate),
            "sound_extend": num(self.sound_extend),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutingError {
    NotFound(PathBuf),
    Unreadable(PathBuf, String),
    Invalid(PathBuf, String),
}

impl fmt::Display for RoutingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(p) => write!(f, "Routing config '{}' not found", p.display()),
            Self::Unreadable(p, e) => write!(f, "Routing config '{}' unreadable: {e}", p.display()),
            Self::Invalid(p, e) => {
                write!(f, "Routing config '{}' has invalid JSON: {e}", p.display())
            }
        }
    }
}

impl std::error::Error for RoutingError {}

pub fn normalize_routing_text(text: &str) -> Result<Value, String> {
    let mut doc = parse(text).map_err(|e| e.message)?;
    normalize_routing(&mut doc)?;
    Ok(doc)
}

pub fn load_routing_config(path: &Path) -> Result<Value, RoutingError> {
    let raw = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(RoutingError::NotFound(path.to_owned()));
        }
        Err(e) => return Err(RoutingError::Unreadable(path.to_owned(), e.to_string())),
    };
    let text = String::from_utf8_lossy(&raw);
    normalize_routing_text(&text).map_err(|e| RoutingError::Invalid(path.to_owned(), e))
}

pub fn serialize_routing(doc: &Value) -> String {
    stringify_pretty(doc)
}

pub fn persist_routing(path: &Path, doc: &Value) -> std::io::Result<bool> {
    let data = serialize_routing(doc);
    if let Ok(existing) = std::fs::read(path) {
        if existing == data.as_bytes() {
            return Ok(false);
        }
    }
    atomic_write(path, data.as_bytes(), 0o600)?;
    Ok(true)
}

pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let base = path
        .file_name()
        .map(|b| b.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{base}.{}.{:08x}.tmp",
        std::process::id(),
        rand_u32()
    ));
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    Ok(())
}

fn rand_u32() -> u32 {
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    h.finish() as u32
}
