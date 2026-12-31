mod admission_affinity;

#[tokio::test]
async fn not_bootstrapped_returns_503() {
    admission_affinity::bootstrap_auth_and_pin::not_bootstrapped_returns_503().await;
}

#[tokio::test]
async fn min_config_version_barrier_waits_for_sync_then_succeeds() {
    admission_affinity::bootstrap_auth_and_pin::min_config_version_barrier_waits_for_sync_then_succeeds().await;
}

#[tokio::test]
async fn min_config_version_barrier_times_out_when_stale() {
    admission_affinity::bootstrap_auth_and_pin::min_config_version_barrier_times_out_when_stale()
        .await;
}

#[tokio::test]
async fn fail_closed_pool_auth_missing_disabled_empty_and_unauthorized() {
    admission_affinity::bootstrap_auth_and_pin::fail_closed_pool_auth_missing_disabled_empty_and_unauthorized().await;
}

#[tokio::test]
async fn jev_downgrade_pool_exempts_strict_pool_whitelist_and_never_pollutes_origin_sticky() {
    admission_affinity::bootstrap_auth_and_pin::jev_downgrade_pool_exempts_strict_pool_whitelist_and_never_pollutes_origin_sticky().await;
}

#[tokio::test]
async fn jev_downgrade_still_enforces_tenant_and_model_boundaries() {
    admission_affinity::bootstrap_auth_and_pin::jev_downgrade_still_enforces_tenant_and_model_boundaries().await;
}

#[tokio::test]
async fn pin_node_key_requires_admin_diagnostic_and_routes_directly() {
    admission_affinity::bootstrap_auth_and_pin::pin_node_key_requires_admin_diagnostic_and_routes_directly().await;
}

#[tokio::test]
async fn admin_diagnostic_pin_switch_never_fails_over_to_other_node() {
    admission_affinity::bootstrap_auth_and_pin::admin_diagnostic_pin_switch_never_fails_over_to_other_node().await;
}

#[tokio::test]
async fn admin_diagnostic_pin_allows_unschedulable_and_cooled_gemini_without_affecting_normal_routing()
 {
    admission_affinity::bootstrap_auth_and_pin::admin_diagnostic_pin_allows_unschedulable_and_cooled_gemini_without_affecting_normal_routing().await;
}

#[tokio::test]
async fn admission_records_all_exclusion_reasons() {
    admission_affinity::bootstrap_auth_and_pin::admission_records_all_exclusion_reasons().await;
}

#[tokio::test]
async fn scenario_b_machine_home_full_spills_immediately_and_preserves_home_binding() {
    admission_affinity::overflow_fallback_and_prompt::scenario_b_machine_home_full_spills_immediately_and_preserves_home_binding().await;
}

#[tokio::test]
async fn scenario_c_default_d2_spill_immediately_skips_machine_stage_and_preserves_home() {
    admission_affinity::overflow_fallback_and_prompt::scenario_c_default_d2_spill_immediately_skips_machine_stage_and_preserves_home().await;
}

#[tokio::test]
async fn scenario_c_wait_then_spill_and_strict_policies() {
    admission_affinity::overflow_fallback_and_prompt::scenario_c_wait_then_spill_and_strict_policies().await;
}

#[tokio::test]
async fn subagent_follows_parent_vm_and_respects_max_subagents_limit() {
    admission_affinity::overflow_fallback_and_prompt::subagent_follows_parent_vm_and_respects_max_subagents_limit().await;
}

#[tokio::test]
async fn fallback_chain_depth_3_cycle_safe_and_turn2_continues_on_fallback_pool() {
    admission_affinity::overflow_fallback_and_prompt::fallback_chain_depth_3_cycle_safe_and_turn2_continues_on_fallback_pool().await;
}

#[tokio::test]
async fn anthropic_cross_prompt_fallback_blocked_unless_explicitly_allowed() {
    admission_affinity::overflow_fallback_and_prompt::anthropic_cross_prompt_fallback_blocked_unless_explicitly_allowed().await;
}

