mod billing_crag_and_audit;
mod caller_paths_4806;
mod failover_and_routing;
mod gemini_policy_and_tools;
mod session_identity_and_codex;
mod streaming_and_tail;
mod support;
mod thinking_signature_repair;

#[test]
fn draft_has_video_detects_video_from_every_inbound_wire_shape() {
    gemini_policy_and_tools::draft_has_video_detects_video_from_every_inbound_wire_shape();
}

#[tokio::test]
async fn responses_hosted_tools_commit_on_progress_before_any_flat_output() {
    streaming_and_tail::responses_hosted_tools_commit_on_progress_before_any_flat_output().await;
}

#[test]
fn non_stream_collection_does_not_extend_for_transport_metadata() {
    streaming_and_tail::non_stream_collection_does_not_extend_for_transport_metadata();
}

#[test]
fn non_stream_collection_ignores_ping_and_malformed_starts() {
    streaming_and_tail::non_stream_collection_ignores_ping_and_malformed_starts();
}

#[test]
fn keepalive_pre_commit_deadline_covers_the_whole_gemini_first_byte_budget() {
    streaming_and_tail::keepalive_pre_commit_deadline_covers_the_whole_gemini_first_byte_budget();
}

#[test]
fn keepalive_pre_commit_deadline_covers_openai_first_byte_budget_and_ingress() {
    streaming_and_tail::keepalive_pre_commit_deadline_covers_openai_first_byte_budget_and_ingress();
}

#[test]
fn responses_encoders_use_codex_keepalive_event_only_for_codex_user_agents() {
    streaming_and_tail::responses_encoders_use_codex_keepalive_event_only_for_codex_user_agents();
}

#[test]
fn committed_stream_log_distinguishes_timeouts_from_other_truncation() {
    streaming_and_tail::committed_stream_log_distinguishes_timeouts_from_other_truncation();
}

#[tokio::test]
async fn streaming_encode_entry_emits_text_tail_before_tool_use_block() {
    streaming_and_tail::streaming_encode_entry_emits_text_tail_before_tool_use_block().await;
}

#[test]
fn aggregate_collect_entry_keeps_text_tail_inside_its_own_block() {
    streaming_and_tail::aggregate_collect_entry_keeps_text_tail_inside_its_own_block();
}

#[tokio::test]
async fn stream_tail_reports_disconnect_during_eof_event_delivery() {
    streaming_and_tail::stream_tail_reports_disconnect_during_eof_event_delivery().await;
}

#[tokio::test]
async fn stream_tail_reports_disconnect_during_restoration_flush() {
    streaming_and_tail::stream_tail_reports_disconnect_during_restoration_flush().await;
}

#[tokio::test]
async fn stream_tail_reports_disconnect_during_terminal_frame_delivery() {
    streaming_and_tail::stream_tail_reports_disconnect_during_terminal_frame_delivery().await;
}

#[tokio::test]
async fn stream_tail_delivers_completed_response_before_success() {
    streaming_and_tail::stream_tail_delivers_completed_response_before_success().await;
}

#[tokio::test]
async fn stream_tail_preserves_refusal_for_risk_recording() {
    streaming_and_tail::stream_tail_preserves_refusal_for_risk_recording().await;
}

#[tokio::test]
async fn stream_tail_omits_terminal_frame_after_truncation_or_error() {
    streaming_and_tail::stream_tail_omits_terminal_frame_after_truncation_or_error().await;
}

#[test]
fn prompt_lock_config1_config2_forbids_passthrough_and_honors_per_vm_override_and_pool_modes() {
    streaming_and_tail::prompt_lock_config1_config2_forbids_passthrough_and_honors_per_vm_override_and_pool_modes();
}

#[tokio::test]
async fn unified_subagent_parent_session_nonstreaming_compaction_advisor_and_raw_sse_iterations() {
    streaming_and_tail::unified_subagent_parent_session_nonstreaming_compaction_advisor_and_raw_sse_iterations().await;
}

#[test]
fn populate_acp_extra_fields_and_gemini_zero_inject_builder_parity() {
    gemini_policy_and_tools::populate_acp_extra_fields_and_gemini_zero_inject_builder_parity();
}

