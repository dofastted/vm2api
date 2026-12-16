# `legacy/rust/gateway-legacy-converter` (Inert Archive — NOT Compiled)

> **Important**: This directory intentionally contains **no `Cargo.toml`** and is **not** a member of the workspace `[workspace].members`. All `.rs` files here are verbatim archival snapshots preserved for historical reference only.

## Archive Baseline

- **Baseline Commit**: `origin/dev` `e0c1f9774` (post-PR #4346 `14d9730663` `gateway-proto::convert`)
- **Retirement Branch**: `refactor/retire-legacy-protocol-converter`
- **Reason**: Wave-2 Anthropic-only DOM conversion, shadow dataplane, and legacy Anthropic direct-dispatch paths had zero live callers once all production inference traffic moved onto the unified IR pipeline (`gateway-proto::convert` + `FailoverRunner::execute_unified`).

## Archived File Mapping

| Archived File | Original Crate Path | Retired Scope |
| --- | --- | --- |
| `failover_wave2.rs` | `crates/gateway/gateway-upstream/src/failover.rs` | `AnthropicRequestContext`, `FailoverRunner::execute_anthropic`, `build_acquire_request*`, `dispatch_selected`, `advance_pre_commit_failure`, `run_committed_stream_pump`, CRAG prompt-spec/tool-ID DOM helpers, Wave-2 structs, and `advance_pre_commit_failure` test |
| `api_direct_wave2.rs` | `crates/gateway/gateway-upstream/src/api_direct.rs` | `ApiDirectRequest`, `dispatch_anthropic*`, Wave-2 Anthropic header/body DOM helpers (`messages_url`, `is_whitelisted_anthropic_caller_header*`, `filter_anthropic_response_headers_with_spec`, `build_anthropic_upstream_headers*`, `prepare_anthropic_body`), and Wave-2-only unit tests |
| `tests_upstream_wave2.rs` | `crates/gateway/gateway-upstream/src/lib.rs` | Retired Wave-2 test helpers (`sample_ctx`, `sample_inbound_stream`) and Wave-2 `body_prep` / `x-kin-spec-stripped` unit tests |
| `proxy_shadow_wave2.rs` | `crates/gateway/gateway-bin/src/proxy.rs` | `handle_anthropic_shadow`, `extract_api_key_token`, `flatten_headers_lowercase`, and `DataplaneMode::Shadow` e2e test |
| `body_prep_wave2.rs` *(upcoming)* | `crates/gateway/gateway-proto/src/body_prep.rs` | Legacy Wave-2 Anthropic DOM body preparation module |
| `headers_wave2.rs` *(upcoming)* | `crates/gateway/gateway-proto/src/headers.rs` | Legacy Wave-2 Anthropic header preparation module |
| `tests_proto_wave2.rs` *(upcoming)* | `crates/gateway/gateway-proto/src/` | Legacy Wave-2 `gateway-proto` tests |

## Active Unified SSOT Replacements

- **Inbound parsing, protocol facts & IR conversion**: `gateway-proto::convert` and `gateway-proto::wire::*`
- **Sanitization & redaction**: `gateway-sanitize` (and `SseRedactionRestorer` / `AttemptIdMap`)
- **Platform request builders & typed direct HTTP**: `gateway-platform` (`CcNativeBuilder`, `AnthropicApiDirectBuilder`, etc.)
- **Unified failover & execution runner**: `gateway-upstream::unified::FailoverRunner::execute_unified`
- **Typed direct HTTP dispatch**: `gateway-upstream::api_direct::ApiDirectClient::dispatch_typed_http` and `dispatch_typed_http_with_selected_key`