#[tokio::test]
async fn mixed_pool_isolates_stickiness_by_model_family_and_locks_prompt_policy_by_provider() {
    admission_affinity::overflow_fallback_and_prompt::mixed_pool_isolates_stickiness_by_model_family_and_locks_prompt_policy_by_provider().await;
}

#[tokio::test]
async fn anthropic_inherit_global_override_append_and_official_prompt_policies() {
    admission_affinity::overflow_fallback_and_prompt::anthropic_inherit_global_override_append_and_official_prompt_policies().await;
}

#[tokio::test]
async fn default_pool_inherit_global_never_coerces_to_passthrough() {
    admission_affinity::overflow_fallback_and_prompt::default_pool_inherit_global_never_coerces_to_passthrough().await;
}

#[tokio::test]
async fn ephemeral_probe_never_writes_sticky_or_active_sessions() {
    admission_affinity::overflow_fallback_and_prompt::ephemeral_probe_never_writes_sticky_or_active_sessions().await;
}

#[tokio::test]
async fn legacy_scope_key_and_allowed_node_keys_filtering() {
    admission_affinity::overflow_fallback_and_prompt::legacy_scope_key_and_allowed_node_keys_filtering().await;
}

#[tokio::test]
async fn openai_and_google_provider_scope_pools_always_lock_passthrough_prompt() {
    admission_affinity::overflow_fallback_and_prompt::openai_and_google_provider_scope_pools_always_lock_passthrough_prompt().await;
}

#[tokio::test]
async fn fallback_chain_stops_at_max_depth_three() {
    admission_affinity::overflow_fallback_and_prompt::fallback_chain_stops_at_max_depth_three()
        .await;
}

#[tokio::test]
async fn cross_pool_sticky_isolation_for_same_session_and_machine() {
    admission_affinity::overflow_fallback_and_prompt::cross_pool_sticky_isolation_for_same_session_and_machine().await;
}

#[tokio::test]
async fn strict_tenant_isolation_blocks_shared_unowned_nodes() {
    admission_affinity::overflow_fallback_and_prompt::strict_tenant_isolation_blocks_shared_unowned_nodes().await;
}

#[tokio::test]
async fn required_runtime_capabilities_filters_and_recovers_via_telemetry() {
    admission_affinity::overflow_fallback_and_prompt::required_runtime_capabilities_filters_and_recovers_via_telemetry().await;
}

#[tokio::test]
async fn keep_pin_on_model_gate_borrows_without_moving_session_pin() {
    admission_affinity::continuing_and_telemetry_gates::keep_pin_on_model_gate_borrows_without_moving_session_pin().await;
}

#[tokio::test]
async fn keep_pin_on_model_gate_off_lets_pin_follow_the_spill() {
    admission_affinity::continuing_and_telemetry_gates::keep_pin_on_model_gate_off_lets_pin_follow_the_spill().await;
}

#[tokio::test]
async fn keep_pin_on_model_gate_does_not_cover_scope_filtering() {
    admission_affinity::continuing_and_telemetry_gates::keep_pin_on_model_gate_does_not_cover_scope_filtering().await;
}

#[tokio::test]
async fn ephemeral_summary_and_probe_follow_session_pin_without_sticking() {
    admission_affinity::continuing_and_telemetry_gates::ephemeral_summary_and_probe_follow_session_pin_without_sticking().await;
}

#[tokio::test]
async fn quota_guard_band_keeps_pinned_conversations_and_refuses_new_ones() {
    admission_affinity::continuing_and_telemetry_gates::quota_guard_band_keeps_pinned_conversations_and_refuses_new_ones().await;
}

#[tokio::test]
async fn new_sessions_blocked_excludes_ephemeral_probe_and_honors_continuing_node_keys() {
    admission_affinity::continuing_and_telemetry_gates::new_sessions_blocked_excludes_ephemeral_probe_and_honors_continuing_node_keys().await;
}

