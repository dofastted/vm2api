//! End-to-End Integration Tests for Rust Google AI Plan (`pi` protocol / Google Interactions):
//! - Standalone public access point (`/v1/google-ai-plan/*`, `/v1beta/interactions:createPerUserQuota`)
//! - Multi-protocol translation (Anthropic Messages, OpenAI Chat, OpenAI Responses, Gemini, native Interactions)
//! - Per-account dual-transport switching (`google_ai_plan` vs `craggemini`) & same-account `auto_fallback`
//! - Native Rust panel management APIs (`/api/panel/gemini/google-ai-plan/*`) + admin auth + secret masking

mod google_ai_plan;

#[tokio::test]
async fn standalone_access_point_panel_api_and_dual_transport_auto_fallback_e2e() {
    google_ai_plan::access_point_and_fallback::standalone_access_point_panel_api_and_dual_transport_auto_fallback_e2e().await;
}

#[tokio::test]
async fn regression_ssot_routing_overlay_protocols_errors_and_truncation_e2e() {
    google_ai_plan::routing_overlay_and_truncation::regression_ssot_routing_overlay_protocols_errors_and_truncation_e2e().await;
}

#[tokio::test]
async fn shared_account_overlay_proxy_and_key_authz_regressions_e2e() {
    google_ai_plan::shared_account_proxy_and_authz::shared_account_overlay_proxy_and_key_authz_regressions_e2e().await;
}

#[tokio::test]
async fn native_gap_interactions_enforces_precommit_deadline_on_non_streaming_drip_without_cutting_committed_stream()
 {
    google_ai_plan::precommit_deadlines_and_billing::native_gap_interactions_enforces_precommit_deadline_on_non_streaming_drip_without_cutting_committed_stream().await;
}

#[tokio::test]
async fn native_gap_non_streaming_slow_billing_respects_deadline_releases_permit_and_finishes_billing()
 {
    google_ai_plan::precommit_deadlines_and_billing::native_gap_non_streaming_slow_billing_respects_deadline_releases_permit_and_finishes_billing().await;
}

#[tokio::test]
async fn native_gap_pre_commit_deadline_bounds_slow_auth_and_slow_concurrency_permit() {
    google_ai_plan::precommit_deadlines_and_billing::native_gap_pre_commit_deadline_bounds_slow_auth_and_slow_concurrency_permit().await;
}

#[tokio::test]
async fn strict_pool_google_ai_plan_exhausted_returns_actionable_hint_with_boundaries() {
    google_ai_plan::strict_pools_and_custom_groups::strict_pool_google_ai_plan_exhausted_returns_actionable_hint_with_boundaries().await;
}

#[cfg(unix)]
#[tokio::test]
async fn audio_transcriptions_route_through_gemini_with_auth_scope_billing_and_guards_e2e() {
    google_ai_plan::audio_transcriptions::audio_transcriptions_route_through_gemini_with_auth_scope_billing_and_guards_e2e().await;
}

#[tokio::test]
async fn standalone_accounts_join_custom_gemini_pools() {
    google_ai_plan::strict_pools_and_custom_groups::standalone_accounts_join_custom_gemini_pools()
        .await;
}