#[test]
fn auto_negotiated_acp_custom_agent_drives_zero_profile_with_precedence_and_forgery_guard() {
    gemini_policy_and_tools::auto_negotiated_acp_custom_agent_drives_zero_profile_with_precedence_and_forgery_guard();
}

#[test]
fn collect_model_gated_nodes_checks_denied_states_and_allowlist() {
    failover_and_routing::collect_model_gated_nodes_checks_denied_states_and_allowlist();
}

#[test]
fn gemini_quota_and_model_group_resolution() {
    gemini_policy_and_tools::gemini_quota_and_model_group_resolution();
}

#[test]
fn anthropic_large_cold_estimation() {
    failover_and_routing::anthropic_large_cold_estimation();
}

#[tokio::test]
async fn usage_log_row_parity_across_crag_uds_codex_uds_and_craggemini() {
    billing_crag_and_audit::usage_log_row_parity_across_crag_uds_codex_uds_and_craggemini().await;
}

#[test]
fn reasoning_effort_and_upstream_error_type_resolution_parity() {
    billing_crag_and_audit::reasoning_effort_and_upstream_error_type_resolution_parity();
}

#[test]
fn anthropic_thinking_signatures_follow_settings_even_on_cached_and_switched_turns() {
    billing_crag_and_audit::anthropic_thinking_signatures_follow_settings_even_on_cached_and_switched_turns();
}

#[test]
fn advisor_strip_bypasses_sanitizer_prefix_cache_after_blob_invalidation() {
    billing_crag_and_audit::advisor_strip_bypasses_sanitizer_prefix_cache_after_blob_invalidation();
}

#[test]
fn gemini_thought_signature_policy_applies_on_ingress_switch_and_followup() {
    gemini_policy_and_tools::gemini_thought_signature_policy_applies_on_ingress_switch_and_followup(
    );
}

#[test]
fn gemini_strict_pure_and_waf_cannot_be_bypassed_by_spoofed_caller_json_fields() {
    gemini_policy_and_tools::gemini_strict_pure_and_waf_cannot_be_bypassed_by_spoofed_caller_json_fields();
}

#[test]
fn gemini_system_placement_e2e_across_all_four_wire_protocols() {
    gemini_policy_and_tools::gemini_system_placement_e2e_across_all_four_wire_protocols();
}

#[test]
fn unified_scheduler_identity_sets_non_ephemeral_sticky_and_gate_for_stateless_anthropic_and_gemini()
 {
    session_identity_and_codex::unified_scheduler_identity_sets_non_ephemeral_sticky_and_gate_for_stateless_anthropic_and_gemini();
}

#[test]
fn unified_inflight_guard_tracks_routing_acquiring_streaming_and_clears_on_drop() {
    session_identity_and_codex::unified_inflight_guard_tracks_routing_acquiring_streaming_and_clears_on_drop();
}

#[test]
fn resolve_legacy_allowed_node_keys_filters_api_endpoints_by_protocol_and_model() {
    failover_and_routing::resolve_legacy_allowed_node_keys_filters_api_endpoints_by_protocol_and_model();
}

#[tokio::test]
async fn execute_unified_non_2xx_429_retry_after_triggers_timed_cooldown_and_recovery() {
    failover_and_routing::execute_unified_non_2xx_429_retry_after_triggers_timed_cooldown_and_recovery().await;
}

#[tokio::test]
async fn execute_unified_crag_local_gate_429_parks_the_slot_and_switches_in_request() {
    failover_and_routing::execute_unified_crag_local_gate_429_parks_the_slot_and_switches_in_request().await;
}

#[tokio::test]
async fn execute_unified_keep_session_home_slot_busy_waits_emits_429_and_never_switches() {
    failover_and_routing::execute_unified_keep_session_home_slot_busy_waits_emits_429_and_never_switches().await;
}

#[tokio::test]
async fn execute_unified_kernel_no_capacity_switches_without_ban_and_ends_desensitized() {
    failover_and_routing::execute_unified_kernel_no_capacity_switches_without_ban_and_ends_desensitized().await;
}

#[test]
fn local_count_tokens_estimation_for_responses_and_gemini_parity() {
    billing_crag_and_audit::local_count_tokens_estimation_for_responses_and_gemini_parity();
}

