mod anti_avalanche;
mod cooldown_sink_and_probe_one;
mod fixtures;
mod gemini_pool_and_quota;
mod oauth_rotation;
mod poison_auth_and_fable;
mod queue_lease_and_idempotency;
mod ranking_and_swrr;
mod transient_ban_and_half_open;

#[tokio::test]
async fn active_strictly_beats_standby_even_with_lower_tier() {
    ranking_and_swrr::active_strictly_beats_standby_even_with_lower_tier().await;
}

#[tokio::test]
async fn strict_effective_weight_tier_descending_order() {
    ranking_and_swrr::strict_effective_weight_tier_descending_order().await;
}

#[tokio::test]
async fn member_weight_override_and_auto_7d_reset_tier() {
    ranking_and_swrr::member_weight_override_and_auto_7d_reset_tier().await;
}

#[tokio::test]
async fn live_7d_reset_telemetry_drives_auto_weight_tier_in_explain_acquire_and_live() {
    ranking_and_swrr::live_7d_reset_telemetry_drives_auto_weight_tier_in_explain_acquire_and_live()
        .await;
}

#[tokio::test]
async fn health_sub_buckets_order_healthy_before_soft_quota_before_sunk() {
    cooldown_sink_and_probe_one::health_sub_buckets_order_healthy_before_soft_quota_before_sunk()
        .await;
}

#[tokio::test]
async fn non_429_sink_lapses_after_recovery_window_while_429_sink_stays() {
    cooldown_sink_and_probe_one::non_429_sink_lapses_after_recovery_window_while_429_sink_stays()
        .await;
}

#[tokio::test]
async fn explicitly_scoped_429_cools_its_scope_without_sinking_the_node() {
    cooldown_sink_and_probe_one::explicitly_scoped_429_cools_its_scope_without_sinking_the_node()
        .await;
}

#[tokio::test]
async fn swrr_distributes_proportionally_by_sub_weight() {
    ranking_and_swrr::swrr_distributes_proportionally_by_sub_weight().await;
}

#[tokio::test]
async fn explain_dry_run_never_mutates_swrr_or_inflight() {
    ranking_and_swrr::explain_dry_run_never_mutates_swrr_or_inflight().await;
}

#[tokio::test]
async fn move_round_compensates_swrr_for_sticky_hits_and_clamps_overflow() {
    ranking_and_swrr::move_round_compensates_swrr_for_sticky_hits_and_clamps_overflow().await;
}

#[tokio::test]
async fn live_snapshot_attributes_session_queue_to_the_sticky_node_only() {
    ranking_and_swrr::live_snapshot_attributes_session_queue_to_the_sticky_node_only().await;
}

#[tokio::test]
async fn fill_ordered_and_balanced_intra_tier_strategies() {
    ranking_and_swrr::fill_ordered_and_balanced_intra_tier_strategies().await;
}

#[tokio::test]
async fn full_pool_bounded_queue_reincludes_spill_exclude_and_enforces_queue_max() {
    queue_lease_and_idempotency::full_pool_bounded_queue_reincludes_spill_exclude_and_enforces_queue_max().await;
}

#[tokio::test]
async fn queue_wake_rechecks_new_sessions_blocked() {
    queue_lease_and_idempotency::queue_wake_rechecks_new_sessions_blocked().await;
}

#[tokio::test]
async fn queue_wake_rechecks_host_memory_pressure() {
    queue_lease_and_idempotency::queue_wake_rechecks_host_memory_pressure().await;
}

#[tokio::test]
async fn single_node_and_pool_queue_wake_on_own_home_preserves_stood_in() {
    queue_lease_and_idempotency::single_node_and_pool_queue_wake_on_own_home_preserves_stood_in()
        .await;
}

#[tokio::test]
async fn max_rpm_enforced_within_60s_window() {
    ranking_and_swrr::max_rpm_enforced_within_60s_window().await;
}

#[tokio::test]
async fn telemetry_updates_in_place_without_bumping_config_version_and_honors_external_inflight() {
    ranking_and_swrr::telemetry_updates_in_place_without_bumping_config_version_and_honors_external_inflight().await;
}

