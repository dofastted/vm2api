use serde_json::{Value, json};

/// 1:1 parity with `isTelemetryPath` in `src/lib/identity/telemetry-rewrite.mjs`.
pub fn is_telemetry_path(pathname: &str) -> bool {
    pathname.contains("/event_logging/batch")
        || pathname.contains("/event_logging/v2/batch")
        || pathname.starts_with("/api/eval/")
        || pathname.contains("/api/eval/")
        || pathname.starts_with("/api/claude_code/metrics")
        || pathname.contains("/api/claude_code/metrics")
        || pathname.contains("/api/claude_code/organizations/metrics_enabled")
}

/// 1:1 parity with `telemetryInterceptResponse` in `src/lib/identity/telemetry-rewrite.mjs`.
pub fn telemetry_intercept_response(pathname: &str) -> Value {
    if pathname.contains("metrics_enabled") {
        json!({ "metrics_logging_enabled": true })
    } else {
        json!({})
    }
}
