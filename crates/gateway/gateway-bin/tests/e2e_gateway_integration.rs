mod e2e_gateway;

#[cfg(unix)]
#[tokio::test]
async fn wired_anthropic_dataplane_e2e_auth_dispatch_quota_and_logs() {
    e2e_gateway::dataplane_and_waves::wired_anthropic_dataplane_e2e_auth_dispatch_quota_and_logs()
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn real_kin_gateway_binary_bluegreen_signals() {
    e2e_gateway::dataplane_and_waves::real_kin_gateway_binary_bluegreen_signals().await;
}

#[cfg(unix)]
#[tokio::test]
async fn anthropic_dataplane_enforces_inbound_gates_quota_and_streaming_concurrency() {
    e2e_gateway::dataplane_and_waves::anthropic_dataplane_enforces_inbound_gates_quota_and_streaming_concurrency().await;
}

#[cfg(unix)]
#[tokio::test]
async fn wave4_usd_quota_sync_flush_pool_whitelist_allowed_models_and_internal_frame_strip() {
    e2e_gateway::dataplane_and_waves::wave4_usd_quota_sync_flush_pool_whitelist_allowed_models_and_internal_frame_strip().await;
}

#[cfg(unix)]
#[tokio::test]
async fn wave3_unified_zstd_responses_cross_proto_chat_gemini_count_tokens_and_redaction_e2e() {
    e2e_gateway::dataplane_and_waves::wave3_unified_zstd_responses_cross_proto_chat_gemini_count_tokens_and_redaction_e2e().await;
}

#[tokio::test]
async fn responses_ws_echoes_close_after_warmup_without_postgres() {
    e2e_gateway::ws_and_realtime::responses_ws_echoes_close_after_warmup_without_postgres().await;
}

#[cfg(unix)]
#[tokio::test]
async fn wave3_websocket_responses_warmup_continuation_platform_fallback_and_live_jev_e2e() {
    e2e_gateway::ws_and_realtime::wave3_websocket_responses_warmup_continuation_platform_fallback_and_live_jev_e2e().await;
}

#[tokio::test]
async fn mode_all_parity_master_panel_auth_rate_limit_count_tokens_refusal_and_raw_sse_e2e() {
    e2e_gateway::closures_and_acl::mode_all_parity_master_panel_auth_rate_limit_count_tokens_refusal_and_raw_sse_e2e().await;
}

#[cfg(unix)]
#[tokio::test]
async fn migrated_cluster_node_without_a_live_link_is_offline() {
    e2e_gateway::closures_and_acl::migrated_cluster_node_without_a_live_link_is_offline().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_slot_start_follows_the_ipv6_switch() {
    e2e_gateway::closures_and_acl::node_slot_start_follows_the_ipv6_switch().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_slot_start_waits_for_a_busy_proxy_pool() {
    e2e_gateway::closures_and_acl::node_slot_start_waits_for_a_busy_proxy_pool().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_slot_migration_follows_the_ipv6_switch() {
    e2e_gateway::closures_and_acl::node_slot_migration_follows_the_ipv6_switch().await;
}

#[cfg(unix)]
#[tokio::test]
async fn closure_1_2_direct_link_db_hydration_and_cache_invalidation_e2e() {
    e2e_gateway::closures_and_acl::closure_1_2_direct_link_db_hydration_and_cache_invalidation_e2e(
    )
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn closure_1_3_three_layer_pricing_override_and_multiplatform_e2e() {
    e2e_gateway::closures_and_acl::closure_1_3_three_layer_pricing_override_and_multiplatform_e2e()
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn closure_1_4_sticky_persistence_handover_and_cold_restart_hydration_e2e() {
    e2e_gateway::closures_and_acl::closure_1_4_sticky_persistence_handover_and_cold_restart_hydration_e2e().await;
}

#[cfg(unix)]
#[tokio::test]
async fn closure_1_5_agent_sessions_streaming_billing_cancel_and_fallback_e2e() {
    e2e_gateway::closures_and_acl::closure_1_5_agent_sessions_streaming_billing_cancel_and_fallback_e2e().await;
}

#[cfg(unix)]
#[tokio::test]
async fn closure_1_6_sideband_observability_evidence_and_atomic_windows_e2e() {
    e2e_gateway::closures_and_acl::closure_1_6_sideband_observability_evidence_and_atomic_windows_e2e().await;
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_scope_admin_key_managed_proxy_vm_opus_and_503_observability() {
    e2e_gateway::closures_and_acl::legacy_scope_admin_key_managed_proxy_vm_opus_and_503_observability().await;
}

#[cfg(unix)]
#[tokio::test]
async fn multi_tier_key_acl_parity_blocks_pool_hijack_cross_family_resource_escalation_and_unauthorized_agent_sessions()
 {
    e2e_gateway::closures_and_acl::multi_tier_key_acl_parity_blocks_pool_hijack_cross_family_resource_escalation_and_unauthorized_agent_sessions().await;
}

#[tokio::test]
async fn e2e_daily_session_hydration_flush_and_sub_key_cooldown_persistence() {
    e2e_gateway::closures_and_acl::e2e_daily_session_hydration_flush_and_sub_key_cooldown_persistence().await;
}

#[tokio::test]
async fn p2_key_gates_guards_and_warmup_intercept_e2e() {
    e2e_gateway::p2_gates_and_actions::p2_key_gates_guards_and_warmup_intercept_e2e().await;
}

#[tokio::test]
async fn p2_public_models_usage_self_quota_and_me_usage_e2e() {
    e2e_gateway::p2_gates_and_actions::p2_public_models_usage_self_quota_and_me_usage_e2e().await;
}

#[cfg(unix)]
#[tokio::test]
async fn p2_alpha_search_and_images_codex_gemini_multipart_e2e() {
    e2e_gateway::p2_gates_and_actions::p2_alpha_search_and_images_codex_gemini_multipart_e2e()
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn p2_codex_slow_env_generation_enforces_action_deadline_without_node_strike() {
    e2e_gateway::p2_gates_and_actions::p2_codex_slow_env_generation_enforces_action_deadline_without_node_strike().await;
}

#[cfg(unix)]
#[tokio::test]
async fn p2_codex_and_gemini_actions_respect_max_account_switches_zero() {
    e2e_gateway::p2_gates_and_actions::p2_codex_and_gemini_actions_respect_max_account_switches_zero().await;
}

#[cfg(unix)]
#[tokio::test]
async fn p2_codex_and_gemini_actions_enforce_inner_timeout_and_dripping_body_deadline() {
    e2e_gateway::p2_gates_and_actions::p2_codex_and_gemini_actions_enforce_inner_timeout_and_dripping_body_deadline().await;
}

#[cfg(unix)]
#[tokio::test]
async fn p2_alpha_search_slow_billing_releases_permit_tracks_inflight_and_stages_overlay() {
    e2e_gateway::p2_gates_and_actions::p2_alpha_search_slow_billing_releases_permit_tracks_inflight_and_stages_overlay().await;
}

#[tokio::test]
async fn unified_messages_pre_commit_deadline_bounds_slow_ingress_and_shares_budget() {
    e2e_gateway::unified_deadlines_and_limits::unified_messages_pre_commit_deadline_bounds_slow_ingress_and_shares_budget().await;
}

#[tokio::test]
async fn unified_native_anthropic_nonstream_stalled_billing_stages_overlay_and_respects_deadline() {
    e2e_gateway::unified_deadlines_and_limits::unified_native_anthropic_nonstream_stalled_billing_stages_overlay_and_respects_deadline().await;
}

#[tokio::test(start_paused = true)]
async fn unified_unauth_and_non_master_pin_header_capped_at_55s_while_master_gets_configured_deadline()
 {
    e2e_gateway::unified_deadlines_and_limits::unified_unauth_and_non_master_pin_header_capped_at_55s_while_master_gets_configured_deadline().await;
}

#[tokio::test]
async fn unified_auth_rpm_timeout_rolls_back_late_commit_and_holds_handover_drain() {
    e2e_gateway::unified_deadlines_and_limits::unified_auth_rpm_timeout_rolls_back_late_commit_and_holds_handover_drain().await;
}

#[tokio::test]
async fn unified_auth_rpm_handler_drop_rolls_back_late_commit_and_holds_handover_drain() {
    e2e_gateway::unified_deadlines_and_limits::unified_auth_rpm_handler_drop_rolls_back_late_commit_and_holds_handover_drain().await;
}

#[tokio::test]
async fn unified_conc_timeout_mid_user_slot_does_not_leak_key_concurrency_slot() {
    e2e_gateway::unified_deadlines_and_limits::unified_conc_timeout_mid_user_slot_does_not_leak_key_concurrency_slot().await;
}

#[cfg(unix)]
#[tokio::test]
async fn agent_session_never_blindly_replays_post_send_or_post_2xx_errors_and_switches_pre_send() {
    e2e_gateway::agent_sessions_and_images::agent_session_never_blindly_replays_post_send_or_post_2xx_errors_and_switches_pre_send().await;
}

#[cfg(unix)]
#[tokio::test]
async fn agent_session_crag_license_variants_billing_artifacts_and_max_switches_zero() {
    e2e_gateway::agent_sessions_and_images::agent_session_crag_license_variants_billing_artifacts_and_max_switches_zero().await;
}

#[cfg(unix)]
#[tokio::test]
async fn e2e_gemini_images_failoverable_404_switches_account_and_non_failoverable_404_stops() {
    e2e_gateway::agent_sessions_and_images::e2e_gemini_images_failoverable_404_switches_account_and_non_failoverable_404_stops().await;
}

#[tokio::test]
async fn codex_files_and_realtime_abi2_security_isolation_stickiness_and_ws_relay_e2e() {
    e2e_gateway::ws_and_realtime::codex_files_and_realtime_abi2_security_isolation_stickiness_and_ws_relay_e2e().await;
}

#[cfg(unix)]
#[tokio::test]
async fn codex_media_rows_charges_and_request_holds_e2e() {
    e2e_gateway::ws_and_realtime::codex_media_rows_charges_and_request_holds_e2e().await;
}

#[cfg(unix)]
#[tokio::test]
async fn codex_sound_isolation_single_dispatch_and_charges_e2e() {
    e2e_gateway::codex_sound::codex_sound_isolation_single_dispatch_and_charges_e2e().await;
}

#[cfg(unix)]
#[tokio::test]
async fn responses_ws_contract_binary_1003_queue_32_interrupt_and_replay_without_postgres() {
    e2e_gateway::ws_and_realtime::responses_ws_contract_binary_1003_queue_32_interrupt_and_replay_without_postgres().await;
}

#[cfg(unix)]
#[tokio::test]
async fn image_model_bridge_chat_and_responses_json_sse_and_quota_headers_without_postgres() {
    e2e_gateway::agent_sessions_and_images::image_model_bridge_chat_and_responses_json_sse_and_quota_headers_without_postgres().await;
}

#[cfg(unix)]
#[tokio::test]
async fn gpt_image_model_policy_blocks_disabled_models_across_images_and_bridge() {
    e2e_gateway::agent_sessions_and_images::gpt_image_model_policy_blocks_disabled_models_across_images_and_bridge().await;
}

#[tokio::test]
async fn ws_responses_cancel_forwards_upstream_terminal_usage_and_bills() {
    e2e_gateway::ws_and_realtime::ws_responses_cancel_forwards_upstream_terminal_usage_and_bills()
        .await;
}
#[tokio::test]
async fn legitimate_verdict_lets_every_caller_send_the_prompt_again() {
    e2e_gateway::refusal_guard_release::legitimate_verdict_lets_every_caller_send_the_prompt_again(
    )
    .await;
}
#[tokio::test]
async fn legitimate_verdict_lifts_the_identity_ban_and_cooldown() {
    e2e_gateway::refusal_guard_release::legitimate_verdict_lifts_the_identity_ban_and_cooldown()
        .await;
}

#[tokio::test]
async fn legitimate_verdict_restores_the_earlier_penalties() {
    e2e_gateway::refusal_guard_release::legitimate_verdict_restores_the_earlier_penalties().await;
}

#[tokio::test]
async fn legitimate_verdict_keeps_a_manual_ban() {
    e2e_gateway::refusal_guard_release::legitimate_verdict_keeps_a_manual_ban().await;
}

#[tokio::test]
async fn legitimate_verdict_keeps_a_manual_ban_made_mid_write() {
    e2e_gateway::refusal_guard_release::legitimate_verdict_keeps_a_manual_ban_made_mid_write()
        .await;
}

#[tokio::test]
async fn legitimate_verdicts_lift_interleaved_writes() {
    e2e_gateway::refusal_guard_release::legitimate_verdicts_lift_interleaved_writes().await;
}

#[tokio::test]
async fn legitimate_verdict_lifts_a_session_only_ban() {
    e2e_gateway::refusal_guard_release::legitimate_verdict_lifts_a_session_only_ban().await;
}

#[tokio::test]
async fn legitimate_verdict_lifts_a_reasoning_extraction_ban() {
    e2e_gateway::refusal_guard_release::legitimate_verdict_lifts_a_reasoning_extraction_ban().await;
}

#[tokio::test]
async fn a_repeated_refusal_within_the_dedup_window_stays() {
    e2e_gateway::refusal_guard_release::a_repeated_refusal_within_the_dedup_window_stays().await;
}

#[tokio::test]
async fn legitimate_verdict_keeps_a_later_refusal() {
    e2e_gateway::refusal_guard_release::legitimate_verdict_keeps_a_later_refusal().await;
}

#[tokio::test]
async fn two_legitimate_verdicts_leave_no_penalty() {
    e2e_gateway::refusal_guard_release::two_legitimate_verdicts_leave_no_penalty().await;
}

#[tokio::test]
async fn verdict_before_the_ban_write_still_lifts_it() {
    e2e_gateway::refusal_guard_release::verdict_before_the_ban_write_still_lifts_it().await;
}

#[tokio::test]
async fn refusal_stays_blocked_without_a_confident_legitimate_verdict() {
    e2e_gateway::refusal_guard_release::refusal_stays_blocked_without_a_confident_legitimate_verdict()
        .await;
}
#[tokio::test]
async fn legitimate_verdict_keeps_a_chunk_written_by_an_earlier_refusal() {
    e2e_gateway::refusal_guard_release::legitimate_verdict_keeps_a_chunk_written_by_an_earlier_refusal()
        .await;
}
#[tokio::test]
async fn legitimate_verdict_keeps_a_chunk_written_again_by_a_later_refusal() {
    e2e_gateway::refusal_guard_release::legitimate_verdict_keeps_a_chunk_written_again_by_a_later_refusal()
        .await;
}
#[tokio::test]
async fn legitimate_adjudication_removes_the_guard_when_body_differs_from_inbound() {
    e2e_gateway::refusal_guard_release::legitimate_adjudication_removes_the_guard_when_body_differs_from_inbound()
        .await;
}
