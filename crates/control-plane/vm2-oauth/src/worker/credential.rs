//! The gateway's import writer creates a new document. Rotation must instead patch the
//! document read under flock, retaining fields understood only by older or newer clients.

use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde_json::{Value, json};

use crate::{credfile, js, mode};

pub(super) struct Credential {
    document: Value,
    pub kind: &'static str,
    pub scheme: &'static str,
    pub access: String,
    pub refresh: String,
    pub expires: i64,
    pub generation: i64,
    pub scopes: Vec<String>,
}

fn text<'a>(value: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|key| value[*key].as_str())
        .unwrap_or_default()
        .trim()
}

fn number(value: &Value) -> i64 {
    value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .or_else(|| value.as_f64().map(|n| n as i64))
        .unwrap_or_default()
}

fn generation(value: &Value) -> i64 {
    ["kinGeneration", "kin_generation", "_token_version"]
        .iter()
        .map(|key| number(&value[*key]))
        .find(|n| *n != 0)
        .unwrap_or_default()
}

impl Credential {
    pub fn load(path: &Path) -> Option<Self> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .ok()?;
        let doc: Value = serde_json::from_reader(file).ok()?;
        doc.as_object()?;
        let oauth = doc
            .get("claudeAiOauth")
            .filter(|v| v.is_object())
            .unwrap_or(&doc);
        let raw = text(&doc, &["type"]);
        let mut kind = mode::normalize_credential_mode(raw);
        let mut access = text(oauth, &["accessToken", "access_token"]);
        let mut scheme = text(&doc, &["authScheme", "auth_scheme"]);
        let api = &doc["anthropicApiKey"];
        let key = text(api, &["apiKey", "api_key"]);
        if (raw.is_empty() || kind == mode::CREDENTIAL_APIKEY) && !key.is_empty() {
            kind = mode::CREDENTIAL_APIKEY;
            access = key;
            if scheme.is_empty() {
                scheme = text(api, &["authScheme", "auth_scheme"]);
            }
        } else if kind == mode::CREDENTIAL_OAUTH {
            kind = mode::normalize_credential_mode(text(oauth, &["type"]));
        }
        if scheme.is_empty() {
            scheme = text(oauth, &["authScheme", "auth_scheme"]);
        }
        let scheme = match mode::normalize_auth_scheme(scheme) {
            s @ (mode::AUTH_SCHEME_BEARER | mode::AUTH_SCHEME_X_API_KEY) => s,
            _ => mode::default_auth_scheme(kind),
        };
        let mut expires = number(oauth.get("expiresAt").unwrap_or(&oauth["expires_at"]));
        if (1..10_000_000_000).contains(&expires) {
            expires *= 1000;
        }
        let scopes = match oauth.get("scopes").unwrap_or(&oauth["scope"]) {
            Value::String(s) => s.split_whitespace().map(str::to_owned).collect(),
            Value::Array(a) => a
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        };
        let nested = generation(oauth);
        Some(Self {
            kind,
            scheme,
            access: access.into(),
            refresh: text(oauth, &["refreshToken", "refresh_token"]).into(),
            generation: if nested == 0 {
                generation(&doc)
            } else {
                nested
            },
            expires,
            scopes,
            document: doc,
        })
    }

    pub fn due(&self, skew_ms: i64) -> bool {
        if self.kind == mode::CREDENTIAL_APIKEY {
            return false;
        }
        if self.access.is_empty() {
            return true;
        }
        if self.expires <= 0 {
            return !(self.kind == mode::CREDENTIAL_OFFICIAL_SETUP_TOKEN
                || (self.kind == mode::CREDENTIAL_SETUP_TOKEN && self.refresh.is_empty()));
        }
        self.expires <= js::now_ms().saturating_add(skew_ms)
    }

    pub fn summary(&self, refreshed: bool) -> Value {
        super::success(json!({"refreshed":refreshed,"expires_at":self.expires,
            "has_access":!self.access.is_empty(), "has_refresh":!self.refresh.is_empty()}))
    }

    pub fn save(&mut self, path: &Path) -> std::io::Result<()> {
        let doc = &mut self.document;
        let current = generation(doc).max(self.generation);
        self.generation = current
            .checked_add(1)
            .ok_or(std::io::ErrorKind::InvalidData)?
            .max(js::now_ms());
        credfile::strip_slot_credential_email(doc);
        doc["type"] = json!(self.kind);
        doc["authScheme"] = json!(self.scheme);
        doc["kinGeneration"] = json!(self.generation);
        let root = doc.as_object_mut().ok_or(std::io::ErrorKind::InvalidData)?;
        root.shift_remove("anthropicApiKey");
        let oauth = if let Some(Value::Object(oauth)) = root.get_mut("claudeAiOauth") {
            oauth
        } else {
            // Older exports can store the grant at the root. Move the known fields into
            // the canonical object so rollback cannot pick up a spent root token.
            let mut oauth = serde_json::Map::new();
            for key in [
                "accessToken",
                "access_token",
                "refreshToken",
                "refresh_token",
                "expiresAt",
                "expires_at",
                "scope",
                "scopes",
                "orgUuid",
                "org_uuid",
                "organization_uuid",
                "accountUuid",
                "account_uuid",
            ] {
                if let Some(v) = root.shift_remove(key) {
                    oauth.insert(key.into(), v);
                }
            }
            root.insert("claudeAiOauth".into(), Value::Object(oauth));
            root.get_mut("claudeAiOauth")
                .and_then(Value::as_object_mut)
                .ok_or(std::io::ErrorKind::InvalidData)?
        };
        for key in ["access_token", "refresh_token", "expires_at", "type"] {
            oauth.shift_remove(key);
        }
        oauth.insert("accessToken".into(), json!(self.access));
        oauth.insert("expiresAt".into(), json!(self.expires));
        oauth.insert("kinGeneration".into(), json!(self.generation));
        if mode::is_any_setup_token_mode(self.kind) {
            oauth.insert("type".into(), json!(self.kind));
        }
        if self.kind == mode::CREDENTIAL_OFFICIAL_SETUP_TOKEN {
            self.refresh.clear();
        }
        if self.refresh.is_empty() {
            oauth.shift_remove("refreshToken");
        } else {
            oauth.insert("refreshToken".into(), json!(self.refresh));
        }
        if !self.scopes.is_empty() {
            oauth.shift_remove("scope");
            oauth.insert("scopes".into(), json!(self.scopes));
        }
        for (alias, key) in [
            ("account_uuid", "accountUuid"),
            ("org_uuid", "orgUuid"),
            ("organization_uuid", "orgUuid"),
        ] {
            if let Some(value) = oauth.shift_remove(alias) {
                oauth.entry(key).or_insert(value);
            }
        }
        let mut data = serde_json::to_vec_pretty(doc)?;
        data.push(b'\n');
        credfile::write_refresh_file(path, &data)
    }
}