#[tokio::test]
async fn host_memory_pressure_keeps_pinned_conversations_and_refuses_new_ones() {
    admission_affinity::continuing_and_telemetry_gates::host_memory_pressure_keeps_pinned_conversations_and_refuses_new_ones().await;
}

#[tokio::test]
async fn live_snapshot_reflects_inflight_sessions_cooldowns_queue_depth_and_readonly_swrr() {
    admission_affinity::continuing_and_telemetry_gates::live_snapshot_reflects_inflight_sessions_cooldowns_queue_depth_and_readonly_swrr().await;
}

#[tokio::test]
async fn session_affinity_first_false_preserves_pin_after_stood_in_spill() {
    admission_affinity::continuing_and_telemetry_gates::session_affinity_first_false_preserves_pin_after_stood_in_spill().await;
}

#[tokio::test]
async fn global_custom_prompt_mode_resolves_for_anthropic_and_blocks_cross_prompt_fallback_to_official()
 {
    admission_affinity::overflow_fallback_and_prompt::global_custom_prompt_mode_resolves_for_anthropic_and_blocks_cross_prompt_fallback_to_official().await;
}

#[tokio::test]
async fn sticky_ssot_generations_reset_spill_and_subagent_parent_node() {
    admission_affinity::sticky_lifecycle_and_idle_first::sticky_ssot_generations_reset_spill_and_subagent_parent_node().await;
}

#[tokio::test]
async fn runtime_max_concurrency_and_kernel_busy_telemetry_guard_preserve_session_stick() {
    admission_affinity::continuing_and_telemetry_gates::runtime_max_concurrency_and_kernel_busy_telemetry_guard_preserve_session_stick().await;
}

#[tokio::test]
async fn openai_recovery_warmup_caps_effective_concurrency_until_expiry_or_redegrade() {
    admission_affinity::continuing_and_telemetry_gates::openai_recovery_warmup_caps_effective_concurrency_until_expiry_or_redegrade().await;
}

#[tokio::test]
async fn openai_recovery_warmup_expiry_wakes_queued_waiter_without_telemetry() {
    admission_affinity::continuing_and_telemetry_gates::openai_recovery_warmup_expiry_wakes_queued_waiter_without_telemetry().await;
}

#[tokio::test]
async fn kernel_ready_slots_zero_blocks_new_sessions_but_keeps_own_sticky_session() {
    admission_affinity::continuing_and_telemetry_gates::kernel_ready_slots_zero_blocks_new_sessions_but_keeps_own_sticky_session().await;
}

#[tokio::test]
async fn kernel_ready_slots_not_reported_leaves_admission_to_the_seat_estimate() {
    admission_affinity::continuing_and_telemetry_gates::kernel_ready_slots_not_reported_leaves_admission_to_the_seat_estimate().await;
}

#[tokio::test]
async fn kernel_ready_slots_expire_despite_partial_updates_and_control_plane_replays() {
    admission_affinity::continuing_and_telemetry_gates::kernel_ready_slots_expire_despite_partial_updates_and_control_plane_replays().await;
}

#[tokio::test]
async fn keep_pin_on_model_gate_stand_in_remembers_reuses_reborrows_and_clears_on_ungated_spill() {
    admission_affinity::continuing_and_telemetry_gates::keep_pin_on_model_gate_stand_in_remembers_reuses_reborrows_and_clears_on_ungated_spill().await;
}

#[tokio::test]
async fn unbound_idle_first_prefers_idle_active_skips_occupied_machine_home_and_respects_fill_or_zero_window()
 {
    admission_affinity::sticky_lifecycle_and_idle_first::unbound_idle_first_prefers_idle_active_skips_occupied_machine_home_and_respects_fill_or_zero_window().await;
}