#[test]
fn gemini_crag_e2e_tool_turn_without_id_and_long_tool_names_match_node_ssot() {
    gemini_policy_and_tools::gemini_crag_e2e_tool_turn_without_id_and_long_tool_names_match_node_ssot();
}

#[test]
fn bug_q4_unified_identity_exempts_official_auxiliary_and_side_calls_from_session_gate() {
    session_identity_and_codex::bug_q4_unified_identity_exempts_official_auxiliary_and_side_calls_from_session_gate();
}

#[test]
fn previous_response_store_keeps_input_but_only_warmup_instructions() {
    session_identity_and_codex::previous_response_store_keeps_input_but_only_warmup_instructions();
}

#[test]
fn previous_response_store_offsets_current_directives_before_normalizing() {
    session_identity_and_codex::previous_response_store_offsets_current_directives_before_normalizing();
}

#[test]
fn previous_response_store_chains_root_session_and_unified_identity_handles_gemini_variants() {
    session_identity_and_codex::previous_response_store_chains_root_session_and_unified_identity_handles_gemini_variants();
}

#[test]
fn runner_resolve_and_pin_cache_ttl_precedence_and_conversation_pin_expiry() {
    session_identity_and_codex::runner_resolve_and_pin_cache_ttl_precedence_and_conversation_pin_expiry();
}

#[test]
fn third_party_zero_cache_signal_gate_4129() {
    session_identity_and_codex::third_party_zero_cache_signal_gate_4129();
}

#[tokio::test]
async fn execute_unified_cross_account_switch_and_turn_n_plus_1_purify_anthropic_and_gemini() {
    session_identity_and_codex::execute_unified_cross_account_switch_and_turn_n_plus_1_purify_anthropic_and_gemini().await;
}

#[tokio::test]
async fn execute_unified_excludes_thinking_and_tool_result_from_gate_tail_and_exempts_verified_auto_mode_classifier()
 {
    session_identity_and_codex::execute_unified_excludes_thinking_and_tool_result_from_gate_tail_and_exempts_verified_auto_mode_classifier().await;
}

#[test]
fn kernel_no_capacity_terminal_is_desensitized() {
    failover_and_routing::kernel_no_capacity_terminal_is_desensitized();
}

#[test]
fn account_side_failures_switch_accounts_and_hide_upstream_text() {
    failover_and_routing::account_side_failures_switch_accounts_and_hide_upstream_text();
}

#[tokio::test]
async fn session_home_node_gives_up_the_home_on_every_account_side_failure() {
    failover_and_routing::session_home_node_gives_up_the_home_on_every_account_side_failure().await;
}

#[tokio::test]
async fn codex_account_model_unsupported_400_switches_nodes_and_keeps_the_original_400() {
    failover_and_routing::codex_account_model_unsupported_400_switches_nodes_and_keeps_the_original_400().await;
}

#[tokio::test]
async fn native_anthropic_pre_commit_sse_classifies_timeout_and_unknown_error() {
    failover_and_routing::native_anthropic_pre_commit_sse_classifies_timeout_and_unknown_error()
        .await;
}

#[test]
fn from_canonical_keeps_kernel_busy_timeout_and_context_classes_for_pre_commit_exits() {
    failover_and_routing::from_canonical_keeps_kernel_busy_timeout_and_context_classes_for_pre_commit_exits();
}

#[test]
fn gemini_pool_override_and_append_stay_in_system_and_never_leak_caller_under_strict_pure() {
    gemini_policy_and_tools::gemini_pool_override_and_append_stay_in_system_and_never_leak_caller_under_strict_pure();
}

#[tokio::test]
async fn gemini_model_capacity_exhausted_fails_over_without_ban_and_stops_after_two_nodes_with_pool_429()
 {
    gemini_policy_and_tools::gemini_model_capacity_exhausted_fails_over_without_ban_and_stops_after_two_nodes_with_pool_429().await;
}

#[tokio::test]
async fn codex_cross_account_switch_strips_foreign_encrypted_content_syncs_headers_and_heals_invalid_blob()
 {
    session_identity_and_codex::codex_cross_account_switch_strips_foreign_encrypted_content_syncs_headers_and_heals_invalid_blob().await;
}

