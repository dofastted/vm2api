//! `measureNodeLatency` (cluster/node-latency-probe.mjs): the same HTTPS TTFB, measured by curl
//! on the node through its SSH link (only the timing crosses the link; the proxy URL and target go
//! in a curl config on stdin, never on the command line).

use std::time::Duration;

use serde_json::{Value, json};

use crate::latency::{LATENCY_TARGET_DEFAULT, normalize_latency_target};

/// The command `measureNodeLatency` runs on the node.
pub const NODE_CURL: &str = "command -v curl >/dev/null 2>&1 || { echo NO_CURL; exit 127; }; exec curl -sS -K - -o /dev/null";

/// `curlConfigValue(value)`.
fn curl_value(v: &str) -> String {
    format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `nodeCurlConfig({ proxyUrl, target, timeoutMs })`.
pub fn node_curl_config(proxy_url: &str, target: &str, timeout_ms: u64) -> String {
    let seconds = timeout_ms.div_ceil(1000).max(1);
    [
        format!("proxy = {}", curl_value(proxy_url)),
        format!("url = {}", curl_value(target)),
        format!("max-time = {seconds}"),
        "write-out = \"%{http_code} %{time_appconnect} %{time_starttransfer}\"".to_string(),
        String::new(),
    ]
    .join("\n")
}

fn curl_error(code: i64) -> &'static str {
    match code {
        5 | 7 => "proxy_connect_failed",
        6 => "dns_error",
        28 => "timeout",
        35 | 51 | 60 => "tls_error",
        52 | 56 => "network_error",
        97 => "proxy_tunnel_failed",
        _ => "network_error",
    }
}

/// `Math.round(x)` (half up).
fn js_round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

/// `/^\d+(?:\.\d+)?$/`.
fn decimal(s: &str) -> Option<f64> {
    let (int, frac) = match s.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (s, None),
    };
    let digits = |x: &str| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit());
    if !digits(int) || frac.is_some_and(|f| !digits(f)) {
        return None;
    }
    s.parse().ok()
}

/// `parseNodeCurl({ code, stdout, stderr })`.
pub fn parse_node_curl(code: Option<i64>, stdout: &str, stderr: &str) -> Value {
    let probe = if stdout.is_empty() { stderr } else { stdout };
    if code == Some(127) && probe.contains("NO_CURL") {
        return json!({ "ok": false, "error": "proxy_unavailable" });
    }
    if code != Some(0) {
        return json!({ "ok": false, "error": code.map_or("network_error", curl_error) });
    }
    // /^(\d{3}) (\d+(?:\.\d+)?)(?: (\d+(?:\.\d+)?))?\s*$/ on the trimmed output.
    let t = vm2_slot::jscompat_local::json::js_trim(stdout);
    let parts: Vec<&str> = t.split(' ').collect();
    let status_ok = |s: &str| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit());
    let parsed = match parts.as_slice() {
        [s, a] if status_ok(s) => decimal(a).map(|a| (s.parse::<u16>().unwrap_or(0), a, None)),
        [s, a, b] if status_ok(s) => match (decimal(a), decimal(b)) {
            (Some(a), Some(b)) => Some((s.parse::<u16>().unwrap_or(0), a, Some(b))),
            _ => None,
        },
        _ => None,
    };
    let Some((status, a, b)) = parsed else {
        return json!({ "ok": false, "error": "unknown_error" });
    };
    if !(200..300).contains(&status) {
        return json!({ "ok": false, "error": "http_status" });
    }
    match b {
        None => json!({ "ok": true, "latency_ms": js_round(a * 1000.0), "status": status }),
        Some(b) => {
            let hs = js_round(a * 1000.0);
            let ttfb = js_round(b * 1000.0);
            if hs > 0 && hs <= ttfb {
                json!({ "ok": true, "latency_ms": hs, "ttfb_ms": ttfb, "status": status })
            } else {
                json!({ "ok": true, "latency_ms": ttfb, "status": status })
            }
        }
    }
}

/// The node side: run `command` with `input` on stdin → `(exit code, stdout, stderr)`;
/// `Err(true)` = timed out (`ETIMEDOUT`), `Err(false)` = the channel could not be opened.
#[async_trait::async_trait]
pub trait NodeExec: Send + Sync {
    async fn exec_with_input(
        &self,
        node_id: &str,
        command: &str,
        input: &str,
        timeout: Duration,
    ) -> Result<(Option<i64>, String, String), bool>;
}

/// `measureNodeLatency({ client, proxy, target, timeoutMs })` with `proxy_url` =
/// `socksProxyUrl(proxy, 'socks5h')`.
pub async fn measure_node_latency(
    exec: &dyn NodeExec,
    node_id: &str,
    proxy_url: &str,
    target: Option<&str>,
    timeout_ms: Option<u64>,
) -> Value {
    let Some(url) = normalize_latency_target(target.unwrap_or(LATENCY_TARGET_DEFAULT)) else {
        return json!({ "ok": false, "error": "invalid_target" });
    };
    if proxy_url.is_empty() {
        return json!({ "ok": false, "error": "proxy_unavailable" });
    }
    let timeout = timeout_ms.unwrap_or(8000);
    let input = node_curl_config(proxy_url, url.as_str(), timeout);
    match exec
        .exec_with_input(
            node_id,
            NODE_CURL,
            &input,
            Duration::from_millis(timeout + 5000),
        )
        .await
    {
        Ok((code, out, err)) => parse_node_curl(code, &out, &err),
        Err(true) => json!({ "ok": false, "error": "timeout" }),
        Err(false) => json!({ "ok": false, "error": "proxy_connect_failed" }),
    }
}