#[tokio::test]
async fn stand_in_node_counts_as_occupied_for_unbound_idle_first_while_exempting_own_parent_and_expired()
 {
    admission_affinity::sticky_lifecycle_and_idle_first::stand_in_node_counts_as_occupied_for_unbound_idle_first_while_exempting_own_parent_and_expired().await;
}

#[tokio::test]
async fn sticky_session_disconnects_when_node_becomes_unschedulable_disabled_or_fallback_dies() {
    admission_affinity::sticky_lifecycle_and_idle_first::sticky_session_disconnects_when_node_becomes_unschedulable_disabled_or_fallback_dies().await;
}

#[tokio::test]
async fn legacy_session_id_dual_read_migrates_sticky_to_v2_and_derived_skip_gate_keeps_cache_first_l1()
 {
    admission_affinity::sticky_lifecycle_and_idle_first::legacy_session_id_dual_read_migrates_sticky_to_v2_and_derived_skip_gate_keeps_cache_first_l1().await;
}

#[tokio::test]
async fn builtin_virtual_pool_empty_members_returns_retryable_503_and_recovers_after_sync() {
    admission_affinity::overflow_fallback_and_prompt::builtin_virtual_pool_empty_members_returns_retryable_503_and_recovers_after_sync().await;
}

#[tokio::test]
async fn idle_first_exempts_same_machine_id_under_skip_session_gate_and_without_machine_sticky() {
    admission_affinity::sticky_lifecycle_and_idle_first::idle_first_exempts_same_machine_id_under_skip_session_gate_and_without_machine_sticky().await;
}

#[tokio::test]
async fn idle_first_exemption_learns_machine_id_when_a_known_session_is_seen_again_with_one() {
    admission_affinity::sticky_lifecycle_and_idle_first::idle_first_exemption_learns_machine_id_when_a_known_session_is_seen_again_with_one().await;
}

#[tokio::test]
async fn queue_recovery_wait_wakes_via_cooldown_heap_and_clears_transient_tried_while_preserving_hard_excludes()
 {
    admission_affinity::queue_and_deadlines::queue_recovery_wait_wakes_via_cooldown_heap_and_clears_transient_tried_while_preserving_hard_excludes().await;
}

#[tokio::test]
async fn recovery_wait_wakes_on_cooldown_expiry() {
    admission_affinity::queue_and_deadlines::recovery_wait_wakes_on_cooldown_expiry().await;
}

#[tokio::test]
async fn handoff_pool_orders_waiters_by_tier_band_role_reset_and_enforces_band0_stage1_with_aging_promotion()
 {
    admission_affinity::queue_and_deadlines::handoff_pool_orders_waiters_by_tier_band_role_reset_and_enforces_band0_stage1_with_aging_promotion().await;
}

#[tokio::test]
async fn slot_switch_releases_l1_keeps_l2_until_expiry() {
    admission_affinity::sticky_lifecycle_and_idle_first::slot_switch_releases_l1_keeps_l2_until_expiry().await;
}

#[tokio::test]
async fn account_invalid_clears_l2() {
    admission_affinity::sticky_lifecycle_and_idle_first::account_invalid_clears_l2().await;
}

#[tokio::test]
async fn pool_allowed_models_golden_fixture_and_scheduler_enforcement() {
    admission_affinity::overflow_fallback_and_prompt::pool_allowed_models_golden_fixture_and_scheduler_enforcement().await;
}

#[tokio::test]
async fn sticky_escape_on_ttft_ewma() {
    admission_affinity::sticky_escape_and_quality::sticky_escape_on_ttft_ewma().await;
}

#[tokio::test]
async fn sticky_escape_on_error_rate() {
    admission_affinity::sticky_escape_and_quality::sticky_escape_on_error_rate().await;
}

#[tokio::test]
async fn sticky_escape_concurrency_full() {
    admission_affinity::sticky_escape_and_quality::sticky_escape_concurrency_full().await;
}

#[tokio::test]
async fn explain_quality_reports_selected_node_ewma() {
    admission_affinity::sticky_escape_and_quality::explain_quality_reports_selected_node_ewma()
        .await;
}