#[tokio::test]
async fn switch_queue_dispatch_only_after_full_sanitize() {
    failover_and_routing::switch_queue_dispatch_only_after_full_sanitize().await;
}

#[tokio::test]
async fn anthropic_advisor_result_unprocessable_400_self_heals_on_same_slot_without_session_ban() {
    failover_and_routing::anthropic_advisor_result_unprocessable_400_self_heals_on_same_slot_without_session_ban().await;
}

#[tokio::test]
async fn anthropic_raw_sse_pre_commit_ping_then_error_silently_fails_over_to_second_account() {
    streaming_and_tail::anthropic_raw_sse_pre_commit_ping_then_error_silently_fails_over_to_second_account().await;
}

#[tokio::test]
async fn unified_crag_uds_400k_zero_dom_reparse_fast_path_and_http_mock_parity() {
    billing_crag_and_audit::unified_crag_uds_400k_zero_dom_reparse_fast_path_and_http_mock_parity()
        .await;
}

#[tokio::test]
async fn cc_native_stop_sequences_and_max_tokens_enforced_downstream_while_preserving_cli_outbound()
{
    streaming_and_tail::cc_native_stop_sequences_and_max_tokens_enforced_downstream_while_preserving_cli_outbound().await;
}

#[test]
fn resolve_effective_prompt_mask_enabled_precedence_and_exemptions() {
    streaming_and_tail::resolve_effective_prompt_mask_enabled_precedence_and_exemptions();
}

#[test]
fn apply_persona_hide_to_flat_usage_handles_cache_floor_and_wipe() {
    streaming_and_tail::apply_persona_hide_to_flat_usage_handles_cache_floor_and_wipe();
}

#[test]
fn cc_persona_mask_audit_and_generic_stream_mask_state_deduct_once_and_mask_text() {
    streaming_and_tail::cc_persona_mask_audit_and_generic_stream_mask_state_deduct_once_and_mask_text();
}

#[tokio::test]
async fn pre_ttfb_lease_heartbeat_keeps_short_ttl_lease_alive_past_expiry() {
    failover_and_routing::pre_ttfb_lease_heartbeat_keeps_short_ttl_lease_alive_past_expiry().await;
}

#[test]
fn session_last_message_id_chains_same_slot_and_isolates_cross_slot() {
    session_identity_and_codex::session_last_message_id_chains_same_slot_and_isolates_cross_slot();
}

#[tokio::test]
async fn p2_007_failover_switch_keeps_stable_outbound_epoch_and_session_id_across_b1_b2() {
    session_identity_and_codex::p2_007_failover_switch_keeps_stable_outbound_epoch_and_session_id_across_b1_b2().await;
}

#[test]
fn invalid_thinking_signature_400_detector_matches_anthropic_error() {
    billing_crag_and_audit::invalid_thinking_signature_400_detector_matches_anthropic_error();
}

#[tokio::test]
async fn gemini_client_terms_rejections_stop_the_account_without_a_ban() {
    gemini_policy_and_tools::gemini_client_terms_rejections_stop_the_account_without_a_ban().await;
}

#[test]
fn http_200_sse_gemini_business_verification_does_not_lock_node() {
    gemini_policy_and_tools::http_200_sse_gemini_business_verification_does_not_lock_node();
}

#[test]
fn resolve_pinned_node_key_normalizes_gemini_colon_prefix() {
    gemini_policy_and_tools::resolve_pinned_node_key_normalizes_gemini_colon_prefix();
}

#[tokio::test]
async fn execute_unified_replaces_blockable_400_client_copy_with_1m_ban_and_tracks_reasoning_extraction()
 {
    failover_and_routing::execute_unified_replaces_blockable_400_client_copy_with_1m_ban_and_tracks_reasoning_extraction().await;
}

#[tokio::test]
async fn gemini_turn_503_busy_uncertain_binding_and_empty_stream_activate_failover() {
    gemini_policy_and_tools::gemini_turn_503_busy_uncertain_binding_and_empty_stream_activate_failover().await;
}

