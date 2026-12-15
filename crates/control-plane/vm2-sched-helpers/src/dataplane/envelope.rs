//! rust-kernel-client.mjs:1043 `supportsGatewayPolicy` + :1047 `gatewayPolicyReady` on a kernel
//! `/internal/health` body, lifted out of vm2-dataplane `kernel::envelope` (with the health half of
//! `transform::crag_print::cragV2KernelActive`) over plain `serde_json::Value`.

use serde_json::Value;
use vm2_core::jscompat_local::string::js_trim;
use vm2_core::jscompat_local::value::{to_js_string, truthy};

/// `String(v ?? '')`.
fn str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(x) => to_js_string(Some(x)),
    }
}

/// `String(v || '')`.
fn str_or_empty_falsy(v: Option<&Value>) -> String {
    if truthy(v) {
        to_js_string(v)
    } else {
        String::new()
    }
}

fn lower(s: &str) -> String {
    if s.is_ascii() {
        s.to_ascii_lowercase()
    } else {
        s.to_lowercase()
    }
}

fn normalize_kernel_dataplane(v: Option<&Value>) -> &'static str {
    let raw = lower(js_trim(&str_or_empty(v))).replace('_', "-");
    match raw.as_str() {
        "wrap" | "cli-node" | "native-messages" | "nativemessages" => "wrap",
        "cc" | "cc-node" => "cc",
        "crag" | "official-cli" | "official-cc" | "claude-code" => "crag",
        _ => "",
    }
}

fn normalize_crag_kernel_version(v: Option<&Value>) -> Option<&'static str> {
    let raw = lower(js_trim(&str_or_empty(v))).replace('_', "-");
    match raw.as_str() {
        "" | "inherit" | "global" | "default" | "auto" => Some(""),
        "legacy" | "crag-legacy" | "elf" | "v2" | "crag-v2" => Some("v2"),
        _ => None,
    }
}

/// `namedKernel(health)`: `crag-v2`, `cli-node` or `''` (nothing declared).
fn named_kernel(source: Option<&Value>) -> &'static str {
    let Some(s) = source.filter(|s| matches!(s, Value::Object(_) | Value::Array(_))) else {
        return "";
    };
    let variant = lower(js_trim(&str_or_empty_falsy(s.get("runtime_variant"))));
    if variant == "crag-v2" {
        return "crag-v2";
    }
    if !variant.is_empty() {
        return "cli-node";
    }
    let plane = normalize_kernel_dataplane(s.get("dataplane"));
    if plane.is_empty() {
        return "";
    }
    let kv = s
        .get("kernel_version")
        .filter(|v| !v.is_null())
        .or_else(|| s.get("crag_kernel_version"));
    let version = normalize_crag_kernel_version(kv);
    if plane == "crag" && version == Some("v2") {
        "crag-v2"
    } else {
        "cli-node"
    }
}

fn is_true(v: Option<&Value>) -> bool {
    v == Some(&Value::Bool(true))
}

/// rust-kernel-client.mjs:1043 `supportsGatewayPolicy(health)`: `gateway_policy_v1 === true` and the
/// live kernel is CRAG v2 (`cragV2KernelActive({ health })`).
pub fn supports_gateway_policy(health: Option<&Value>) -> bool {
    let Some(h) = health.filter(|h| h.is_object()) else {
        return false;
    };
    is_true(h.get("gateway_policy_v1")) && named_kernel(Some(h)) == "crag-v2"
}

/// rust-kernel-client.mjs:1043 `supportsGatewayPolicy` + :1047 `gatewayPolicyReady`.
pub fn gateway_policy_ready(health: Option<&Value>) -> bool {
    let Some(h) = health.filter(|h| h.is_object()) else {
        return false;
    };
    supports_gateway_policy(health)
        && is_true(h.get("ok"))
        && h.get("status")
            .is_none_or(|s| s.is_null() || s.as_f64() == Some(200.0))
        && h.get("healthy") != Some(&Value::Bool(false))
        && h.get("ready") != Some(&Value::Bool(false))
        && !is_true(h.get("recovering"))
}