#[tokio::test]
async fn request_faults_never_cool_or_sink_node() {
    cooldown_sink_and_probe_one::request_faults_never_cool_or_sink_node().await;
}

#[tokio::test]
async fn model_level_cooldown_only_blocks_failed_model_not_other_models() {
    cooldown_sink_and_probe_one::model_level_cooldown_only_blocks_failed_model_not_other_models()
        .await;
}

#[tokio::test]
async fn long_node_cooldown_and_permanent_ban_persist_to_delta_ring() {
    cooldown_sink_and_probe_one::long_node_cooldown_and_permanent_ban_persist_to_delta_ring().await;
}

#[tokio::test]
async fn poison_request_rollback_across_two_healthy_nodes_and_releases_session_gate() {
    poison_auth_and_fable::poison_request_rollback_across_two_healthy_nodes_and_releases_session_gate().await;
}

#[tokio::test]
async fn kernel_busy_never_contributes_to_two_node_503_poison_abort() {
    poison_auth_and_fable::kernel_busy_never_contributes_to_two_node_503_poison_abort().await;
}

#[tokio::test]
async fn dead_codex_credential_stays_out_across_restart_until_reimport() {
    cooldown_sink_and_probe_one::dead_codex_credential_stays_out_across_restart_until_reimport()
        .await;
}

#[tokio::test]
async fn all_cooled_probe_one_allows_single_soonest_probe_and_recovers_on_success() {
    cooldown_sink_and_probe_one::all_cooled_probe_one_allows_single_soonest_probe_and_recovers_on_success().await;
}

#[tokio::test]
async fn admin_unrest_clears_cooldown_sink_permanent_and_wakes_waiters() {
    cooldown_sink_and_probe_one::admin_unrest_clears_cooldown_sink_permanent_and_wakes_waiters()
        .await;
}

#[tokio::test]
async fn idempotency_cache_rejects_released_acquire_lease() {
    queue_lease_and_idempotency::idempotency_cache_rejects_released_acquire_lease().await;
}

#[tokio::test]
async fn idempotency_cache_rejects_released_switch_lease() {
    queue_lease_and_idempotency::idempotency_cache_rejects_released_switch_lease().await;
}

#[tokio::test]
async fn idempotency_cache_rejects_expired_lease_before_reaping() {
    queue_lease_and_idempotency::idempotency_cache_rejects_expired_lease_before_reaping().await;
}

#[tokio::test]
async fn idempotency_cache_returns_same_lease_for_same_request_and_attempt() {
    queue_lease_and_idempotency::idempotency_cache_returns_same_lease_for_same_request_and_attempt(
    )
    .await;
}

#[tokio::test]
async fn lease_ttl_expiration_releases_slot_and_session_gate_while_heartbeat_renews() {
    queue_lease_and_idempotency::lease_ttl_expiration_releases_slot_and_session_gate_while_heartbeat_renews().await;
}

#[tokio::test]
async fn controller_epoch_bootstrap_reaps_orphan_leases_and_session_gates() {
    queue_lease_and_idempotency::controller_epoch_bootstrap_reaps_orphan_leases_and_session_gates()
        .await;
}

#[tokio::test]
async fn overloaded_529_does_not_falsely_trigger_poison_abort() {
    poison_auth_and_fable::overloaded_529_does_not_falsely_trigger_poison_abort().await;
}

#[tokio::test]
async fn commit_is_idempotent_and_handles_unknown_lease() {
    queue_lease_and_idempotency::commit_is_idempotent_and_handles_unknown_lease().await;
}

#[tokio::test]
async fn hard_failure_before_commit_unbinds_stale_session_stick() {
    queue_lease_and_idempotency::hard_failure_before_commit_unbinds_stale_session_stick().await;
}

#[tokio::test]
async fn probe_one_failure_does_not_amplify_backoff_ladder() {
    cooldown_sink_and_probe_one::probe_one_failure_does_not_amplify_backoff_ladder().await;
}

#[test]
fn poison_normalize_strips_uuids_emails_reqids_timestamps_and_numbers() {
    poison_auth_and_fable::poison_normalize_strips_uuids_emails_reqids_timestamps_and_numbers();
}

