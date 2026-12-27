mod cache_and_ttl;
mod decoder;
mod headers_betas_and_thinking;
mod helpers;
mod session_and_envelope;
mod system_and_messages;
mod tools_and_compaction;

#[test]
fn count_tokens_excludes_tool_provenance_without_changing_messages() {
    headers_betas_and_thinking::count_tokens_excludes_tool_provenance_without_changing_messages();
}

#[test]
fn third_party_fill_enforces_system_4_blocks_c3_fp3_bare_reminder_and_turn1_env() {
    system_and_messages::third_party_fill_enforces_system_4_blocks_c3_fp3_bare_reminder_and_turn1_env();
}

#[test]
fn c3_rules_2_and_3_leading_user_synthesis_sandwich_folding_and_pure_control_exemption() {
    system_and_messages::c3_rules_2_and_3_leading_user_synthesis_sandwich_folding_and_pure_control_exemption();
}

#[test]
fn turn2_dynamic_tool_headers_beta_variants_sticky_rejection_and_crag_vs_shm_modes() {
    headers_betas_and_thinking::turn2_dynamic_tool_headers_beta_variants_sticky_rejection_and_crag_vs_shm_modes();
}

#[test]
fn claude_upstream_event_decoder_handles_full_sse_lifecycle_and_rejects_truncation() {
    decoder::claude_upstream_event_decoder_handles_full_sse_lifecycle_and_rejects_truncation();
}

#[test]
fn sys3_templates_pure_control_cascade_guard_neutral_os_and_pasted_content_fp3() {
    system_and_messages::sys3_templates_pure_control_cascade_guard_neutral_os_and_pasted_content_fp3();
}

#[test]
fn cc_2_1_337_guidance_deltas_model_catalog_1m_and_live_utc_date_match_node_ssot() {
    system_and_messages::cc_2_1_337_guidance_deltas_model_catalog_1m_and_live_utc_date_match_node_ssot();
}

#[test]
fn config1_vs_config2_section_flags_shm_dedup_zero_billing_and_entrypoint_coherence() {
    system_and_messages::config1_vs_config2_section_flags_shm_dedup_zero_billing_and_entrypoint_coherence();
}

#[test]
fn universal_boilerplate_strip_tool_result_anchor_empty_system_and_turn1_turn2_prefix() {
    system_and_messages::universal_boilerplate_strip_tool_result_anchor_empty_system_and_turn1_turn2_prefix();
}

#[test]
fn outbound_parity_haiku_4_5_11_betas_13_wire_fields_conditional_betas_and_eager_streaming() {
    headers_betas_and_thinking::outbound_parity_haiku_4_5_11_betas_13_wire_fields_conditional_betas_and_eager_streaming();
}

#[test]
fn compaction_subagent_and_advisor_end_to_end_cc_native() {
    tools_and_compaction::compaction_subagent_and_advisor_end_to_end_cc_native();
}

#[test]
fn advisor_decode_records_owner_and_rejected_beta_strips_history_pairs() {
    decoder::advisor_decode_records_owner_and_rejected_beta_strips_history_pairs();
}

#[test]
fn cc_native_adds_inline_tools_beta_for_inline_definitions() {
    tools_and_compaction::cc_native_adds_inline_tools_beta_for_inline_definitions();
}

#[test]
fn cc_native_roundtrips_inline_tool_addition_and_tool_removal_wire_schema() {
    tools_and_compaction::cc_native_roundtrips_inline_tool_addition_and_tool_removal_wire_schema();
}

#[test]
fn cc_native_does_not_emit_illegal_system_tool_removal_between_user_messages() {
    tools_and_compaction::cc_native_does_not_emit_illegal_system_tool_removal_between_user_messages(
    );
}

#[test]
fn cc_native_preserves_anthropic_opaque_compact_beta_text_docs_and_request_classes() {
    tools_and_compaction::cc_native_preserves_anthropic_opaque_compact_beta_text_docs_and_request_classes();
}

#[test]
fn cc_native_rectifies_undeclared_tool_references_after_tool_choice_filtering() {
    tools_and_compaction::cc_native_rectifies_undeclared_tool_references_after_tool_choice_filtering();
}

#[test]
fn d2_multi_breakpoint_and_d9_pdf_document_citations_preserved_under_official_full() {
    cache_and_ttl::d2_multi_breakpoint_and_d9_pdf_document_citations_preserved_under_official_full(
    );
}

#[test]
fn claude_4_5_does_not_inject_adaptive_thinking_or_clear_thinking_while_4_8_and_5_x_do() {
    headers_betas_and_thinking::claude_4_5_does_not_inject_adaptive_thinking_or_clear_thinking_while_4_8_and_5_x_do();
}