#[test]
fn gemini_compact_overflow_retryable_and_draft_trimmer_preserve_head_tail_utf8() {
    gemini_policy_and_tools::gemini_compact_overflow_retryable_and_draft_trimmer_preserve_head_tail_utf8();
}

#[tokio::test]
async fn gemini_429_stop_loss_stalled_risk_store_respects_pre_commit_deadline() {
    gemini_policy_and_tools::gemini_429_stop_loss_stalled_risk_store_respects_pre_commit_deadline()
        .await;
}

#[tokio::test]
async fn upstream_refusals_pause_the_account_only_when_switched_on() {
    failover_and_routing::upstream_refusals_pause_the_account_only_when_switched_on().await;
}

#[tokio::test]
async fn upstream_refusal_stalled_risk_store_retains_inflight_token_and_respects_deadline() {
    failover_and_routing::upstream_refusal_stalled_risk_store_retains_inflight_token_and_respects_deadline().await;
}

#[tokio::test]
async fn unified_hermes_litellm_tools_bridge_to_mcp_ext_and_restore_across_anthropic_and_openai_chat()
 {
    gemini_policy_and_tools::unified_hermes_litellm_tools_bridge_to_mcp_ext_and_restore_across_anthropic_and_openai_chat().await;
}

#[test]
fn gemini_crag_and_google_ai_plan_bridge_hermes_tools_to_mcp_ext_and_restore_losslessly() {
    gemini_policy_and_tools::gemini_crag_and_google_ai_plan_bridge_hermes_tools_to_mcp_ext_and_restore_losslessly();
}

#[test]
fn client_cancel_drop_guard_persists_499_only_when_armed_and_dispatched() {
    billing_crag_and_audit::client_cancel_drop_guard_persists_499_only_when_armed_and_dispatched();
}

#[tokio::test]
async fn gemini_429_stop_loss_and_passthrough_log_flavour_details_4054() {
    gemini_policy_and_tools::gemini_429_stop_loss_and_passthrough_log_flavour_details_4054().await;
}

#[test]
fn gemini_session_preset_store_freezes_existing_session_and_uses_latest_for_new() {
    gemini_policy_and_tools::gemini_session_preset_store_freezes_existing_session_and_uses_latest_for_new();
}

#[test]
fn responses_prev_turn_merges_additional_tools_and_inbound_body_has_tools_handles_ws_and_additional()
 {
    session_identity_and_codex::responses_prev_turn_merges_additional_tools_and_inbound_body_has_tools_handles_ws_and_additional();
}

#[tokio::test]
async fn execute_unified_prev_response_preserves_custom_tool_result_and_merges_additional_tools() {
    session_identity_and_codex::execute_unified_prev_response_preserves_custom_tool_result_and_merges_additional_tools().await;
}

#[tokio::test]
async fn stage3_unified_crag_caller_cwd_and_delegated_count_tokens() {
    billing_crag_and_audit::stage3_unified_crag_caller_cwd_and_delegated_count_tokens().await;
}

#[tokio::test]
async fn stage3_crag_guest_home_fingerprint_username_and_win32_sse_memory_reverse_map() {
    billing_crag_and_audit::stage3_crag_guest_home_fingerprint_username_and_win32_sse_memory_reverse_map()
        .await;
}

#[tokio::test]
async fn execute_unified_codex_astra_responses_lite_passthrough_1to1() {
    session_identity_and_codex::run_codex_astra_stream(false).await;
}

#[tokio::test]
async fn codex_committed_eof_allows_immediate_next_request() {
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session_identity_and_codex::run_codex_astra_stream(true),
    )
    .await
    .expect("Codex EOF must not block a new request for the 30s server_5xx ban");
}

#[test]
fn resolve_continuing_node_keys_includes_openai_scoped_session_digest() {
    session_identity_and_codex::resolve_continuing_node_keys_includes_openai_scoped_session_digest(
    );
}

#[test]
fn eager_tool_streaming_respects_panel_legacy_and_per_tool_settings() {
    streaming_and_tail::eager_tool_streaming_respects_panel_legacy_and_per_tool_settings();
}

#[test]
fn codex_kernel_options_from_routing_maps_transport_ua_and_toggles() {
    session_identity_and_codex::codex_kernel_options_from_routing_maps_transport_ua_and_toggles();
}