#[tokio::test]
async fn sticky_escape_stays_in_priority_group_and_skips_tool_loops_strict_and_disabled() {
    admission_affinity::sticky_escape_and_quality::sticky_escape_stays_in_priority_group_and_skips_tool_loops_strict_and_disabled().await;
}

#[tokio::test]
async fn quality_ewma_is_leader_only_memory_and_resets_on_role_change() {
    admission_affinity::sticky_escape_and_quality::quality_ewma_is_leader_only_memory_and_resets_on_role_change().await;
}

#[tokio::test]
async fn joint_pool_queue_delivers_fallback_slot_when_origin_ticket_closes() {
    admission_affinity::queue_and_deadlines::joint_pool_queue_delivers_fallback_slot_when_origin_ticket_closes().await;
}

#[tokio::test]
async fn sticky_escape_keeps_l1_without_downgrade_when_peer_races_full() {
    admission_affinity::sticky_escape_and_quality::sticky_escape_keeps_l1_without_downgrade_when_peer_races_full().await;
}

#[tokio::test]
async fn jev_downgrade_ewma_escape_preserves_machine_home_and_never_pollutes_l2() {
    admission_affinity::sticky_escape_and_quality::jev_downgrade_ewma_escape_preserves_machine_home_and_never_pollutes_l2().await;
}

#[tokio::test]
async fn sticky_escape_reserves_probe_budget_slot_for_home_fallback() {
    admission_affinity::sticky_escape_and_quality::sticky_escape_reserves_probe_budget_slot_for_home_fallback().await;
}

#[tokio::test]
async fn sticky_escape_respects_deadline_short_buffer_and_zero_budget() {
    admission_affinity::sticky_escape_and_quality::sticky_escape_respects_deadline_short_buffer_and_zero_budget().await;
}

#[tokio::test]
async fn joint_queue_expired_explicit_deadline_rejects_cooldown_wakeup_handoff_and_releases_reservation()
 {
    admission_affinity::queue_and_deadlines::joint_queue_expired_explicit_deadline_rejects_cooldown_wakeup_handoff_and_releases_reservation().await;
}

#[tokio::test]
async fn acquire_and_switch_respect_caller_max_wait_ms() {
    admission_affinity::queue_and_deadlines::acquire_and_switch_respect_caller_max_wait_ms().await;
}

#[tokio::test]
async fn session_gate_zero_max_wait_fails_fast_without_default_60s_fallback() {
    admission_affinity::queue_and_deadlines::session_gate_zero_max_wait_fails_fast_without_default_60s_fallback().await;
}

#[tokio::test]
async fn ensure_fresh_snapshot_respects_request_max_wait_ms() {
    admission_affinity::queue_and_deadlines::ensure_fresh_snapshot_respects_request_max_wait_ms()
        .await;
}

#[tokio::test]
async fn mixed_pool_full_queue_wake_never_dispatches_across_native_model_families() {
    admission_affinity::queue_and_deadlines::mixed_pool_full_queue_wake_never_dispatches_across_native_model_families().await;
}

#[tokio::test]
async fn sticky_escape_does_not_ping_pong_when_all_peers_also_have_high_ttft() {
    admission_affinity::sticky_escape_and_quality::sticky_escape_does_not_ping_pong_when_all_peers_also_have_high_ttft().await;
}

#[tokio::test]
async fn sticky_escape_requires_min_samples_allows_healthy_peer_and_respects_session_cooldown() {
    admission_affinity::sticky_escape_and_quality::sticky_escape_requires_min_samples_allows_healthy_peer_and_respects_session_cooldown().await;
}

#[tokio::test]
async fn sticky_escape_error_rate_checks_peer_quality_and_hysteresis() {
    admission_affinity::sticky_escape_and_quality::sticky_escape_error_rate_checks_peer_quality_and_hysteresis().await;
}