#[test]
fn unsigned_open_tool_loop_drops_clear_thinking_but_keeps_other_edits() {
    headers_betas_and_thinking::unsigned_open_tool_loop_drops_clear_thinking_but_keeps_other_edits(
    );
}

#[test]
fn strip_1m_model_suffix_handles_multibyte_utf8_without_panicking() {
    system_and_messages::strip_1m_model_suffix_handles_multibyte_utf8_without_panicking();
}

#[test]
fn pasted_content_helpers_handle_multibyte_utf8() {
    system_and_messages::pasted_content_helpers_handle_multibyte_utf8();
}

#[test]
fn cc_native_outbound_session_honors_rebuild_passthrough_seed_and_stateless_isolation() {
    session_and_envelope::cc_native_outbound_session_honors_rebuild_passthrough_seed_and_stateless_isolation();
}

#[test]
fn cc_native_strips_top_p_temperature_top_k_when_thinking_active_across_protocols() {
    headers_betas_and_thinking::cc_native_strips_top_p_temperature_top_k_when_thinking_active_across_protocols();
}

#[test]
fn codebuddy_system_block_and_1h_breakpoint_relocated_into_messages_while_official_cc_dropped() {
    cache_and_ttl::codebuddy_system_block_and_1h_breakpoint_relocated_into_messages_while_official_cc_dropped();
}

#[test]
fn cc_native_preserves_top_level_cache_control_budget_and_monotonic_ttl() {
    cache_and_ttl::cc_native_preserves_top_level_cache_control_budget_and_monotonic_ttl();
}

#[test]
fn cc_native_rolling_cache_uses_model_and_candidate_prefix() {
    cache_and_ttl::cc_native_rolling_cache_uses_model_and_candidate_prefix();
}

#[test]
fn cc_native_rolling_cache_ignores_blocks_after_the_candidate() {
    cache_and_ttl::cc_native_rolling_cache_ignores_blocks_after_the_candidate();
}

#[test]
fn cc_native_cache_breakpoints_none_emits_zero_gateway_breakpoints_and_none_envelope() {
    cache_and_ttl::cc_native_cache_breakpoints_none_emits_zero_gateway_breakpoints_and_none_envelope();
}

#[test]
fn cc_native_honors_resolved_cache_ttl_five_min_across_system_messages_and_envelope() {
    cache_and_ttl::cc_native_honors_resolved_cache_ttl_five_min_across_system_messages_and_envelope(
    );
}

#[test]
fn cc_native_omitted_ttl_ephemeral_inherits_default_ttl_without_5m_cascade() {
    cache_and_ttl::cc_native_omitted_ttl_ephemeral_inherits_default_ttl_without_5m_cascade();
}

#[test]
fn cc_2_1_337_interactive_cli_full_rebuild_contract_parity() {
    session_and_envelope::cc_2_1_337_interactive_cli_full_rebuild_contract_parity();
}

#[test]
fn cc_2_1_337_p3_subagent_wire_parse_and_rebuild_preserves_subagent_telemetry() {
    session_and_envelope::cc_2_1_337_p3_subagent_wire_parse_and_rebuild_preserves_subagent_telemetry();
}

#[test]
fn transport_envelope_caps_huge_first_user_prefix_to_32_utf16_units() {
    session_and_envelope::transport_envelope_caps_huge_first_user_prefix_to_32_utf16_units();
}

#[test]
fn sanitize_turn_output_config_strips_format_and_keeps_per_turn_fields() {
    headers_betas_and_thinking::sanitize_turn_output_config_strips_format_and_keeps_per_turn_fields(
    );
}

#[test]
fn cc_native_decoder_preserves_web_search_tool_result_citations_and_usage() {
    decoder::cc_native_decoder_preserves_web_search_tool_result_citations_and_usage();
}

#[test]
fn cc_native_builder_chains_previous_message_id_and_resets_on_slot_switch() {
    session_and_envelope::cc_native_builder_chains_previous_message_id_and_resets_on_slot_switch();
}

#[test]
fn issue_4195_cache_breakpoint_conservation_exact_shape_and_prefix_stability() {
    cache_and_ttl::issue_4195_cache_breakpoint_conservation_exact_shape_and_prefix_stability();
}

#[test]
fn issue_4195_carried_breakpoint_skips_preceding_thinking_only_turn() {
    cache_and_ttl::issue_4195_carried_breakpoint_skips_preceding_thinking_only_turn();
}

#[test]
fn issue_4195_budget_full_multi_turn_tail_protection_evicts_stale_markers() {
    cache_and_ttl::issue_4195_budget_full_multi_turn_tail_protection_evicts_stale_markers();
}

