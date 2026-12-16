# `legacy/rust/gateway-legacy-converter` (Inert Archive — NOT Compiled)

> **Important**: This directory intentionally contains **no `Cargo.toml`** and is **not** a member of the workspace `[workspace].members`. All `.rs` files here are verbatim archival snapshots preserved for historical reference only.

## Archive Baseline

- **Baseline Commit**: `origin/dev` `e0c1f9774` (post-PR #4346 `14d9730663` `gateway-proto::convert`)
- **Retirement Branch**: `refactor/retire-legacy-protocol-converter`
- **Reason**: Wave-2 Anthropic-only DOM conversion, shadow dataplane, and legacy Anthropic direct-dispatch paths had zero live callers once all production inference traffic moved onto the unified IR pipeline (`gateway-proto::convert` + `FailoverRunner::execute_unified`).

## Archived File Mapping

| Archived File | Lines | Original Crate Path | Retired Scope |
| --- | ---: | --- | --- |
| `failover_wave2.rs` | 4,196 | `crates/gateway/gateway-upstream/src/failover.rs` | `AnthropicRequestContext`, `FailoverRunner::execute_anthropic`, `build_acquire_request*`, `dispatch_selected`, `advance_pre_commit_failure`, `run_committed_stream_pump`, CRAG prompt-spec/tool-ID DOM helpers, Wave-2 structs, and `advance_pre_commit_failure` test |
| `api_direct_wave2.rs` | 456 | `crates/gateway/gateway-upstream/src/api_direct.rs` | `ApiDirectRequest`, `dispatch_anthropic*`, Wave-2 Anthropic header/body DOM helpers (`messages_url`, `is_whitelisted_anthropic_caller_header*`, `filter_anthropic_response_headers_with_spec`, `build_anthropic_upstream_headers*`, `prepare_anthropic_body`), and Wave-2-only unit tests |
| `tests_upstream_wave2.rs` | 953 | `crates/gateway/gateway-upstream/src/lib.rs` | Retired Wave-2 test helpers (`sample_ctx`, `sample_inbound_stream`) and Wave-2 `body_prep` / `x-kin-spec-stripped` unit tests |
| `proxy_shadow_wave2.rs` | 251 | `crates/gateway/gateway-bin/src/proxy.rs` | `handle_anthropic_shadow`, `extract_api_key_token`, `flatten_headers_lowercase`, and `DataplaneMode::Shadow` e2e test |
| `body_prep_wave2.rs` | 2,732 | `crates/gateway/gateway-proto/src/body_prep.rs` | All 28 Wave-2 JSON-DOM `prepare_anthropic_body` `pub` items (`MessagesBreakpointMode`, `CacheBreakpointConfig`, `materialize_automatic_cache_in_place`, `repair_cache_breakpoints_in_place`, `apply_cache_breakpoints_in_place`, `eager_tool_streaming_enabled`, `apply_eager_tool_streaming_in_place`, `TopLevelGovernanceReport`, `ToolBetaStripReport`, `assert_no_unrepresentable_fields`, `enforce_top_level_fields_in_place`, `sanitize_tools_with_spec_in_place`, `strip_tool_fields_for_rejected_betas`, `strip_conditional_fields_for_rejected_betas`, `rewrite_tool_names_mcp*_in_place`, `purify_session_payload_for_slot_in_place`, `thinking_signature_key`, `CragForeignThinkingMode`, `ThinkingFilterStats`, `filter_foreign_thinking_in_place`, `align_sampling_with_thinking_in_place`, `wrap_system_reminder_text`, `FixedOfficialDedupResult`, `dedup_and_relocate_system_for_fixed_official_in_place`, `AnthropicBodyPrepOptions`, `PreparedAnthropicBody`, `prepare_anthropic_body`) and their private helpers; the 24 active shared helpers remain in `crates/gateway/gateway-proto/src/body_prep.rs` (4,248 → 1,509 lines) |
| `headers_wave2.rs` | 46 | `crates/gateway/gateway-proto/src/headers.rs` | `format_spec_stripped_header`, `MAX_SPEC_STRIPPED_HEADER_LEN`, and `is_safe_spec_stripped_token` (381 → 343 lines) |
| `tests_proto_wave2.rs` | 1,069 | `crates/gateway/gateway-proto/src/tests.rs` | 4 whole Wave-2 tests plus retired Wave-2 DOM assertions split from 9 mixed tests; 41 verbatim tests, 9 split active tests, and 1 direct `body_cache_ttl`/`resolve_cache_ttl` unit test remain in `crates/gateway/gateway-proto/src/tests.rs` (5,501 → 4,632 lines) |

## Active Unified SSOT Replacements

- **Inbound parsing, protocol facts & IR conversion**: `gateway-proto::convert` and `gateway-proto::wire::*`
- **Shared protocol helpers (retained in `gateway-proto::body_prep`)**: `CacheTtl`, `ConversationCacheTtlPin`, `body_cache_ttl`, `resolve_cache_ttl`, `is_anthropic_server_tool_with_spec`, `min_cacheable_tokens`, `is_valid_anthropic_tool_name`, `parse_three_segment_mcp_name_unbounded`, `parse_valid_three_segment_mcp_name`, `is_third_party_harness_mcp_server`, `sanitize_mcp_ext_tool_name`, `wire_tool_name*`, `restore_tool_names_in_{response,event}`, `scrub_internal_leaks*`, `strip_billing_lines_from_text`, `is_wrapped_system_reminder`, `is_standalone_total_tokens_reminder`, `is_official_cc_boilerplate_system_block`, `is_near_official_cc_section`, `strip_near_cc_prompts_and_identities`, and `rectify_anthropic_tool_references`
- **Sanitization & redaction**: `gateway-sanitize` (and `SseRedactionRestorer` / `AttemptIdMap`)
- **Platform request builders & typed direct HTTP**: `gateway-platform` (`CcNativeBuilder`, `AnthropicApiDirectBuilder`, etc.)
- **Unified failover & execution runner**: `gateway-upstream::unified::FailoverRunner::execute_unified`
- **Typed direct HTTP dispatch**: `gateway-upstream::api_direct::ApiDirectClient::dispatch_typed_http` and `dispatch_typed_http_with_selected_key`