#[tokio::test]
async fn poison_different_error_signatures_do_not_trigger_abort() {
    poison_auth_and_fable::poison_different_error_signatures_do_not_trigger_abort().await;
}

#[tokio::test]
async fn sink_429_multiple_nodes_ordered_by_sink_seq_and_cleared_on_ok() {
    cooldown_sink_and_probe_one::sink_429_multiple_nodes_ordered_by_sink_seq_and_cleared_on_ok()
        .await;
}

#[tokio::test]
async fn quota_headers_on_release_move_node_into_soft_quota_sub_bucket() {
    cooldown_sink_and_probe_one::quota_headers_on_release_move_node_into_soft_quota_sub_bucket()
        .await;
}

#[tokio::test]
async fn primary_session_cap_enforced_independently_of_subagents() {
    ranking_and_swrr::primary_session_cap_enforced_independently_of_subagents().await;
}

#[tokio::test]
async fn release_400_without_error_class_never_cools_node() {
    cooldown_sink_and_probe_one::release_400_without_error_class_never_cools_node().await;
}

#[tokio::test]
async fn aborted_timeout_and_request_fault_releases_keep_session_stick() {
    queue_lease_and_idempotency::aborted_timeout_and_request_fault_releases_keep_session_stick()
        .await;
}

#[tokio::test]
async fn request_protocol_failure_does_not_clear_an_existing_cooldown_or_amplify_it() {
    cooldown_sink_and_probe_one::request_protocol_failure_does_not_clear_an_existing_cooldown_or_amplify_it().await;
}

#[tokio::test]
async fn normal_healthy_traffic_resets_expired_node_cooldown_step_without_clearing_active_cooldown()
{
    cooldown_sink_and_probe_one::normal_healthy_traffic_resets_expired_node_cooldown_step_without_clearing_active_cooldown().await;
}

#[tokio::test]
async fn gemini_first_byte_timeouts_never_ban_cool_or_unschedule_the_account() {
    gemini_pool_and_quota::gemini_first_byte_timeouts_never_ban_cool_or_unschedule_the_account()
        .await;
}

#[tokio::test]
async fn pre_commit_timeout_steers_model_without_64_slot_node_lockdown_and_post_commit_timeout_is_noop()
 {
    cooldown_sink_and_probe_one::pre_commit_timeout_steers_model_without_64_slot_node_lockdown_and_post_commit_timeout_is_noop().await;
}

#[tokio::test]
async fn upstream_503_no_capacity_applies_short_model_overload_without_node_cooldown_or_ladder_ratchet()
 {
    cooldown_sink_and_probe_one::upstream_503_no_capacity_applies_short_model_overload_without_node_cooldown_or_ladder_ratchet().await;
}