#[test]
fn third_party_system_and_reminders_placed_below_user_body_and_near_cc_stripped() {
    system_and_messages::third_party_system_and_reminders_placed_below_user_body_and_near_cc_stripped();
}

#[test]
fn cc_native_preserves_custom_tool_metadata_task_budget_and_compaction_open_loop_thinking() {
    tools_and_compaction::cc_native_preserves_custom_tool_metadata_task_budget_and_compaction_open_loop_thinking();
}

#[test]
fn cc_native_transport_envelope_propagates_real_caller_cwd_and_never_forges_tmp_workspace() {
    session_and_envelope::cc_native_transport_envelope_propagates_real_caller_cwd_and_never_forges_tmp_workspace();
}

#[test]
fn cc_2_1_337_outbound_parity_1m_order_non_main_classes_and_enabled_thinking() {
    headers_betas_and_thinking::cc_2_1_337_outbound_parity_1m_order_non_main_classes_and_enabled_thinking();
}

#[test]
fn cc_native_dangerous_tool_use_beta_and_safeguards_parity() {
    tools_and_compaction::cc_native_dangerous_tool_use_beta_and_safeguards_parity();
}

#[test]
fn stage3_crag_shm_zero_leaks_builtin_tasks_presets_and_delegated_count_tokens() {
    system_and_messages::stage3_crag_shm_zero_leaks_builtin_tasks_presets_and_delegated_count_tokens();
}

#[test]
fn cc_native_compaction_2_1_337_parity_preserves_main_class_thinking_fallbacks_and_prev_msg() {
    tools_and_compaction::cc_native_compaction_2_1_337_parity_preserves_main_class_thinking_fallbacks_and_prev_msg();
}

#[test]
fn cc_native_fallback_betas_distinguish_default_vs_array_and_gate_credit_beta() {
    headers_betas_and_thinking::cc_native_fallback_betas_distinguish_default_vs_array_and_gate_credit_beta();
}

#[test]
fn cc_native_auxiliary_reuses_main_session_uuid_while_preserving_isolation_and_failover() {
    session_and_envelope::cc_native_auxiliary_reuses_main_session_uuid_while_preserving_isolation_and_failover();
}

#[test]
fn cc_native_standard_builtin_bash_never_leaks_mcp_ext_in_sandy_plover_or_durations() {
    headers_betas_and_thinking::cc_native_standard_builtin_bash_never_leaks_mcp_ext_in_sandy_plover_or_durations();
}

#[test]
fn cc_native_sanitizes_anthropic_server_tools_and_drops_foreign_openai_server_tools() {
    tools_and_compaction::cc_native_sanitizes_anthropic_server_tools_and_drops_foreign_openai_server_tools();
}

#[test]
fn cc_native_converts_gemini_enum_response_format_to_directive_without_invalid_output_config() {
    headers_betas_and_thinking::cc_native_converts_gemini_enum_response_format_to_directive_without_invalid_output_config();
}

#[test]
fn message_delta_safeguard_results_survive_the_flat_ir_path() {
    decoder::message_delta_safeguard_results_survive_the_flat_ir_path();
}

#[test]
fn cc_native_merges_stripped_env_output_config_into_sibling_tool_addition_without_empty_message() {
    system_and_messages::cc_native_merges_stripped_env_output_config_into_sibling_tool_addition_without_empty_message();
}

#[test]
fn cc_native_normalizes_between_tools_thinking_and_dotted_claude_model_aliases() {
    headers_betas_and_thinking::cc_native_normalizes_between_tools_thinking_and_dotted_claude_model_aliases();
}

#[test]
fn cc_native_all_cc_families_zero_leak_and_mixed_env_preserves_mcp_skills_and_claude_md() {
    system_and_messages::cc_native_all_cc_families_zero_leak_and_mixed_env_preserves_mcp_skills_and_claude_md();
}

#[test]
fn cc_native_third_party_scrubbed_flag_upgrades_zero_and_custom_to_official_without_affecting_clean_prompts()
 {
    system_and_messages::cc_native_third_party_scrubbed_flag_upgrades_zero_and_custom_to_official_without_affecting_clean_prompts();
}

#[test]
fn cc_native_repairs_orphan_tool_use_and_avoids_interposed_system_turn_between_tool_pair() {
    system_and_messages::cc_native_repairs_orphan_tool_use_and_avoids_interposed_system_turn_between_tool_pair();
}

#[test]
fn cc_native_scrubs_dirty_tool_model_validates_advisor_and_flattens_root_schema_unions() {
    tools_and_compaction::cc_native_scrubs_dirty_tool_model_validates_advisor_and_flattens_root_schema_unions();
}
