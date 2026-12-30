//! Codex batch onboarding: the read-only account preview, the duplicate-account rule and the
//! node's remaining room. Slots and credentials still go through the single-slot routes.

use super::CpRoutesState;
use super::codex_cred_runtime::{
    GatewaySlotCredRuntime, ParsedCodexTokens, collect_import_candidates, decode_openai_jwt_full,
    parse_codex_credential_input,
};
use super::vm_codex::{has_codex_credential, read_codex_accounts};
use crate::codex_supervisor::{
    CodexKernelMode, DEFAULT_SHARED_MAX_ACCOUNTS, local_codex_vm_records,
};
use serde_json::{Value, json};
use vm2_panel::handlers::slots::credw::port::CodexCredError;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slotjobs::host_memory::{PressureConfig, read_local_meminfo};

pub(super) const CODEX_BATCH_MAX: usize = 200;

/// What tells two Codex credentials apart. Never serialized: it carries tokens.
#[derive(Default)]
struct Identity {
    email: Option<String>,
    account_id: Option<String>,
    access_token: String,
    refresh_token: String,
}

impl Identity {
    fn of(tokens: &ParsedCodexTokens) -> Self {
        let id = decode_openai_jwt_full(&tokens.id_token);
        let access = decode_openai_jwt_full(&tokens.access_token);
        Self {
            email: tokens.email.clone().or(id.email).or(access.email),
            account_id: tokens
                .account_id
                .clone()
                .or(id.chatgpt_account_id)
                .or(access.chatgpt_account_id),
            access_token: tokens.access_token.clone(),
            refresh_token: tokens.refresh_token.clone(),
        }
    }

    /// Members of one team workspace share the account id, so two different emails are two
    /// accounts; without an account id on both sides the email decides.
    fn same_account(&self, other: &Self) -> bool {
        let same_token = |a: &str, b: &str| !a.is_empty() && a == b;
        if same_token(&self.refresh_token, &other.refresh_token)
            || same_token(&self.access_token, &other.access_token)
        {
            return true;
        }
        let emails_match = self
            .email
            .as_ref()
            .zip(other.email.as_ref())
            .map(|(a, b)| a.eq_ignore_ascii_case(b));
        match (&self.account_id, &other.account_id) {
            (Some(a), Some(b)) => a == b && emails_match != Some(false),
            _ => emails_match == Some(true),
        }
    }
}

struct KnownAccount {
    vm_id: String,
    name: String,
    identity: Identity,
}

impl KnownAccount {
    fn public(&self) -> Value {
        json!({ "id": self.vm_id, "name": self.name })
    }

    fn message(&self) -> String {
        if self.name == self.vm_id {
            format!("账号已在槽位 {}", self.vm_id)
        } else {
            format!("账号已在槽位 {}（{}）", self.name, self.vm_id)
        }
    }
}

fn text_at(v: &Value, pointer: &str) -> Option<String> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// An account exported for another provider (`accounts[].platform`), which the single-slot parser
/// would accept because it only looks for token fields.
fn foreign_platform(candidate: &Value) -> bool {
    ["/platform", "/provider"].iter().any(|p| {
        text_at(candidate, p).is_some_and(|s| {
            !matches!(
                s.to_ascii_lowercase().as_str(),
                "openai" | "codex" | "chatgpt"
            )
        })
    })
}

/// Parse one JSON document or a whitespace/newline-separated stream of JSON documents (NDJSON).
fn parse_preview_documents(text: &str) -> Option<Vec<(String, Value)>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(doc) = serde_json::from_str::<Value>(trimmed) {
        return Some(vec![(String::new(), doc)]);
    }
    let mut docs = Vec::new();
    for parsed in serde_json::Deserializer::from_str(trimmed).into_iter::<Value>() {
        match parsed {
            Ok(val) => docs.push(val),
            Err(_) => return None,
        }
    }
    if docs.len() < 2 {
        return None;
    }
    Some(
        docs.into_iter()
            .enumerate()
            .map(|(i, d)| (format!("/__ndjson/{i}"), d))
            .collect(),
    )
}

fn preview_tokens(candidate: &Value, now_ms: i64) -> Result<ParsedCodexTokens, CodexCredError> {
    if foreign_platform(candidate) {
        return Err(CodexCredError::new(
            400,
            "not_codex_account",
            "不是 Codex 账号",
        ));
    }
    let tokens = parse_codex_credential_input(candidate, "json")?;
    let expires_at = decode_openai_jwt_full(&tokens.access_token)
        .expires_at_ms
        .or(tokens.expires_at);
    if tokens.refresh_token.is_empty() && expires_at.is_some_and(|at| at <= now_ms) {
        return Err(CodexCredError::new(
            400,
            "token_expired",
            "access_token 已过期，且没有 refresh_token",
        ));
    }
    Ok(tokens)
}

impl GatewaySlotCredRuntime {
    /// Codex slots (every node) that hold a credential, except `exclude`.
    fn known_accounts(&self, exclude: &str) -> Vec<KnownAccount> {
        let dir = self.project_root.join("vms");
        vm2_slot::vm_file::scan_vm_records(&dir.to_string_lossy())
            .0
            .into_iter()
            .filter(|(id, _)| id != exclude)
            .filter_map(|(id, record)| {
                let js = JsValue::Object(record);
                if !vm2_slot::kind::is_codex_vm(&js) {
                    return None;
                }
                let vm = to_serde(&js);
                if !has_codex_credential(&self.project_root, &vm) {
                    return None;
                }
                let stored = read_codex_accounts(&self.project_root, &id)
                    .into_iter()
                    .next()
                    .unwrap_or(Value::Null);
                let token = |k: &str| text_at(&stored, k).unwrap_or_default();
                Some(KnownAccount {
                    name: text_at(&vm, "/name").unwrap_or_else(|| id.clone()),
                    identity: Identity {
                        email: text_at(&vm, "/codex/email").or_else(|| text_at(&stored, "/email")),
                        account_id: text_at(&vm, "/codex/chatgpt_account_id")
                            .or_else(|| text_at(&stored, "/chatgpt_account_id")),
                        access_token: token("/access_token"),
                        refresh_token: token("/refresh_token"),
                    },
                    vm_id: id,
                })
            })
            .collect()
    }