#[tokio::test]
async fn pre_commit_timeouts_stay_model_scoped_while_healthy_committed_stream_is_in_flight_and_probe_skips_kernel_busy()
 {
    cooldown_sink_and_probe_one::pre_commit_timeouts_stay_model_scoped_while_healthy_committed_stream_is_in_flight_and_probe_skips_kernel_busy().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_commit_and_release_never_leaks_committed_in_flight_or_blocks_timeout_escalation()
 {
    cooldown_sink_and_probe_one::concurrent_commit_and_release_never_leaks_committed_in_flight_or_blocks_timeout_escalation().await;
}

#[tokio::test]
async fn gemini_quota_exhausted_cooldown_refuses_probe_one_until_expiry() {
    gemini_pool_and_quota::gemini_quota_exhausted_cooldown_refuses_probe_one_until_expiry().await;
}

#[tokio::test]
async fn global_restricted_band_sinks_tier9_below_tier8_and_manual_clock_recovers() {
    ranking_and_swrr::global_restricted_band_sinks_tier9_below_tier8_and_manual_clock_recovers()
        .await;
}

#[tokio::test]
async fn balanced_fill_cache_first_strict_priority_and_weight_invariants() {
    ranking_and_swrr::balanced_fill_cache_first_strict_priority_and_weight_invariants().await;
}

#[tokio::test]
async fn pool_admission_queue_priority_queue_max_cancel_relay_and_dynamic_retry_after() {
    queue_lease_and_idempotency::pool_admission_queue_priority_queue_max_cancel_relay_and_dynamic_retry_after().await;
}

#[tokio::test]
async fn probe_one_throttles_serial_retries_within_1s_and_allows_after_interval_or_recovery() {
    cooldown_sink_and_probe_one::probe_one_throttles_serial_retries_within_1s_and_allows_after_interval_or_recovery().await;
}

#[tokio::test]
async fn probe_one_switch_within_all_cooled_pool_is_throttled_within_1s() {
    cooldown_sink_and_probe_one::probe_one_switch_within_all_cooled_pool_is_throttled_within_1s()
        .await;
}

#[tokio::test]
async fn gemini_quota_exhausted_group_scope_isolates_3p_and_blocks_argon_and_probe_one() {
    gemini_pool_and_quota::gemini_quota_exhausted_group_scope_isolates_3p_and_blocks_argon_and_probe_one().await;
}

#[tokio::test]
async fn gemini_quota_exhausted_3p_group_scope_keeps_gemini_and_argon_routable() {
    gemini_pool_and_quota::gemini_quota_exhausted_3p_group_scope_keeps_gemini_and_argon_routable()
        .await;
}

#[tokio::test]
async fn gemini_health_429_without_delay_cools_only_group() {
    gemini_pool_and_quota::gemini_health_429_without_delay_cools_only_group().await;
}

#[tokio::test]
async fn gemini_business_403_requests_one_recheck_without_penalty() {
    gemini_pool_and_quota::gemini_business_403_requests_one_recheck_without_penalty().await;
}

#[tokio::test]
async fn gemini_health_explicit_403_survives_drain_and_hydration() {
    gemini_pool_and_quota::gemini_health_explicit_403_survives_drain_and_hydration().await;
}

#[tokio::test]
async fn gemini_unrest_keeps_operator_stop_until_explicit_enable() {
    gemini_pool_and_quota::gemini_unrest_keeps_operator_stop_until_explicit_enable().await;
}

#[tokio::test]
async fn gemini_explicit_reauth_outlives_inflight_success() {
    gemini_pool_and_quota::gemini_explicit_reauth_outlives_inflight_success().await;
}

#[tokio::test]
async fn gemini_health_conflict_escapes_sticky_slot() {
    gemini_pool_and_quota::gemini_health_conflict_escapes_sticky_slot().await;
}

#[tokio::test]
async fn gemini_health_queue_wakes_and_measures_both_modes() {
    gemini_pool_and_quota::gemini_health_queue_wakes_and_measures_both_modes().await;
}

#[tokio::test]
async fn gemini_host_quota_exhausted_cools_immediately_persists_and_populates_attempt_cooldown_until()
 {
    gemini_pool_and_quota::gemini_host_quota_exhausted_cools_immediately_persists_and_populates_attempt_cooldown_until().await;
}

#[tokio::test]
async fn gemini_transient_rate_limit_429_allows_probe_one_and_recovers_group_cooldown() {
    gemini_pool_and_quota::gemini_transient_rate_limit_429_allows_probe_one_and_recovers_group_cooldown().await;
}

#[tokio::test]
async fn cooldown_anti_regression_never_shortens_longer_quota_lock() {
    cooldown_sink_and_probe_one::cooldown_anti_regression_never_shortens_longer_quota_lock().await;
}

#[tokio::test]
async fn server5xx_zero_retry_after_bans_node_30s_while_transport_still_sinks_to_bucket_2() {
    cooldown_sink_and_probe_one::server5xx_zero_retry_after_bans_node_30s_while_transport_still_sinks_to_bucket_2().await;
}

#[tokio::test]
async fn gemini_live_snapshot_does_not_false_flag_quota_exhausted_at_95pct_and_idle_first_applies()
{
    gemini_pool_and_quota::gemini_live_snapshot_does_not_false_flag_quota_exhausted_at_95pct_and_idle_first_applies().await;
}

#[tokio::test]
async fn single_writer_telemetry_split_blocks_control_plane_clobber_and_preserves_legacy_default() {
    ranking_and_swrr::single_writer_telemetry_split_blocks_control_plane_clobber_and_preserves_legacy_default().await;
}

#[tokio::test]
async fn aborted_release_with_error_message_never_cools_or_sinks_node() {
    cooldown_sink_and_probe_one::aborted_release_with_error_message_never_cools_or_sinks_node()
        .await;
}

#[tokio::test]
async fn gemini_explicit_star_quota_exhausted_cools_entire_node_across_all_models_without_probe_or_failure_count()
 {
    gemini_pool_and_quota::gemini_explicit_star_quota_exhausted_cools_entire_node_across_all_models_without_probe_or_failure_count().await;
}

#[tokio::test]
async fn google_auth_dead_node_never_probes_and_evicts_sticky_sessions() {
    poison_auth_and_fable::google_auth_dead_node_never_probes_and_evicts_sticky_sessions().await;
}

#[tokio::test]
async fn auth_error_403_across_two_healthy_google_nodes_never_triggers_poison_abort_or_rollback() {
    poison_auth_and_fable::auth_error_403_across_two_healthy_google_nodes_never_triggers_poison_abort_or_rollback().await;
}

#[tokio::test]
async fn non_account_403_auth_error_across_two_healthy_nodes_triggers_poison_abort_and_rolls_back()
{
    poison_auth_and_fable::non_account_403_auth_error_across_two_healthy_nodes_triggers_poison_abort_and_rolls_back().await;
}

#[tokio::test]
async fn wording_only_ban_403_in_enforce_mode_never_triggers_poison_abort_or_rolls_back() {
    poison_auth_and_fable::wording_only_ban_403_in_enforce_mode_never_triggers_poison_abort_or_rolls_back().await;
}

#[tokio::test]
async fn sticky_hits_never_refund_swrr_to_last_picked_and_spread_fresh_sessions() {
    ranking_and_swrr::sticky_hits_never_refund_swrr_to_last_picked_and_spread_fresh_sessions()
        .await;
}

#[tokio::test]
async fn idle_sessions_leave_accounts_free_and_keep_their_home() {
    ranking_and_swrr::idle_sessions_leave_accounts_free_and_keep_their_home().await;
}

#[tokio::test]
async fn control_plane_oauth_revoked_recovers_via_telemetry_and_unrest_without_overriding_manual_disabled()
 {
    poison_auth_and_fable::control_plane_oauth_revoked_recovers_via_telemetry_and_unrest_without_overriding_manual_disabled().await;
}

#[tokio::test]
async fn fable_7d_oi_quota_exhausted_cools_only_fable_family_and_keeps_opus_sonnet_haiku_schedulable()
 {
    poison_auth_and_fable::fable_7d_oi_quota_exhausted_cools_only_fable_family_and_keeps_opus_sonnet_haiku_schedulable().await;
}

#[tokio::test]
async fn fable_429_scope_comes_from_signature_or_explicit_fable_alias_not_from_default() {
    poison_auth_and_fable::fable_429_scope_comes_from_signature_or_explicit_fable_alias_not_from_default().await;
}

#[tokio::test]
async fn fable_family_cooldown_is_cleared_by_a_later_successful_fable_request() {
    poison_auth_and_fable::fable_family_cooldown_is_cleared_by_a_later_successful_fable_request()
        .await;
}

#[tokio::test]
async fn verification_required_dataplane_lock_survives_control_plane_telemetry_overwrites() {
    poison_auth_and_fable::verification_required_dataplane_lock_survives_control_plane_telemetry_overwrites().await;
}

#[tokio::test]
async fn timeout_bans_node_30s_then_unbans_only_when_recovery_clear() {
    transient_ban_and_half_open::timeout_bans_node_30s_then_unbans_only_when_recovery_clear().await;
}

#[tokio::test]
async fn half_open_probe_admits_one_request_at_a_time_and_waits_1s_between_probes() {
    transient_ban_and_half_open::half_open_probe_admits_one_request_at_a_time_and_waits_1s_between_probes().await;
}

#[tokio::test]
async fn half_open_probe_failure_rebans_node_30s() {
    transient_ban_and_half_open::half_open_probe_failure_rebans_node_30s().await;
}

#[tokio::test]
async fn server5xx_ban_expiry_keeps_unavailable_while_cooldown_or_probe_pending() {
    transient_ban_and_half_open::server5xx_ban_expiry_keeps_unavailable_while_cooldown_or_probe_pending().await;
}

#[tokio::test]
async fn ban_expiry_with_user_action_recovery_stays_banned() {
    transient_ban_and_half_open::ban_expiry_with_user_action_recovery_stays_banned().await;
}

#[tokio::test]
async fn explain_reports_transient_ban_expiry_and_recovery_verdict() {
    transient_ban_and_half_open::explain_reports_transient_ban_expiry_and_recovery_verdict().await;
}

#[tokio::test]
async fn half_open_ban_is_released_by_sweep_once_another_success_clears_the_probe_finding() {
    transient_ban_and_half_open::half_open_ban_is_released_by_sweep_once_another_success_clears_the_probe_finding().await;
}

#[tokio::test]
async fn ban_expiry_in_off_mode_uses_scheduler_cooldown_fallback() {
    transient_ban_and_half_open::ban_expiry_in_off_mode_uses_scheduler_cooldown_fallback().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn half_open_probe_is_exclusive_under_concurrent_acquires() {
    transient_ban_and_half_open::half_open_probe_is_exclusive_under_concurrent_acquires().await;
}

#[tokio::test]
async fn fleet_breaker_downgraded_ban_signal_sinks_without_transient_ban() {
    transient_ban_and_half_open::fleet_breaker_downgraded_ban_signal_sinks_without_transient_ban()
        .await;
}

#[tokio::test]
async fn transient_ban_keeps_l1_session_and_l2_pins() {
    transient_ban_and_half_open::transient_ban_keeps_l1_session_and_l2_pins().await;
}

#[tokio::test]
async fn switch_after_transient_ban_keeps_other_sessions_pinned() {
    transient_ban_and_half_open::switch_after_transient_ban_keeps_other_sessions_pinned().await;
}

#[tokio::test]
async fn auth_error_releases_l1_session_pins_but_keeps_l2_device_binding() {
    transient_ban_and_half_open::auth_error_releases_l1_session_pins_but_keeps_l2_device_binding()
        .await;
}

#[tokio::test]
async fn balanced_swrr_rotates_despite_headroom_gap_and_breaks_equal_load_ties() {
    ranking_and_swrr::balanced_swrr_rotates_despite_headroom_gap_and_breaks_equal_load_ties().await;
}

#[tokio::test]
async fn headroom_never_crosses_weight_tier() {
    ranking_and_swrr::headroom_never_crosses_weight_tier().await;
}

#[tokio::test]
async fn strategies_precede_headroom_across_fill_cache_first_and_ordered() {
    ranking_and_swrr::strategies_precede_headroom_across_fill_cache_first_and_ordered().await;
}

#[tokio::test]
async fn fast_path_decays_expired_quota_before_ranking() {
    ranking_and_swrr::fast_path_decays_expired_quota_before_ranking().await;
}

#[tokio::test]
async fn selection_probe_budget_covers_each_distinct_candidate() {
    ranking_and_swrr::selection_probe_budget_covers_each_distinct_candidate().await;
}

#[tokio::test]
async fn explain_reports_probe_budget_used() {
    ranking_and_swrr::explain_reports_probe_budget_used().await;
}

#[tokio::test]
async fn explain_queue_kind_is_recovery_when_admitted_nodes_have_no_waitable_seat() {
    transient_ban_and_half_open::explain_queue_kind_is_recovery_when_admitted_nodes_have_no_waitable_seat().await;
}

#[tokio::test]
async fn transient_ban_in_switch_enters_recovery_wait_on_single_node_pool() {
    transient_ban_and_half_open::transient_ban_in_switch_enters_recovery_wait_on_single_node_pool()
        .await;
}

#[tokio::test]
async fn cooldown_beyond_recovery_window_waits_the_configured_queue_time() {
    transient_ban_and_half_open::cooldown_beyond_recovery_window_waits_the_configured_queue_time()
        .await;
}

#[tokio::test]
async fn gemini_20_capacity_5_concurrent_transient_errors_never_lock_pool_and_real_quota_still_cools()
 {
    gemini_pool_and_quota::gemini_20_capacity_5_concurrent_transient_errors_never_lock_pool_and_real_quota_still_cools().await;
}

#[tokio::test]
async fn gemini_idle_first_dispersion_and_continuing_node_keys() {
    gemini_pool_and_quota::gemini_idle_first_dispersion_and_continuing_node_keys().await;
}

#[tokio::test]
async fn gemini_20_concurrency_multi_round_mixed_queue_full_and_transient_429_no_leak_no_deadlock()
{
    gemini_pool_and_quota::gemini_20_concurrency_multi_round_mixed_queue_full_and_transient_429_no_leak_no_deadlock().await;
}

#[tokio::test]
async fn gemini_control_plane_dynamic_telemetry_applies_until_dataplane_reports() {
    gemini_pool_and_quota::gemini_control_plane_dynamic_telemetry_applies_until_dataplane_reports()
        .await;
}

#[tokio::test]
async fn gemini_control_plane_shared_quota_and_reset_7d_applies_until_dataplane_reports() {
    gemini_pool_and_quota::gemini_control_plane_shared_quota_and_reset_7d_applies_until_dataplane_reports()
        .await;
}

#[tokio::test]
async fn anti_avalanche_last_node_429_breaks_after_three_soft_sinks() {
    anti_avalanche::anti_avalanche_last_node_429_breaks_after_three_soft_sinks().await;
}

#[tokio::test]
async fn anti_avalanche_break_respects_node_scope_and_caps_retry_after() {
    anti_avalanche::anti_avalanche_break_respects_node_scope_and_caps_retry_after().await;
}

#[tokio::test]
async fn anti_avalanche_soft_sink_counter_resets_on_success() {
    anti_avalanche::anti_avalanche_soft_sink_counter_resets_on_success().await;
}

#[tokio::test]
async fn anti_avalanche_deterministic_429_still_cools_down_immediately() {
    anti_avalanche::anti_avalanche_deterministic_429_still_cools_down_immediately().await;
}

#[tokio::test]
async fn anti_avalanche_last_node_529_breaks_after_three_soft_sinks() {
    anti_avalanche::anti_avalanche_last_node_529_breaks_after_three_soft_sinks().await;
}

#[tokio::test]
async fn anti_avalanche_guard_inactive_with_a_healthy_peer() {
    anti_avalanche::anti_avalanche_guard_inactive_with_a_healthy_peer().await;
}

#[tokio::test]
async fn anti_avalanche_downgrades_a_wanted_cooldown_for_the_first_three_sinks() {
    anti_avalanche::anti_avalanche_downgrades_a_wanted_cooldown_for_the_first_three_sinks().await;
}

#[tokio::test]
async fn bounded_break_cooldown_is_recovery_waitable_not_pool_exhausted() {
    anti_avalanche::bounded_break_cooldown_is_recovery_waitable_not_pool_exhausted().await;
}

#[test]
fn auth_dead_from_an_attempt_started_before_rotation_does_not_lock() {
    oauth_rotation::auth_dead_from_an_attempt_started_before_rotation_does_not_lock();
}

#[test]
fn a_withheld_auth_dead_lock_still_applies_the_rest_of_the_update() {
    oauth_rotation::a_withheld_auth_dead_lock_still_applies_the_rest_of_the_update();
}

#[test]
fn auth_dead_from_an_attempt_started_at_or_after_rotation_locks() {
    oauth_rotation::auth_dead_from_an_attempt_started_at_or_after_rotation_locks();
}

#[test]
fn auth_dead_without_an_attempt_start_time_locks() {
    oauth_rotation::auth_dead_without_an_attempt_start_time_locks();
}

#[test]
fn auth_dead_without_a_reported_rotation_locks() {
    oauth_rotation::auth_dead_without_a_reported_rotation_locks();
}

#[test]
fn auth_dead_with_a_data_plane_rotation_time_locks() {
    oauth_rotation::auth_dead_with_a_data_plane_rotation_time_locks();
}

#[test]
fn auth_dead_with_a_rotation_time_in_the_future_locks() {
    oauth_rotation::auth_dead_with_a_rotation_time_in_the_future_locks();
}

#[test]
fn a_hard_reason_other_than_auth_dead_locks() {
    oauth_rotation::a_hard_reason_other_than_auth_dead_locks();
}

#[test]
fn a_control_plane_auth_dead_locks() {
    oauth_rotation::a_control_plane_auth_dead_locks();
}

#[test]
fn a_withheld_auth_dead_never_lifts_an_installed_lock() {
    oauth_rotation::a_withheld_auth_dead_never_lifts_an_installed_lock();
}

#[test]
fn auth_dead_on_the_current_credential_locks_while_a_stale_attempt_is_in_flight() {
    oauth_rotation::auth_dead_on_the_current_credential_locks_while_a_stale_attempt_is_in_flight();
}

#[tokio::test]
async fn release_401_from_a_lease_started_before_rotation_does_not_ban() {
    oauth_rotation::release_401_from_a_lease_started_before_rotation_does_not_ban().await;
}

#[tokio::test]
async fn release_401_from_a_lease_started_at_or_after_rotation_bans() {
    oauth_rotation::release_401_from_a_lease_started_at_or_after_rotation_bans().await;
}

#[tokio::test]
async fn release_401_without_a_reported_rotation_bans() {
    oauth_rotation::release_401_without_a_reported_rotation_bans().await;
}

#[tokio::test]
async fn release_401_on_the_current_credential_bans_while_a_stale_lease_is_in_flight() {
    oauth_rotation::release_401_on_the_current_credential_bans_while_a_stale_lease_is_in_flight()
        .await;
}

#[tokio::test]
async fn release_403_from_a_stale_lease_still_bans() {
    oauth_rotation::release_403_from_a_stale_lease_still_bans().await;
}

#[tokio::test]
async fn gemini_host_c_class_stepped_backoff_and_ab_quarantine_skips_recheck() {
    gemini_pool_and_quota::gemini_host_c_class_stepped_backoff_and_ab_quarantine_skips_recheck()
        .await;
}

#[tokio::test]
async fn gemini_host_fleet_breaker_suppresses_quarantine_and_applies_short_transient_cooldown() {
    gemini_pool_and_quota::gemini_host_fleet_breaker_suppresses_quarantine_and_applies_short_transient_cooldown()
        .await;
}

#[tokio::test]
async fn gemini_host_unbrick_via_credential_replaced_unrest_and_generation_change() {
    gemini_pool_and_quota::gemini_host_unbrick_via_credential_replaced_unrest_and_generation_change()
        .await;
}

#[tokio::test]
async fn gemini_host_429_529_model_scoped_and_c_class_anti_avalanche_and_no_recheck() {
    gemini_pool_and_quota::gemini_host_429_529_model_scoped_and_c_class_anti_avalanche_and_no_recheck()
        .await;
}

#[tokio::test]
async fn c_class_soft_failure_skips_quality_penalty_and_probe_one_skips_fb_streak() {
    gemini_pool_and_quota::c_class_soft_failure_skips_quality_penalty_and_probe_one_skips_fb_streak()
        .await;
}

#[tokio::test]
async fn gemini_host_ban_suspected_cooldown_cleared_by_observe_health_200() {
    gemini_pool_and_quota::gemini_host_ban_suspected_cooldown_cleared_by_observe_health_200().await;
}

#[tokio::test]
async fn gemini_host_observe_health_200_recovers_while_fleet_breaker_tripped() {
    gemini_pool_and_quota::gemini_host_observe_health_200_recovers_while_fleet_breaker_tripped()
        .await;
}

#[tokio::test]
async fn hot_added_node_seeds_swrr_to_peer_median_and_rotates_evenly_despite_occupied_seats() {
    ranking_and_swrr::hot_added_node_seeds_swrr_to_peer_median_and_rotates_evenly_despite_occupied_seats().await;
}

#[tokio::test]
async fn v2_s3_gemini_health_group_429_sets_cold_inspect_and_blocks_acquire() {
    gemini_pool_and_quota::v2_s3_gemini_health_group_429_sets_cold_inspect_and_blocks_acquire()
        .await;
}