#[test]
fn codex_model_mappings_rewrites_aliases_and_protects_catalog_models() {
    session_identity_and_codex::codex_model_mappings_rewrites_aliases_and_protects_catalog_models();
}

#[tokio::test]
async fn client_cancelled_499_retains_observed_usage_applies_persona_hide_and_bills() {
    billing_crag_and_audit::client_cancelled_499_retains_observed_usage_applies_persona_hide_and_bills().await;
}

#[test]
fn raw_attempt_telemetry_preserves_observed_usage_and_extra_billing_on_truncation() {
    billing_crag_and_audit::raw_attempt_telemetry_preserves_observed_usage_and_extra_billing_on_truncation();
}

#[tokio::test]
async fn record_usage_and_billing_writes_image_columns_and_upstream_service_tier() {
    billing_crag_and_audit::record_usage_and_billing_writes_image_columns_and_upstream_service_tier()
        .await;
}

#[test]
fn raw_attempt_telemetry_extracts_usage_after_comment_or_id_prefix_lines() {
    billing_crag_and_audit::raw_attempt_telemetry_extracts_usage_after_comment_or_id_prefix_lines();
}

#[tokio::test]
async fn client_cancel_drop_guard_bills_with_persona_hide_and_honors_reset_and_finalize() {
    billing_crag_and_audit::client_cancel_drop_guard_bills_with_persona_hide_and_honors_reset_and_finalize()
        .await;
}

#[tokio::test]
async fn crag_uds_cancel_billing_non_stream_native_and_decoded_and_pre_commit_verified() {
    billing_crag_and_audit::crag_uds_cancel_billing_non_stream_native_and_decoded_and_pre_commit_verified()
        .await;
}

#[tokio::test]
async fn craggemini_cancel_billing_stream_and_non_stream() {
    billing_crag_and_audit::craggemini_cancel_billing_stream_and_non_stream().await;
}

#[tokio::test]
async fn intercept_propagates_across_all_four_usage_log_paths() {
    billing_crag_and_audit::intercept_propagates_across_all_four_usage_log_paths().await;
}

#[tokio::test]
async fn upstream_400_copy_distinguishes_unblocked_from_timed_out_risk_store() {
    failover_and_routing::upstream_400_copy_distinguishes_unblocked_from_timed_out_risk_store()
        .await;
}

#[tokio::test]
async fn codex_billing_canonicalizes_openai_usage_account_and_fast_alias_priority() {
    billing_crag_and_audit::codex_billing_canonicalizes_openai_usage_account_and_fast_alias_priority()
        .await;
}

#[tokio::test]
async fn pool_service_tier_policy_option_b_billing_cancel_and_trace_merge() {
    billing_crag_and_audit::pool_service_tier_policy_option_b_billing_cancel_and_trace_merge()
        .await;
}

#[test]
fn bare_cwd_key_in_environment_is_the_caller_working_directory() {
    caller_paths_4806::bare_cwd_key_in_environment_is_the_caller_working_directory();
}

#[test]
fn caller_path_facts_reach_crag_in_every_prompt_mode_and_are_never_synthesized() {
    caller_paths_4806::caller_path_facts_reach_crag_in_every_prompt_mode_and_are_never_synthesized(
    );
}

#[test]
fn bare_cwd_in_code_fences_or_unclosed_env_is_not_a_working_directory() {
    caller_paths_4806::bare_cwd_in_code_fences_or_unclosed_env_is_not_a_working_directory();
}

#[tokio::test]
async fn home_path_unify_e2e_crag_windows_wsl_macos_linux_and_multi_turn() {
    caller_paths_4806::home_path_unify_e2e_crag_windows_wsl_macos_linux_and_multi_turn().await;
}

#[tokio::test]
async fn home_path_unify_e2e_codex_incremental_gemini_and_api_direct_exempt() {
    caller_paths_4806::home_path_unify_e2e_codex_incremental_gemini_and_api_direct_exempt().await;
}

#[tokio::test]
async fn home_path_unify_e2e_six_bug_regressions() {
    caller_paths_4806::home_path_unify_e2e_six_bug_regressions().await;
}