    /// `skip_existing`: refuse a credential whose account another slot already holds.
    pub(super) fn refuse_existing_account(
        &self,
        vm_id: &str,
        tokens: &ParsedCodexTokens,
    ) -> Result<(), CodexCredError> {
        let identity = Identity::of(tokens);
        match self
            .known_accounts(vm_id)
            .iter()
            .find(|k| k.identity.same_account(&identity))
        {
            Some(k) => Err(CodexCredError::new(409, "account_exists", k.message())
                .with_data(json!({ "existing": k.public() }))),
            None => Ok(()),
        }
    }

    /// List the accounts in `files: [{ name, text }]` without exchanging or storing anything.
    /// Each item points back into its file (`source`, JSON pointer); tokens are never returned.
    pub(super) fn preview_accounts(&self, body: &Value) -> Result<Value, CodexCredError> {
        let files = body
            .get("files")
            .and_then(Value::as_array)
            .filter(|f| !f.is_empty())
            .ok_or_else(|| CodexCredError::new(400, "files_required", "请选择账号文件"))?;
        let known = self.known_accounts("");
        let now_ms = CpRoutesState::now_ms();
        let mut items: Vec<Value> = Vec::new();
        let mut seen: Vec<Identity> = Vec::new();
        for (source, file) in files.iter().enumerate() {
            let text = file.get("text").and_then(Value::as_str).unwrap_or("");
            let mut invalid = |pointer: &str, code: &str, message: &str| {
                items.push(json!({
                    "source": source, "pointer": pointer,
                    "status": "invalid", "code": code, "message": message,
                }));
            };
            let Some(docs) = parse_preview_documents(text) else {
                invalid("", "invalid_json", "不是合法 JSON");
                continue;
            };
            let mut candidates = Vec::new();
            for (prefix, doc) in &docs {
                collect_import_candidates(doc, prefix, &mut candidates, 0);
            }
            if candidates.is_empty() {
                invalid("", "no_account", "没有识别到 Codex 账号");
                continue;
            }
            for (pointer, candidate) in candidates {
                if items.len() >= CODEX_BATCH_MAX {
                    return Err(CodexCredError::new(
                        400,
                        "too_many_accounts",
                        format!("单次最多 {CODEX_BATCH_MAX} 个账号，请分批导入"),
                    ));
                }
                let tokens = match preview_tokens(candidate, now_ms) {
                    Ok(t) => t,
                    Err(e) => {
                        items.push(json!({
                            "source": source, "pointer": pointer,
                            "status": "invalid", "code": e.code, "message": e.message,
                        }));
                        continue;
                    }
                };
                let identity = Identity::of(&tokens);
                let mut item = json!({
                    "source": source, "pointer": pointer, "status": "ready",
                    "email": identity.email,
                });
                if let Some(k) = known.iter().find(|k| k.identity.same_account(&identity)) {
                    item["status"] = json!("exists");
                    item["message"] = json!(k.message());
                    item["existing"] = k.public();
                } else if seen.iter().any(|s| s.same_account(&identity)) {
                    item["status"] = json!("duplicate");
                    item["message"] = json!("与本批前面的账号重复");
                }
                seen.push(identity);
                items.push(item);
            }
        }
        Ok(json!({ "items": items }))
    }

    /// Room for new local Codex slots, given the free seats of the chosen exits.
    pub(crate) fn batch_capacity(&self, exit_seats: usize) -> Value {
        let mut limits = vec![(exit_seats, format!("出口空位剩 {exit_seats} 个"))];
        if self.codex_supervisor.mode() == CodexKernelMode::Shared {
            let used = local_codex_vm_records(&self.project_root, true).len();
            let free = DEFAULT_SHARED_MAX_ACCOUNTS.saturating_sub(used);
            limits.push((free, format!("Codex 内核还能接 {free} 个账号")));
        }
        let routing = self.routing.current();
        if let Some(message) = read_local_meminfo().and_then(|(total, available)| {
            let pressure = PressureConfig::normalize(
                routing.get("host_memory_pressure").map(from_serde).as_ref(),
            );
            memory_shortage(total, available, pressure.critical_available_ratio)
        }) {
            limits.push((0, message));
        }
        let (available, message) = limits
            .into_iter()
            .min_by_key(|(free, _)| *free)
            .unwrap_or_default();
        json!({ "max": CODEX_BATCH_MAX, "available": available, "message": message })
    }
}

fn memory_shortage(total: f64, available: f64, critical_ratio: f64) -> Option<String> {
    (available / total < critical_ratio)
        .then(|| format!("节点内存只剩 {:.0}%", available / total * 100.0))
}

#[cfg(test)]
mod tests {
    use super::memory_shortage;

    #[test]
    fn memory_shortage_reports_only_below_the_critical_ratio() {
        assert_eq!(memory_shortage(100.0, 10.0, 0.1), None);
        assert_eq!(
            memory_shortage(100.0, 6.0, 0.1).as_deref(),
            Some("节点内存只剩 6%")
        );
    }
}
