//! `environmentView(value, opts)` (routes.mjs:1201-1700) and the proxy resolution it uses
//! (`proxyRecordFor` / `proxyFor` / `inventoryProxyUrl`, :1726-1888).

use crate::collab::{EnvCatalog, ProfileSanitizer, ProxyLookup, ProxyPoolView, SchedulerView};
use crate::error::PanelError;
use crate::inventory::normalize_owner_id;
use crate::jsv::{self, num_or0, number, safe_int, to_js_string, trim, truthy};
use crate::panel::valid_id;
use crate::prefs::{
    normalize_subscription_account_key, resolve_effective_subscription_expiry,
    resolve_effective_telemetry, safe_google_appeal_url, safe_google_validation_url,
    summarize_auto_stop,
};
use crate::view::{account_view, crag_license_view, gemini_email_of, items, model_name, text};
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use std::sync::LazyLock;

pub const STATES: &[&str] = &[
    "unverified",
    "authorizing",
    "authorized",
    "reauth_required",
    "disabled",
];
pub const MAX_CONCURRENCY: i64 = 64;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collab::ModelProjection;
    use serde_json::json;

    struct ViewDefaults;

    impl EnvCatalog for ViewDefaults {
        fn project_models(&self, _: &Value) -> ModelProjection {
            ModelProjection::default()
        }

        fn quota_status(&self, _: Option<&Value>, _: &[String], _: i64) -> Value {
            Value::Null
        }
    }

    impl ProfileSanitizer for ViewDefaults {
        fn sanitize(&self, _: &Value) -> Option<Value> {
            None
        }
    }

    #[test]
    fn unbound_disabled_environment_still_checks_host_and_expected_ids() {
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 0);
        opts.live_node = json!({
            "schedulable": true,
            "health_verdict": {"gemini": {"status": "reauth_required"}}
        });
        let mut env = json!({"id":"env-01", "auth_state":"disabled", "proxy_id":null});
        let view = environment_view(&env, &opts).unwrap();
        assert_eq!(view["auth_state"], "disabled");
        assert_eq!(view["schedulable"], false);
        assert_eq!(view["proxy_ready"], false);
        for invalid in [
            json!({"id":"env-01", "auth_state":"authorized", "proxy_id":null}),
            json!({"id":"env-01", "auth_state":"authorized"}),
            json!({"id":"bad id", "auth_state":"disabled", "proxy_id":null}),
            json!({"id":"env-01", "auth_state":"unknown", "proxy_id":"px-1"}),
            json!({"id":"env-01", "auth_state":"disabled", "proxy_id":"bad id"}),
            json!({"id":"env-01", "auth_state":"disabled", "proxy_id":false}),
        ] {
            assert_eq!(
                environment_view(&invalid, &opts),
                Err(PanelError::protocol())
            );
        }
        opts.proxy_id = Some("px-1");
        assert_eq!(environment_view(&env, &opts), Err(PanelError::protocol()));
        env["proxy_id"] = json!("px-2");
        assert_eq!(environment_view(&env, &opts), Err(PanelError::protocol()));
    }

    #[test]
    fn disabled_env_with_remediation_reason_pref_never_falls_back_to_manual_off() {
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 0);
        opts.slot_pref = Some(json!({
            "schedulable": false,
            "remediation_reason": "account_banned"
        }));
        let env = json!({"id":"env-ban", "auth_state":"disabled", "proxy_id":null});
        let view = environment_view(&env, &opts).unwrap();
        assert_eq!(view["schedulable"], false);
        assert_eq!(view["unschedulable_reason"], "permanent_ban");
        assert_eq!(view["google_account_status"], "banned");
        assert_eq!(view["recommended_action"], "replace_banned");

        opts.slot_pref = Some(json!({
            "schedulable": false,
            "remediation_reason": "location_unsupported"
        }));
        let env_loc = json!({"id":"env-loc", "auth_state":"authorized", "proxy_id":"px-1"});
        let view_loc = environment_view(&env_loc, &opts).unwrap();
        assert_eq!(view_loc["unschedulable_reason"], "location_unsupported");
        assert_eq!(view_loc["google_account_status"], "location_unsupported");
        assert_eq!(view_loc["recommended_action"], "rebind_proxy");
    }

    #[test]
    fn environment_without_models_or_oauth_grant_asks_for_a_new_login() {
        let opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 0);
        let shell = json!({
            "id": "env-shell", "auth_state": "disabled", "proxy_id": null, "models_discovered": false,
            "account": { "usage_probe_error": { "code": "gemini_oauth_required" } }
        });
        let reason =
            |env: &Value| environment_view(env, &opts).unwrap()["unschedulable_reason"].clone();
        assert_eq!(reason(&shell), "reauth_required");
        for (pointer, value) in [
            ("/models_discovered", json!(true)),
            (
                "/account/usage_probe_error/code",
                json!("gemini_host_timeout"),
            ),
        ] {
            let mut other = shell.clone();
            *other.pointer_mut(pointer).unwrap() = value;
            assert_ne!(reason(&other), "reauth_required", "{pointer}");
        }
        let mut onboarding = shell.clone();
        onboarding["onboarding"] = json!({ "status": "running" });
        assert_ne!(reason(&onboarding), "reauth_required");
    }

    #[test]
    fn lifetime_usage_merges_current_lifecycle_archive_and_retained_logs() {
        let env = json!({"id": "env-01", "proxy_id": "proxy-01", "auth_state": "authorized"});
        let archive = [
            (
                "env-01".into(),
                json!({"total_cost": 4, "total_tokens": 40}),
            ),
            (
                "gemini:slot:env-01".into(),
                json!({"total_cost": 8, "total_tokens": 80}),
            ),
            (
                "gemini:credential".into(),
                json!({"total_cost": 16, "total_tokens": 160}),
            ),
        ];
        let retained = json!({"total_cost": 2, "total_tokens": 20, "requests": 7});
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 0);
        opts.lifetime_accounts = Some(&archive);
        opts.usage = retained.clone();
        for (lifecycle, expected) in [
            (
                json!({"credential_key": "gemini:credential", "total_cost": 6, "actual_cost": 3, "total_tokens": 30, "requests": 5}),
                json!({"cost": 28, "tokens": 280, "requests": 7}),
            ),
            (
                json!({"credential_key": "gemini:credential"}),
                json!({"cost": 28, "tokens": 280, "requests": 7}),
            ),
            (
                json!({"credential_key": "gemini:slot:env-01"}),
                json!({"cost": 12, "tokens": 120, "requests": 7}),
            ),
            (
                Value::Null,
                json!({"cost": 12, "tokens": 120, "requests": 7}),
            ),
        ] {
            opts.credential_lifecycle = Some(lifecycle);
            assert_eq!(
                environment_view(&env, &opts).unwrap()["lifetime_usage"],
                expected
            );
        }
        // The environment changed tenants: neither archive nor retained logs are the new one's.
        opts.billing_restarted = true;
        for (lifecycle, expected) in [
            (Value::Null, json!({"cost": 0, "tokens": 0, "requests": 0})),
            (
                json!({"credential_key": "gemini:credential", "total_cost": 1, "total_tokens": 10, "requests": 2}),
                json!({"cost": 1, "tokens": 10, "requests": 2}),
            ),
        ] {
            opts.credential_lifecycle = Some(lifecycle);
            assert_eq!(
                environment_view(&env, &opts).unwrap()["lifetime_usage"],
                expected
            );
        }
        opts.billing_restarted = false;
        opts.lifetime_accounts = None;
        opts.credential_lifecycle = Some(json!({}));
        assert_eq!(
            environment_view(&env, &opts).unwrap()["lifetime_usage"],
            json!({"cost": 2, "tokens": 20, "requests": 7})
        );
        opts.usage = Value::Null;
        assert_eq!(
            environment_view(&env, &opts).unwrap()["lifetime_usage"],
            json!({"cost": 0, "tokens": 0, "requests": 0})
        );
        opts.credential_lifecycle = None;
        assert!(
            environment_view(&env, &opts)
                .unwrap()
                .get("lifetime_usage")
                .is_none()
        );
    }

    #[test]
    fn lifetime_usage_keeps_archive_when_current_lifecycle_is_smaller() {
        let env = json!({"id": "env-02", "proxy_id": "proxy-02", "auth_state": "authorized"});
        let archive = [(
            "gemini:credential".into(),
            json!({"total_cost": 80, "total_tokens": 800}),
        )];
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 0);
        opts.lifetime_accounts = Some(&archive);
        opts.usage = json!({"total_cost": 7, "total_tokens": 70, "requests": 11});
        opts.credential_lifecycle = Some(json!({
            "credential_key": "gemini:credential",
            "requests": 5,
            "total_cost": 12,
            "actual_cost": 9,
            "total_tokens": 90
        }));

        assert_eq!(
            environment_view(&env, &opts).unwrap()["lifetime_usage"],
            json!({"cost": 80, "tokens": 800, "requests": 11})
        );
    }

    #[test]
    fn effective_max_concurrency_uses_live_node_and_feeds_saturation() {
        let oauth_env = json!({
            "id": "gemini-oauth-1",
            "proxy_id": "proxy-01",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models_discovered": true,
            "models": ["gemini-4-neon"]
        });
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 1_000_000);
        opts.inflight = Some(json!(1));
        opts.live_node = json!({
            "effective_max_concurrency": 20,
            "max_concurrency": 20,
            "in_flight": 1,
            "restrict_reasons": [],
            "source": "rust-live"
        });
        let oauth_view = environment_view(&oauth_env, &opts).unwrap();
        assert_eq!(oauth_view["effective_max_concurrency"], json!(20));
        assert!(oauth_view.get("max_concurrency").is_none());
        assert_eq!(oauth_view["inflight"], json!(1));
        assert_eq!(oauth_view["restricted"], json!(false));

        let clamped_env = json!({
            "id": "gemini-oauth-2",
            "proxy_id": "proxy-01",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "max_concurrency": 20,
            "models_discovered": true,
            "models": ["gemini-4-neon"]
        });
        opts.inflight = Some(json!(4));
        opts.live_node = json!({
            "effective_max_concurrency": 4,
            "max_concurrency": 20,
            "in_flight": 4,
            "restrict_reasons": ["seats_full"],
            "source": "rust-live"
        });
        let clamped_view = environment_view(&clamped_env, &opts).unwrap();
        assert_eq!(clamped_view["max_concurrency"], json!(20));
        assert_eq!(clamped_view["effective_max_concurrency"], json!(4));
        assert_eq!(clamped_view["restricted"], json!(true));
        assert_eq!(
            clamped_view["restrict_reasons"],
            json!(["concurrency_full"])
        );

        opts.inflight = None;
        opts.live_node = Value::Null;
        let fallback_view = environment_view(&clamped_env, &opts).unwrap();
        assert_eq!(fallback_view["effective_max_concurrency"], json!(20));

        let bare_view = environment_view(&oauth_env, &opts).unwrap();
        assert!(bare_view.get("effective_max_concurrency").is_none());
    }

    #[test]
    fn live_unschedulable_verification_lock_propagates_url_and_overrides_stale_eligible() {
        let verify_url = "https://accounts.google.com/signin/continue?sarp=1&scc=1&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini&plt=AKgnsbt7_xyz-123";
        let env = json!({
            "id": "gemini-verify-live",
            "proxy_id": "proxy-01",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models_discovered": true,
            "models": ["gemini-4-neon"],
            "account": {
                "state": "ok",
                "eligibility": "eligible",
                "checked_at": "2026-12-17T01:00:00.000Z"
            },
            "last_inference": {
                "state": "completed",
                "finished_at": "2026-12-17T02:00:00.000Z"
            }
        });
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 1_765_944_000_000);
        opts.live_node = json!({"schedulable":false,"health_verdict":{"gemini":{"status":"restricted","reason":"VALIDATION_REQUIRED","action_url":verify_url}}});
        let view = environment_view(&env, &opts).unwrap();
        assert_eq!(view["google_account_status"], "restricted");
        assert_eq!(view["unschedulable_reason"], "VALIDATION_REQUIRED");
        assert_eq!(view["validation_url"], json!(verify_url));
        assert_eq!(view["schedulable"], false);
    }

    #[test]
    fn gemini_envview_preserves_banned_and_verify_from_health_verdict_credential() {
        let env = json!({
            "id": "gemini-ban-1",
            "proxy_id": "proxy-01",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models_discovered": true,
            "models": ["gemini-2.5-pro"]
        });
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 1_765_944_000_000);
        opts.live_node = json!({
            "schedulable": false,
            "availability_state": "unavailable",
            "unschedulable_reason": "permanent_ban",
            "health_verdict": {
                "credential": { "kind": "banned" },
                "gemini": { "status": "reauth_required", "reason": "reauth_required" }
            }
        });
        let view = environment_view(&env, &opts).unwrap();
        assert_eq!(view["google_account_status"], "banned");
        assert_eq!(view["status"], "banned");
        assert_eq!(view["unschedulable_reason"], "permanent_ban");
        assert_eq!(view["schedule_disabled_reason"], "permanent_ban");
        assert_eq!(view["unavailable_reasons"], json!(["permanent_ban"]));
        assert_eq!(view["schedulable"], false);

        opts.live_node = json!({
            "schedulable": false,
            "availability_state": "unavailable",
            "unschedulable_reason": "verification_required",
            "health_verdict": {
                "credential": { "kind": "needs_user_action", "action": "verify_account" },
                "gemini": { "status": "reauth_required", "reason": "reauth_required" }
            }
        });
        let verify_view = environment_view(&env, &opts).unwrap();
        assert_eq!(
            verify_view["google_account_status"],
            "verification_required"
        );
        assert_eq!(verify_view["status"], "verification_required");
        assert_eq!(verify_view["unschedulable_reason"], "verification_required");
        assert_eq!(
            verify_view["unavailable_reasons"],
            json!(["verification_required"])
        );
    }

    #[test]
    fn gemini_envview_auto_schedule_level_reads_live_weight_tier_and_falls_back_to_weekly_reset() {
        let now: i64 = 1_800_000_000_000;
        let iso = |delta_ms: f64| -> String { crate::jsv::iso(now as f64 + delta_ms).unwrap() };
        let env = json!({
            "id": "gemini-auto-1",
            "proxy_id": "proxy-01",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models_discovered": true,
            "models": ["gemini-3-flash"],
            "account": {
                "state": "ok",
                "quota_groups": [{
                    "name": "gemini",
                    "windows": [
                        { "id": "gemini-5h", "period": "5h", "remaining_fraction": 0.9, "reset_at": iso(2.0 * 3_600_000.0) },
                        { "id": "gemini-weekly", "period": "weekly", "remaining_fraction": 0.5, "reset_at": iso(3.2 * 86_400_000.0) }
                    ]
                }]
            }
        });
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, now);
        opts.slot_pref = Some(json!({ "schedule_level": 5, "schedule_level_mode": "auto" }));
        opts.live_node = json!({
            "weight_tier": 6,
            "session_queue_depth": 2,
            "recent_rpm": 14,
            "active_sessions": 3,
            "model_cooldowns": [{ "model_scope": "model:gemini-3-pro", "reason": "rate_limit_429", "cooldown_until_ms": now + 60_000, "cooldown_left_ms": 60_000 }],
            "source": "rust-live"
        });
        let live_view = environment_view(&env, &opts).unwrap();
        // Fresh weekly reset (3.2d -> P4) takes precedence over stale live_node weight_tier (6).
        assert_eq!(live_view["schedule_level"], json!(4));
        assert_eq!(live_view["schedule_level_mode"], json!("auto"));
        assert_eq!(live_view["queue_depth"], json!(2));
        assert_eq!(live_view["rpm"], json!(14));
        assert_eq!(live_view["active_sessions"], json!(3));
        assert_eq!(live_view["model_cooldowns"].as_array().unwrap().len(), 1);

        // When env lacks quota reset timestamps, fall back to live_node.weight_tier (6).
        let env_no_quota = json!({
            "id": "gemini-auto-noquota",
            "proxy_id": "proxy-01",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "models_discovered": true,
            "models": ["gemini-3-flash"],
            "account": { "state": "ok" }
        });
        let live_fallback_view = environment_view(&env_no_quota, &opts).unwrap();
        assert_eq!(live_fallback_view["schedule_level"], json!(6));
        assert_eq!(live_fallback_view["schedule_level_mode"], json!("auto"));

        // Without live_node, fallback computes weekly auto tier: 3.2d -> full_days = 3 -> P4.
        opts.live_node = Value::Null;
        let fallback_view = environment_view(&env, &opts).unwrap();
        assert_eq!(fallback_view["schedule_level"], json!(4));
        assert_eq!(fallback_view["schedule_level_mode"], json!("auto"));

        // Raw manual pref (schedule_level without schedule_level_mode) is respected as manual.
        opts.slot_pref = Some(json!({ "schedule_level": 8 }));
        let raw_manual_view = environment_view(&env, &opts).unwrap();
        assert_eq!(raw_manual_view["schedule_level"], json!(8));
        assert_eq!(raw_manual_view["schedule_level_mode"], json!("manual"));

        // Manual override stays manual regardless of live_node.
        opts.slot_pref = Some(json!({ "schedule_level": 9, "schedule_level_mode": "manual" }));
        opts.live_node = json!({ "weight_tier": 2 });
        let manual_view = environment_view(&env, &opts).unwrap();
        assert_eq!(manual_view["schedule_level"], json!(9));
        assert_eq!(manual_view["schedule_level_mode"], json!("manual"));
    }

    #[test]
    fn disabled_env_preserves_terminal_reasons_by_priority_without_collapsing_to_model_test_pending()
     {
        // Case 1: auth_state == "disabled", models not discovered, live_node has initializing/model_test_pending
        // alongside terminal reasons in health_verdict / credential_health / account_health / remediation.
        let cases: &[(&str, Value, Value, &str)] = &[
            (
                "health_verdict account_banned",
                json!({"id": "env-ban", "auth_state": "disabled", "proxy_id": null, "models_discovered": false}),
                json!({
                    "schedulable": false,
                    "unschedulable_reason": "model_test_pending",
                    "health_verdict": {
                        "gemini": { "status": "initializing", "reason": "model_test_pending" },
                        "findings": [{ "code": "account_banned" }]
                    }
                }),
                "permanent_ban",
            ),
            (
                "credential_health tos_violation",
                json!({"id": "env-tos", "auth_state": "disabled", "proxy_id": null, "models_discovered": false}),
                json!({
                    "schedulable": false,
                    "health_verdict": { "gemini": { "status": "initializing", "reason": "model_test_pending" } },
                    "credential_health": { "code": "tos_violation" }
                }),
                "permanent_ban",
            ),
            (
                "account_health account_ineligible",
                json!({"id": "env-inelig", "auth_state": "disabled", "proxy_id": null, "models_discovered": false}),
                json!({
                    "schedulable": false,
                    "health_verdict": { "gemini": { "status": "initializing", "reason": "model_test_pending" } },
                    "account_health": { "reason": "account_ineligible" }
                }),
                "account_ineligible",
            ),
            (
                "remediation verify_account",
                json!({
                    "id": "env-verify",
                    "auth_state": "disabled",
                    "proxy_id": null,
                    "models_discovered": false,
                    "remediation": { "reason_code": "verify_account" }
                }),
                json!({
                    "schedulable": false,
                    "health_verdict": { "gemini": { "status": "initializing", "reason": "model_test_pending" } }
                }),
                "verification_required",
            ),
            (
                "remediation oauth_reauth_required",
                json!({
                    "id": "env-reauth",
                    "auth_state": "disabled",
                    "proxy_id": null,
                    "models_discovered": false,
                    "remediation": { "reason_code": "oauth_reauth_required" }
                }),
                json!({
                    "schedulable": false,
                    "health_verdict": { "gemini": { "status": "initializing", "reason": "model_test_pending" } }
                }),
                "reauth_required",
            ),
            (
                "priority: permanent_ban > account_ineligible > verification_required > reauth_required > gemini_proxy_unavailable > model_test_pending",
                json!({
                    "id": "env-prio-1",
                    "auth_state": "disabled",
                    "proxy_id": null,
                    "remediation": { "reason_code": "reauth" }
                }),
                json!({
                    "schedulable": false,
                    "unschedulable_reason": "model_test_pending",
                    "unavailable_reasons": ["gemini_proxy_unavailable", "verification_required", "account_ineligible", "permanent_ban"],
                    "health_verdict": { "gemini": { "status": "initializing", "reason": "model_test_pending", "runtime_fault": "gemini_proxy_unavailable" } }
                }),
                "permanent_ban",
            ),
            (
                "priority: account_ineligible > verification_required > reauth_required",
                json!({"id": "env-prio-2", "auth_state": "disabled", "proxy_id": null}),
                json!({
                    "schedulable": false,
                    "unavailable_reasons": ["reauth_required", "verification_required", "account_ineligible"]
                }),
                "account_ineligible",
            ),
            (
                "priority: verification_required > reauth_required > gemini_proxy_unavailable",
                json!({"id": "env-prio-3", "auth_state": "disabled", "proxy_id": null}),
                json!({
                    "schedulable": false,
                    "unavailable_reasons": ["gemini_proxy_unavailable", "reauth", "verify_account"]
                }),
                "verification_required",
            ),
            (
                "priority: reauth_required > gemini_proxy_unavailable > model_test_pending",
                json!({"id": "env-prio-4", "auth_state": "disabled", "proxy_id": null}),
                json!({
                    "schedulable": false,
                    "unavailable_reasons": ["model_test_pending", "gemini_proxy_unavailable", "oauth_reauth_required"]
                }),
                "reauth_required",
            ),
            (
                "priority: gemini_proxy_unavailable > model_test_pending",
                json!({"id": "env-prio-5", "auth_state": "authorized", "proxy_id": "px-1", "models_discovered": false}),
                json!({
                    "schedulable": false,
                    "health_verdict": { "gemini": { "status": "initializing", "reason": "model_test_pending", "runtime_fault": "gemini_proxy_unavailable" } }
                }),
                "gemini_proxy_unavailable",
            ),
            (
                "historical capacity/overloaded with last_test gemini_account_suspended",
                json!({"id": "env-hist-susp", "auth_state": "disabled", "proxy_id": null, "models_discovered": false}),
                json!({
                    "schedulable": false,
                    "health_verdict": {
                        "gemini": {
                            "status": "initializing",
                            "reason": "model_test_pending",
                            "last_test": { "model": "gemini-4-neon", "http_status": 403, "reason": "gemini_account_suspended" }
                        }
                    }
                }),
                "permanent_ban",
            ),
            (
                "historical capacity/overloaded with last_test TOS_VIOLATION",
                json!({"id": "env-hist-tos", "auth_state": "disabled", "proxy_id": null, "models_discovered": false}),
                json!({
                    "schedulable": false,
                    "health_verdict": {
                        "gemini": {
                            "status": "initializing",
                            "reason": "model_test_pending",
                            "last_test": { "model": "gemini-helium", "http_status": 403, "reason": "TOS_VIOLATION" }
                        }
                    }
                }),
                "permanent_ban",
            ),
        ];

        for (label, env, live_node, expected) in cases {
            let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 1_800_000_000_000);
            opts.live_node = live_node.clone();
            let view = environment_view(env, &opts).unwrap();
            assert_eq!(view["unschedulable_reason"], *expected, "case={label}");
            assert_eq!(view["disabled_reason"], *expected, "case={label}");
            assert_eq!(
                view["unavailable_reasons"],
                json!([*expected]),
                "case={label}"
            );
        }
    }

    struct StaticProxyPool {
        rows: Vec<Value>,
    }

    impl ProxyPoolView for StaticProxyPool {
        fn proxies(&self, _owner: Option<&str>) -> Vec<Value> {
            self.rows.clone()
        }

        fn with_auth(&self, id: &str) -> Option<Value> {
            self.rows
                .iter()
                .find(|r| r.get("id").and_then(Value::as_str) == Some(id))
                .cloned()
        }
    }

    #[test]
    fn recommended_action_and_proxy_risk_flags_align_with_afo_claudify() {
        let pool = StaticProxyPool {
            rows: vec![
                json!({
                    "id": "px-dc",
                    "enabled": true,
                    "status": "ok",
                    "url": "http://198.51.100.10:8080",
                    "geo_ip": "198.51.100.10",
                    "geo_isp": "Cogent Communications"
                }),
                json!({
                    "id": "px-dc-peer",
                    "enabled": true,
                    "status": "ok",
                    "url": "http://198.51.100.25:8080",
                    "geo_ip": "198.51.100.25",
                    "geo_isp": "Comcast Cable"
                }),
                json!({
                    "id": "px-clean",
                    "enabled": true,
                    "status": "ok",
                    "url": "http://203.0.113.5:8080",
                    "geo_ip": "203.0.113.5",
                    "geo_isp": "Comcast Cable"
                }),
            ],
        };

        // shared_slash24_env_ids detects active envs sharing 198.51.100.0/24 and ignores disabled envs.
        let envs = vec![
            json!({"id": "e1", "auth_state": "authorized", "proxy_id": "px-dc"}),
            json!({"id": "e2", "auth_state": "authorized", "proxy_id": "px-dc-peer"}),
            json!({"id": "e3", "auth_state": "authorized", "proxy_id": "px-clean"}),
            json!({"id": "e4", "auth_state": "disabled", "proxy_id": "px-clean"}),
        ];
        let shared = shared_slash24_env_ids(&envs, &pool, |_| None);
        assert!(shared.contains("e1"));
        assert!(shared.contains("e2"));
        assert!(!shared.contains("e3"));
        assert!(!shared.contains("e4"));

        // verification_required + proxy risk flags -> rebind_proxy_first
        let env_verify_risky = json!({"id": "e1", "auth_state": "authorized", "proxy_id": "px-dc"});
        let mut opts = EnvViewInput::bare(&ViewDefaults, &ViewDefaults, 1_800_000_000_000);
        opts.proxy_pool = Some(&pool);
        opts.shared_slash24 = true;
        opts.live_node = json!({
            "schedulable": false,
            "health_verdict": { "credential": { "kind": "needs_user_action", "action": "verify_account" } }
        });
        let view = environment_view(&env_verify_risky, &opts).unwrap();
        assert_eq!(
            view["proxy_risk_flags"],
            json!(["shared_slash24", "high_risk_isp"])
        );
        assert_eq!(view["recommended_action"], "rebind_proxy_first");

        // verification_required + clean proxy -> verify
        let env_verify_clean =
            json!({"id": "e3", "auth_state": "authorized", "proxy_id": "px-clean"});
        opts.shared_slash24 = false;
        let view = environment_view(&env_verify_clean, &opts).unwrap();
        assert_eq!(view["proxy_risk_flags"], json!([]));
        assert_eq!(view["recommended_action"], "verify");

        // permanent_ban / account_ineligible -> replace_banned
        opts.live_node = json!({
            "schedulable": false,
            "health_verdict": { "credential": { "kind": "banned" } }
        });
        assert_eq!(
            environment_view(&env_verify_clean, &opts).unwrap()["recommended_action"],
            "replace_banned"
        );
        opts.live_node = json!({
            "schedulable": false,
            "account_health": { "reason": "account_ineligible" }
        });
        assert_eq!(
            environment_view(&env_verify_clean, &opts).unwrap()["recommended_action"],
            "replace_banned"
        );

        // reauth_required -> reauth
        opts.live_node = json!({
            "schedulable": false,
            "remediation": { "reason_code": "oauth_reauth_required" }
        });
        assert_eq!(
            environment_view(&env_verify_clean, &opts).unwrap()["recommended_action"],
            "reauth"
        );

        // gemini_proxy_unavailable -> rebind_proxy
        opts.live_node = json!({
            "schedulable": false,
            "health_verdict": { "gemini": { "status": "initializing", "runtime_fault": "gemini_proxy_unavailable" } }
        });
        assert_eq!(
            environment_view(&env_verify_clean, &opts).unwrap()["recommended_action"],
            "rebind_proxy"
        );

        // QUOTA_EXHAUSTED -> wait
        opts.live_node = json!({
            "schedulable": false,
            "health_verdict": { "gemini": { "status": "restricted", "reason": "QUOTA_EXHAUSTED" } }
        });
        assert_eq!(
            environment_view(&env_verify_clean, &opts).unwrap()["recommended_action"],
            "wait"
        );

        // available -> none
        opts.live_node = json!({
            "schedulable": true,
            "availability_state": "available",
            "health_verdict": { "gemini": { "status": "available" } }
        });
        assert_eq!(
            environment_view(&env_verify_clean, &opts).unwrap()["recommended_action"],
            "none"
        );
    }
}

static CAPABILITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9_]{1,40}$").expect("capability regex"));
static LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$").expect("label regex"));
static SPECIAL_V4: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:127\.|169\.254\.|22[4-9]\.|23[0-9]\.|0\.0\.0\.0$|255\.255\.255\.255$)")
        .expect("v4 regex")
});

/// `parseConcurrency(value)`.
pub fn parse_concurrency(v: Option<&Value>) -> Option<i64> {
    safe_int(v).filter(|n| (1..=MAX_CONCURRENCY).contains(n))
}

/// `resolveEffectiveMaxConcurrency(value, liveNode)` (`routes.mjs:1239-1245`).
pub fn resolve_effective_max_concurrency(value: &Value, live_node: &Value) -> Option<i64> {
    let configured = parse_concurrency(value.get("max_concurrency"));
    let live_max = safe_int(f(live_node, "effective_max_concurrency"))
        .filter(|n| *n > 0)
        .or_else(|| safe_int(f(live_node, "max_concurrency")).filter(|n| *n > 0));
    live_max.or(configured)
}

/// `attributeGeminiSaturation(reasons, { inflight, maxConcurrency })`
/// (`src/lib/pool/saturation.mjs:66-75`, #4167).
///
/// Gemini environments have no seat book: concurrency saturation is reported as
/// `concurrency_full`, replacing any kernel `seats_full` so the two never appear side by side.
/// Post-split snapshots already carry `concurrency_full` from the scheduler, so the
/// append below is skipped to keep the list idempotent (never two identical codes).
pub fn attribute_gemini_saturation(
    reasons: Option<&Value>,
    inflight: Option<i64>,
    max_concurrency: Option<i64>,
) -> Vec<String> {
    let mut list: Vec<String> = reasons
        .and_then(Value::as_array)
        .map(|a| a.iter().map(to_js_string).collect())
        .unwrap_or_default();
    let (Some(now), Some(cap)) = (inflight, max_concurrency) else {
        return list;
    };
    if now < 0 || cap <= 0 || now < cap {
        return list;
    }
    if list.iter().any(|r| r == "concurrency_full") {
        // Already named by the split-aware scheduler; nothing to rewrite or append.
        return list;
    }
    if let Some(pos) = list.iter().position(|r| r == "seats_full") {
        list[pos] = "concurrency_full".to_owned();
    } else {
        list.push("concurrency_full".to_owned());
    }
    list
}

/// `net.isIP(s)`: 4, 6 or 0 (dotted-decimal IPv4 only, like Node).
fn is_ip(s: &str) -> u8 {
    match s.parse::<IpAddr>() {
        Ok(IpAddr::V4(_)) => 4,
        Ok(IpAddr::V6(_)) => 6,
        Err(_) => {
            // Node accepts IPv6 with a zone id (`fe80::1%eth0`).
            match s.split_once('%') {
                Some((a, z)) if !z.is_empty() && a.parse::<std::net::Ipv6Addr>().is_ok() => 6,
                _ => 0,
            }
        }
    }
}

/// `isAllowedProxyHost(hostname)`.
pub fn is_allowed_proxy_host(host: &str) -> bool {
    if host.is_empty() || jsv::len16(host) > 253 {
        return false;
    }
    match is_ip(host) {
        4 => return !SPECIAL_V4.is_match(host),
        6 => return false,
        _ => {}
    }
    let lower = host.to_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".localdomain")
        || lower.ends_with('.')
        || lower.contains("..")
    {
        return false;
    }
    let labels: Vec<&str> = lower.split('.').collect();
    if labels
        .last()
        .is_some_and(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    labels.iter().all(|l| LABEL.is_match(l))
}

/// `proxyRecordFor(proxyPool, proxyId, ownerUserId)`.
pub fn proxy_record_for(
    pool: &dyn ProxyPoolView,
    proxy_id: &str,
    owner: Option<&str>,
) -> Option<Value> {
    if !valid_id(proxy_id) {
        return None;
    }
    let target = normalize_owner_id(owner);
    let mut proxy = pool.proxy_row(target.as_deref(), proxy_id);
    if proxy.is_none() && target.is_some() {
        proxy = pool.proxy_row(None, proxy_id);
    }
    proxy
}

fn owner_of(v: Option<&Value>) -> Option<String> {
    match v {
        Some(x) if truthy(x) => normalize_owner_id(Some(&to_js_string(x))),
        _ => None,
    }
}

/// `geminiLoopbackProxyHost()` (`KIN_GEMINI_LOOPBACK_PROXY_HOST`).
pub fn loopback_proxy_host() -> String {
    let v = std::env::var("KIN_GEMINI_LOOPBACK_PROXY_HOST").unwrap_or_default();
    let v = trim(&v).to_lowercase();
    if !v.is_empty() && is_allowed_proxy_host(&v) && is_ip(&v) == 0 {
        v
    } else {
        String::new()
    }
}

/// `rewriteGeminiLoopbackProxyUrl(rawUrl, relayHost)`.
pub fn rewrite_loopback_proxy_url(raw: &str, relay: &str) -> String {
    if relay.is_empty() {
        return raw.to_owned();
    }
    let Ok(mut u) = url::Url::parse(raw) else {
        return raw.to_owned();
    };
    if !matches!(u.host_str(), Some("127.0.0.1" | "localhost")) {
        return raw.to_owned();
    }
    if u.set_host(Some(relay)).is_err() {
        return raw.to_owned();
    }
    u.to_string()
}

fn proxy_unavailable() -> PanelError {
    PanelError::host("gemini_proxy_unavailable", 409)
}

fn proxy_busy() -> PanelError {
    PanelError::host("gemini_proxy_pool_busy", 503)
}

fn try_proxy_record_for(
    pool: &dyn ProxyPoolView,
    proxy_id: &str,
    owner: Option<&str>,
) -> Result<Option<Value>, PanelError> {
    if !valid_id(proxy_id) {
        return Ok(None);
    }
    let target = normalize_owner_id(owner);
    match pool.try_proxy_row(target.as_deref(), proxy_id) {
        ProxyLookup::Found(row) => Ok(Some(row)),
        ProxyLookup::Busy => Err(proxy_busy()),
        ProxyLookup::Missing if target.is_some() => match pool.try_proxy_row(None, proxy_id) {
            ProxyLookup::Found(row) => Ok(Some(row)),
            ProxyLookup::Busy => Err(proxy_busy()),
            ProxyLookup::Missing => Ok(None),
        },
        ProxyLookup::Missing => Ok(None),
    }
}

/// Options of `proxyFor`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProxyForOpts<'a> {
    pub allow_unhealthy: bool,
    pub for_binding: bool,
    pub owner: Option<&'a str>,
}

/// `proxyFor(proxyPool, proxyId, opts)`: the proxy URL handed to the host, or
/// `gemini_proxy_unavailable` (409).
pub fn proxy_for(
    pool: Option<&dyn ProxyPoolView>,
    proxy_id: &str,
    opts: ProxyForOpts<'_>,
) -> Result<String, PanelError> {
    if !valid_id(proxy_id) {
        return Err(proxy_unavailable());
    }
    let Some(pool) = pool else {
        return Err(proxy_unavailable());
    };
    let target = normalize_owner_id(opts.owner);
    let proxy = try_proxy_record_for(pool, proxy_id, target.as_deref())?;
    let p_owner = owner_of(proxy.as_ref().and_then(|p| p.get("owner_user_id")));
    let owner_allowed = match &target {
        Some(t) => p_owner.is_none() || p_owner.as_ref() == Some(t),
        None => p_owner.is_none(),
    };
    let Some(proxy) = proxy else {
        return Err(proxy_unavailable());
    };
    let status = proxy.get("status").and_then(Value::as_str);
    if !proxy.get("enabled").is_some_and(truthy)
        || (!opts.allow_unhealthy && status == Some("dead"))
        || (opts.for_binding && status == Some("fail"))
        || !owner_allowed
        || proxy.get("blocked_reason").is_some_and(truthy)
    {
        return Err(proxy_unavailable());
    }
    let raw = match pool.try_with_auth(proxy_id) {
        ProxyLookup::Found(w) => w
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(proxy_unavailable)?,
        ProxyLookup::Busy => return Err(proxy_busy()),
        ProxyLookup::Missing => return Err(proxy_unavailable()),
    };
    let raw = if p_owner.is_some() {
        raw
    } else {
        rewrite_loopback_proxy_url(&raw, &loopback_proxy_host())
    };
    let u = url::Url::parse(&raw).map_err(|_| proxy_unavailable())?;
    let scheme = u.scheme();
    let is_socks = scheme == "socks5" || scheme == "socks5h";
    let is_http = scheme == "http";
    let host = u.host_str().unwrap_or("");
    let port = match u.port() {
        Some(p) => p.to_string(),
        None if is_http => "80".to_owned(),
        None => String::new(),
    };
    let path_ok = matches!(u.path(), "" | "/");
    if (is_socks || is_http)
        && is_allowed_proxy_host(host)
        && !port.is_empty()
        && path_ok
        && u.fragment().is_none_or(str::is_empty)
        && u.query().is_none_or(str::is_empty)
    {
        if is_http {
            let auth = if !u.username().is_empty() || u.password().is_some_and(|p| !p.is_empty()) {
                match u.password().filter(|p| !p.is_empty()) {
                    Some(p) => format!("{}:{p}@", u.username()),
                    None => format!("{}@", u.username()),
                }
            } else {
                String::new()
            };
            return Ok(format!("http://{auth}{host}:{port}"));
        }
        let href = u.to_string();
        return Ok(match href.strip_prefix("socks5:") {
            Some(rest) => format!("socks5h:{rest}"),
            None => href,
        });
    }
    Err(proxy_unavailable())
}

/// `proxyEgressOptionsFor(pool, proxyId, { ownerUserId })` (routes.mjs:1761-1800); the panel and
/// the scheduler's `resolveProxyEgressOptions` share it. `dns_upstream` is
/// `configuredDnsUpstream()`.
pub fn proxy_egress_options_for(
    pool: &dyn ProxyPoolView,
    proxy_id: &str,
    owner: Option<&str>,
    dns_upstream: Option<&str>,
) -> Option<Value> {
    if !valid_id(proxy_id) {
        return None;
    }
    let target = normalize_owner_id(owner);
    let proxy = proxy_record_for(pool, proxy_id, target.as_deref())?;
    let p_owner = owner_of(proxy.get("owner_user_id"));
    let allowed = match &target {
        Some(t) => p_owner.is_none() || p_owner.as_ref() == Some(t),
        None => p_owner.is_none(),
    };
    if !allowed {
        return None;
    }
    let with_auth = pool.with_auth(proxy_id);
    let mut m = Map::new();
    let df =
        |v: Option<&Value>| v.and_then(|x| x.get("domain_forward")) == Some(&Value::Bool(true));
    if df(Some(&proxy)) || df(with_auth.as_ref()) {
        m.insert("domain_forward".into(), Value::Bool(true));
    }
    let dns_src = match &with_auth {
        Some(w) if w.get("dns_disable_svcb_https").is_some() => w,
        _ => &proxy,
    };
    if dns_src.get("dns_disable_svcb_https") == Some(&Value::Bool(true)) {
        m.insert(
            "dns_empty_types".into(),
            Value::Array(vec![Value::from(64), Value::from(65)]),
        );
    }
    if let Some(up) = dns_upstream.filter(|s| !s.is_empty()) {
        m.insert("dns_upstream".into(), Value::from(up));
    }
    if (m.contains_key("dns_empty_types") || m.contains_key("dns_upstream"))
        && m.get("domain_forward") != Some(&Value::Bool(true))
    {
        m.insert("domain_forward".into(), Value::Bool(true));
    }
    (!m.is_empty()).then_some(Value::Object(m))
}

/// `proxyGeoOf(proxy)` (vm/proxy-pool.mjs:293).
pub fn proxy_geo_of(proxy: Option<&Value>) -> Option<Value> {
    let p = proxy?;
    let g = |k: &str| {
        p.get(k)
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(Value::Null)
    };
    if !p.get("geo_checked_at").is_some_and(truthy)
        && !p.get("geo_ip").is_some_and(truthy)
        && !p.get("geo_error").is_some_and(truthy)
    {
        return None;
    }
    let mut m = Map::new();
    for (k, src) in [
        ("ip", "geo_ip"),
        ("country", "geo_country"),
        ("country_code", "geo_country_code"),
        ("region", "geo_region"),
        ("city", "geo_city"),
        ("isp", "geo_isp"),
        ("timezone", "geo_timezone"),
        ("checked_at", "geo_checked_at"),
        ("error", "geo_error"),
    ] {
        m.insert(k.into(), g(src));
    }
    Some(Value::Object(m))
}

/// `geminiProxyIpFor(proxyPool, proxyId, { ownerUserId })` (routes.mjs:546): the proxy's known
/// geo IP (the `/infer` request IP), or `None`.
pub fn proxy_ip_for(
    pool: &dyn ProxyPoolView,
    proxy_id: &str,
    owner: Option<&str>,
) -> Option<String> {
    if !valid_id(proxy_id) {
        return None;
    }
    let proxy = proxy_record_for(pool, proxy_id, owner);
    let raw_auth = pool.with_auth(proxy_id);
    let geo = proxy
        .as_ref()
        .and_then(|p| p.get("geo"))
        .filter(|g| matches!(g, Value::Object(_) | Value::Array(_)))
        .cloned()
        .or_else(|| proxy_geo_of(proxy.as_ref()))
        .or_else(|| proxy_geo_of(raw_auth.as_ref()))?;
    if geo.get("error").is_some_and(truthy) {
        return None;
    }
    let t = trim(geo.get("ip")?.as_str()?);
    if t.is_empty() || jsv::len16(t) > 64 {
        return None;
    }
    let unwrapped = if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
        &t[1..t.len() - 1]
    } else {
        t
    };
    unwrapped
        .parse::<IpAddr>()
        .ok()
        .map(|_| unwrapped.to_owned())
}

/// `inventoryProxyUrl(proxyPool, proxyId, ownerUserId)`.
pub fn inventory_proxy_url(
    pool: Option<&dyn ProxyPoolView>,
    proxy_id: &str,
    owner: Option<&str>,
) -> Option<String> {
    proxy_for(
        pool,
        proxy_id,
        ProxyForOpts {
            owner,
            ..ProxyForOpts::default()
        },
    )
    .ok()
}

pub fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// Everything `environmentView` takes besides the host value (`undefined` options are `None`).
pub struct EnvViewInput<'a> {
    pub id: Option<&'a str>,
    pub proxy_id: Option<&'a str>,
    pub proxy_pool: Option<&'a dyn ProxyPoolView>,
    pub with_proxy_ready: bool,
    pub billing_ready: bool,
    pub owner_user_id: Option<String>,
    /// `usage` (`geminiUsageView(...)`, `Value::Null` = none).
    pub usage: Value,
    pub inflight: Option<Value>,
    pub scheduler: Option<&'a dyn SchedulerView>,
    pub reset_priority: Option<bool>,
    pub now_ms: i64,
    pub slot_pref: Option<Value>,
    pub global_config: Option<Value>,
    pub restriction: Value,
    pub circuit: Value,
    pub live_unschedulable: Value,
    pub live_node: Value,
    /// `supplierTag`: `None` = undefined (no store), `Some(Null)` = no tag.
    pub supplier_tag: Option<Value>,
    pub slot_identity: Option<Value>,
    pub credential_lifecycle: Option<Value>,
    /// Only the current lifecycle counts ([`crate::collab::SlotSync::billing_restarted`]).
    pub billing_restarted: bool,
    pub credential_aggregate: Option<Value>,
    pub credential_history: Option<Value>,
    pub lifetime_accounts: Option<&'a [(String, Value)]>,
    /// Whether this environment's bound proxy shares a `/24` IPv4 subnet with another active env.
    pub shared_slash24: bool,
    pub catalog: &'a dyn EnvCatalog,
    pub profiles: &'a dyn ProfileSanitizer,
}

impl<'a> EnvViewInput<'a> {
    /// `environmentView(value, {})` defaults.
    pub fn bare(
        catalog: &'a dyn EnvCatalog,
        profiles: &'a dyn ProfileSanitizer,
        now_ms: i64,
    ) -> Self {
        Self {
            id: None,
            proxy_id: None,
            proxy_pool: None,
            with_proxy_ready: false,
            billing_ready: false,
            owner_user_id: None,
            usage: Value::Null,
            inflight: None,
            scheduler: None,
            reset_priority: None,
            now_ms,
            slot_pref: None,
            global_config: None,
            restriction: Value::Null,
            circuit: Value::Null,
            live_unschedulable: Value::Null,
            live_node: Value::Null,
            supplier_tag: None,
            slot_identity: None,
            credential_lifecycle: None,
            billing_restarted: false,
            credential_aggregate: None,
            credential_history: None,
            lifetime_accounts: None,
            shared_slash24: false,
            catalog,
            profiles,
        }
    }
}

/// Canonicalize a raw reason/status/code token into `(priority, canonical_code)`.
/// Lower priority number wins:
/// 1: `permanent_ban`
/// 2: `account_ineligible`
/// 3: `verification_required`
/// 4: `reauth_required`
/// 5: `gemini_proxy_unavailable`
/// 6: other explicit non-placeholder reason (e.g. `VALIDATION_REQUIRED`, `location_unsupported`)
/// 7: `manual_off`
/// 8: `model_test_pending`
pub fn canonical_reason_priority(raw: &str) -> Option<(u8, String)> {
    let trimmed = trim(raw);
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "permanent_ban"
        | "account_banned"
        | "tos_violation"
        | "banned"
        | "accountbanned"
        | "gemini_account_suspended"
        | "account_suspended"
        | "service_suspended"
        | "upstream_service_suspended" => Some((1, "permanent_ban".to_owned())),
        "account_ineligible"
        | "gemini_account_ineligible"
        | "check_eligibility"
        | "checkeligibility"
        | "ineligible" => Some((2, "account_ineligible".to_owned())),
        "verification_required" | "verify_account" | "verifyaccount" => {
            Some((3, "verification_required".to_owned()))
        }
        "reauth_required"
        | "reauth"
        | "oauth_reauth_required"
        | "oauth_revoked"
        | "credential_revoked"
        | "invalid_grant"
        | "host_reauth_required"
        | "revoked"
        | "credentialrevoked"
        | "new_credential"
        | "newcredential" => Some((4, "reauth_required".to_owned())),
        "gemini_proxy_unavailable" | "proxy_unavailable" | "proxy_egress" => {
            Some((5, "gemini_proxy_unavailable".to_owned()))
        }
        "manual_off" => Some((7, "manual_off".to_owned())),
        "model_test_pending" => Some((8, "model_test_pending".to_owned())),
        // Non-blocking / generic status words are not failure reasons.
        "ok" | "available" | "ready" | "initializing" | "eligible" | "valid" | "restricted"
        | "unavailable" | "disabled" | "needs_user_action" | "needsuseraction" => None,
        _ => Some((6, trimmed.to_owned())),
    }
}

fn push_credential_reason(cred: &Value, out: &mut Vec<String>) {
    if let Some(s) = cred.as_str() {
        out.push(s.to_owned());
        return;
    }
    let Some(obj) = cred.as_object() else {
        return;
    };
    let kind = obj.get("kind").and_then(Value::as_str);
    let action = obj.get("action").and_then(Value::as_str);
    match (kind, action) {
        (Some("banned"), _) => out.push("permanent_ban".to_owned()),
        (Some("revoked"), _) => out.push("reauth_required".to_owned()),
        (Some("needs_user_action"), Some(act)) => match act {
            "verify_account" => out.push("verification_required".to_owned()),
            "check_eligibility" => out.push("account_ineligible".to_owned()),
            "reauth" | "new_credential" => out.push("reauth_required".to_owned()),
            "change_location" => out.push("location_unsupported".to_owned()),
            "change_client" => out.push("client_unsupported".to_owned()),
            other => out.push(other.to_owned()),
        },
        (Some("suspected_ban"), _) => out.push("ban_suspected".to_owned()),
        _ => {}
    }
    // Also handle serde externally-tagged enum shapes, e.g. `{"needs_user_action": {"action": "verify_account"}}`.
    for key in ["needs_user_action", "NeedsUserAction"] {
        if let Some(inner) = obj.get(key) {
            if let Some(act) = inner.get("action").and_then(Value::as_str) {
                match act {
                    "verify_account" | "VerifyAccount" => {
                        out.push("verification_required".to_owned())
                    }
                    "check_eligibility" | "CheckEligibility" => {
                        out.push("account_ineligible".to_owned())
                    }
                    "reauth" | "Reauth" | "new_credential" | "NewCredential" => {
                        out.push("reauth_required".to_owned())
                    }
                    "change_location" | "ChangeLocation" => {
                        out.push("location_unsupported".to_owned())
                    }
                    "change_client" | "ChangeClient" => out.push("client_unsupported".to_owned()),
                    other => out.push(other.to_owned()),
                }
            } else if let Some(s) = inner.as_str() {
                out.push(s.to_owned());
            }
        }
    }
}

fn push_health_object_reasons(val: &Value, out: &mut Vec<String>) {
    if let Some(s) = val.as_str() {
        out.push(s.to_owned());
        return;
    }
    let Some(obj) = val.as_object() else {
        return;
    };
    if let Some(cred) = obj.get("credential") {
        push_credential_reason(cred, out);
    }
    push_credential_reason(val, out);
    if let Some(findings) = obj.get("findings").and_then(Value::as_array) {
        for finding in findings {
            for k in ["code", "reason"] {
                if let Some(s) = finding.get(k).and_then(Value::as_str) {
                    out.push(s.to_owned());
                }
            }
        }
    }
    if let Some(gem) = obj.get("gemini") {
        push_health_object_reasons(gem, out);
    }
    if let Some(last_test) = obj.get("last_test").and_then(Value::as_object) {
        let http_ok = last_test
            .get("http_status")
            .and_then(Value::as_i64)
            .is_some_and(|s| (200..300).contains(&s));
        if !http_ok {
            for k in ["reason", "error_code", "code"] {
                if let Some(s) = last_test.get(k).and_then(Value::as_str) {
                    out.push(s.to_owned());
                }
            }
        }
    }
    for k in [
        "reason_code",
        "reason",
        "code",
        "error_code",
        "runtime_fault",
        "upstream_reason",
        "status",
    ] {
        if let Some(s) = obj.get(k).and_then(Value::as_str) {
            out.push(s.to_owned());
        }
    }
}

fn push_reason_list(val: Option<&Value>, out: &mut Vec<String>) {
    match val {
        Some(Value::String(s)) => out.push(s.clone()),
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    out.push(s.to_owned());
                }
            }
        }
        _ => {}
    }
}

/// Resolve the highest-priority blocking/terminal reason across `health_verdict`,
/// `credential_health`, `account_health`, `remediation`, and raw environment/node fields.
fn resolve_unschedulable_reason(
    value: &Value,
    o: &EnvViewInput<'_>,
    auth_state: &str,
    retired: bool,
    operator_off: bool,
    proxy_missing: bool,
) -> String {
    if retired {
        return "api_key_retired".to_owned();
    }
    let mut candidates: Vec<String> = Vec::new();
    let live_node = &o.live_node;

    // 1. Live node health verdict, credential_health, account_health, remediation, and reason fields.
    if let Some(hv) = f(live_node, "health_verdict") {
        push_health_object_reasons(hv, &mut candidates);
    }
    for key in ["credential_health", "account_health", "remediation"] {
        if let Some(v) = f(live_node, key) {
            push_health_object_reasons(v, &mut candidates);
        }
    }
    for key in [
        "unschedulable_reason",
        "disabled_reason",
        "unavailable_reasons",
    ] {
        push_reason_list(f(live_node, key), &mut candidates);
    }

    // 2. Live unschedulable overlay.
    push_health_object_reasons(&o.live_unschedulable, &mut candidates);

    // 3. Raw host environment health/remediation/account fields (preserved even when auth_state == "disabled").
    for key in [
        "health_verdict",
        "credential_health",
        "account_health",
        "remediation",
    ] {
        if let Some(v) = value.get(key) {
            push_health_object_reasons(v, &mut candidates);
        }
    }
    if let Some(acc) = value.get("account") {
        for key in ["error_code", "reason"] {
            if let Some(s) = acc.get(key).and_then(Value::as_str) {
                candidates.push(s.to_owned());
            }
        }
        if acc
            .get("eligibility")
            .and_then(Value::as_str)
            .is_some_and(|e| e.eq_ignore_ascii_case("ineligible"))
        {
            candidates.push("account_ineligible".to_owned());
        }
    }
    if oauth_shell(value) {
        candidates.push("reauth_required".to_owned());
    }
    for key in [
        "disabled_reason",
        "unschedulable_reason",
        "unavailable_reasons",
    ] {
        push_reason_list(value.get(key), &mut candidates);
    }

    // 4. Auth state, persisted remediation lock reason, and proxy readiness.
    if let Some(pref) = o.slot_pref.as_ref() {
        push_reason_list(f(pref, "remediation_reason"), &mut candidates);
    }
    if auth_state == "reauth_required" {
        candidates.push("reauth_required".to_owned());
    }
    if proxy_missing {
        candidates.push("gemini_proxy_unavailable".to_owned());
    }

    let mut best: Option<(u8, String)> = None;
    for raw in candidates {
        let Some((prio, canon)) = canonical_reason_priority(&raw) else {
            continue;
        };
        if best.as_ref().is_none_or(|(bp, _)| prio < *bp) {
            best = Some((prio, canon));
        }
    }

    match best {
        Some((prio, canon)) if prio <= 6 => canon,
        _ if operator_off => "manual_off".to_owned(),
        _ => "model_test_pending".to_owned(),
    }
}

/// An environment that never listed a model because Google has no usable OAuth grant for it: only
/// a new login helps, so waiting for a model test would never end. A running onboarding has not
/// reached its verdict yet.
fn oauth_shell(value: &Value) -> bool {
    value["models_discovered"] == false
        && value
            .pointer("/account/usage_probe_error/code")
            .and_then(Value::as_str)
            == Some("gemini_oauth_required")
        && !matches!(
            value.pointer("/onboarding/status").and_then(Value::as_str),
            Some("pending" | "running")
        )
}

/// Compute the set of active (non-disabled) environment IDs whose bound proxy shares an IPv4 `/24`
/// exit subnet with at least one other active environment.
pub fn shared_slash24_env_ids(
    envs: &[Value],
    pool: &dyn ProxyPoolView,
    owner_of: impl Fn(&str) -> Option<String>,
) -> std::collections::HashSet<String> {
    let mut by_subnet: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for env in envs {
        if env.get("auth_state").and_then(Value::as_str) == Some("disabled") {
            continue;
        }
        let Some(id) = env
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| valid_id(s))
        else {
            continue;
        };
        let Some(proxy_id) = env
            .get("proxy_id")
            .and_then(Value::as_str)
            .filter(|s| valid_id(s))
        else {
            continue;
        };
        let owner = owner_of(id);
        let row =
            proxy_record_for(pool, proxy_id, owner.as_deref()).or_else(|| pool.with_auth(proxy_id));
        let Some(row) = row else {
            continue;
        };
        let subnet = vm2_slot::proxy_risk::proxy_slash24(&row).or_else(|| {
            pool.with_auth(proxy_id)
                .and_then(|auth| vm2_slot::proxy_risk::proxy_slash24(&auth))
        });
        if let Some(cidr) = subnet {
            by_subnet.entry(cidr).or_default().push(id.to_owned());
        }
    }
    let mut shared = std::collections::HashSet::new();
    for ids in by_subnet.into_values() {
        if ids.len() > 1 {
            shared.extend(ids);
        }
    }
    shared
}

/// Compute proxy risk flags (`shared_slash24`, `high_risk_isp`) for a proxy row, reusing
/// `vm2_slot::proxy_risk` and any structured `risk_warnings` attached to the proxy.
pub fn proxy_risk_flags_for(proxy: Option<&Value>, shared_slash24: bool) -> Vec<String> {
    let mut has_shared_slash24 = shared_slash24;
    let mut has_high_risk_isp = false;
    if let Some(p) = proxy {
        let (tier, _) = vm2_slot::proxy_risk::classify_proxy_value(p);
        if tier == vm2_slot::proxy_risk::ProxyIspTier::DatacenterHighRisk {
            has_high_risk_isp = true;
        }
        if let Some(warnings) = p.get("risk_warnings").and_then(Value::as_array) {
            for w in warnings {
                match w.get("code").and_then(Value::as_str) {
                    Some("proxy_subnet_conflict") => has_shared_slash24 = true,
                    Some("proxy_datacenter_isp_risk") => has_high_risk_isp = true,
                    _ => {}
                }
            }
        }
    }
    let mut flags = Vec::new();
    if has_shared_slash24 {
        flags.push("shared_slash24".to_owned());
    }
    if has_high_risk_isp {
        flags.push("high_risk_isp".to_owned());
    }
    flags
}

/// Derive the recommended supplier/operator remediation action aligned with `afo-claudify`.
/// Enum values: `replace_banned` | `rebind_proxy_first` | `verify` | `reauth` | `rebind_proxy` | `wait` | `none`.
pub fn derive_recommended_action(
    available: bool,
    reason: &str,
    google_status: &str,
    proxy_risk_flags: &[String],
) -> &'static str {
    if available {
        return "none";
    }
    let norm_reason = canonical_reason_priority(reason)
        .map(|(_, c)| c)
        .unwrap_or_else(|| trim(reason).to_owned());
    let reason_lower = norm_reason.to_ascii_lowercase();
    let status_lower = trim(google_status).to_ascii_lowercase();

    if matches!(
        reason_lower.as_str(),
        "permanent_ban" | "account_ineligible" | "api_key_retired"
    ) || matches!(
        status_lower.as_str(),
        "banned" | "account_banned" | "account_ineligible"
    ) {
        return "replace_banned";
    }
    if matches!(
        reason_lower.as_str(),
        "verification_required" | "validation_required"
    ) || status_lower == "verification_required"
    {
        return if !proxy_risk_flags.is_empty() {
            "rebind_proxy_first"
        } else {
            "verify"
        };
    }
    if reason_lower == "reauth_required" || status_lower == "reauth_required" {
        return "reauth";
    }
    if matches!(
        reason_lower.as_str(),
        "gemini_proxy_unavailable" | "location_unsupported" | "unsupported_region"
    ) || status_lower == "location_unsupported"
    {
        return "rebind_proxy";
    }
    if reason_lower == "manual_off" {
        return "none";
    }
    if matches!(
        reason_lower.as_str(),
        "model_test_pending"
            | "quota_exhausted"
            | "rate_limited"
            | "rate_limit_429"
            | "ban_suspected"
            | "transport_error"
    ) || matches!(
        status_lower.as_str(),
        "initializing" | "restricted" | "ban_suspected"
    ) {
        return "wait";
    }
    "none"
}

fn put(m: &mut Map<String, Value>, k: &str, v: impl Into<Value>) {
    m.insert(k.to_owned(), v.into());
}

/// `v?.[k]` on a JSON value that may be null.
fn f<'v>(v: &'v Value, k: &str) -> Option<&'v Value> {
    match v {
        Value::Object(m) => m.get(k),
        _ => None,
    }
}

/// `a || b` (JS truthiness) over optional values.
fn or<'v>(a: Option<&'v Value>, b: Option<&'v Value>) -> Option<&'v Value> {
    match a {
        Some(x) if truthy(x) => Some(x),
        _ => b,
    }
}

/// `environmentView(value, opts)`.
pub fn environment_view(value: &Value, o: &EnvViewInput<'_>) -> Result<Value, PanelError> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| valid_id(s));
    let auth_state = value
        .get("auth_state")
        .and_then(Value::as_str)
        .filter(|s| STATES.contains(s));
    let (Some(id), Some(auth_state)) = (id, auth_state) else {
        return Err(PanelError::protocol());
    };
    // A disabled environment can outlive its proxy binding.
    let proxy_id = match value.get("proxy_id") {
        Some(Value::String(s)) if valid_id(s) => Some(s.as_str()),
        None | Some(Value::Null) if auth_state == "disabled" => None,
        _ => return Err(PanelError::protocol()),
    };
    if o.id.is_some_and(|want| want != id) || o.proxy_id.is_some_and(|want| Some(want) != proxy_id)
    {
        return Err(PanelError::protocol());
    }
    let owner = normalize_owner_id(o.owner_user_id.as_deref());
    let completion = o.scheduler.filter(|s| s.has_completion_evidence());
    let proxy_url = match (o.proxy_pool, proxy_id) {
        (Some(pool), Some(proxy_id)) if o.with_proxy_ready || completion.is_some() => {
            inventory_proxy_url(Some(pool), proxy_id, owner.as_deref())
        }
        _ => None,
    };
    let node_inflight = safe_int(o.inflight.as_ref()).filter(|n| *n >= 0);
    let host_active = safe_int(value.get("active_slots")).filter(|n| *n >= 0);
    let rust_inflight = if f(&o.live_node, "source").and_then(Value::as_str) == Some("rust-live") {
        safe_int(f(&o.live_node, "in_flight")).filter(|n| *n >= 0)
    } else {
        None
    };
    let inflight = match rust_inflight {
        Some(r) => Some(r.max(node_inflight.unwrap_or(0))),
        None => node_inflight.or(host_active),
    };
    let models = o.catalog.project_models(value);
    let raw_call_models_len = match value.get("call_models") {
        Some(Value::Array(_)) => Some(
            items(value.get("call_models"), 128, |m| {
                model_name(Some(m)).map(Value::from)
            })
            .len(),
        ),
        _ => None,
    };
    let pref = o.slot_pref.as_ref().unwrap_or(&Value::Null);
    let telemetry_override = f(pref, "telemetry_enabled").and_then(Value::as_bool);
    let effective_telemetry = match f(pref, "effective_telemetry_enabled") {
        Some(Value::Bool(b)) => *b,
        _ => {
            let fallback;
            let global = match &o.global_config {
                Some(g) if !g.is_null() => Some(g),
                _ => match value.get("telemetry_enabled") {
                    Some(Value::Bool(b)) => {
                        let mut m = Map::new();
                        m.insert("telemetry_enabled".into(), Value::Bool(*b));
                        fallback = Value::Object(m);
                        Some(&fallback)
                    }
                    _ => None,
                },
            };
            resolve_effective_telemetry(telemetry_override, global)
        }
    };
    let sanitized_profile = match value.get("computer_profile") {
        Some(p @ (Value::Object(_) | Value::Array(_))) => o.profiles.sanitize(p).map(|raw| {
            let mut m = Map::new();
            crate::panel::spread_into(&mut m, &raw);
            let mut tele = Map::new();
            match raw.get("telemetry").filter(|t| truthy(t)) {
                Some(t) => crate::panel::spread_into(&mut tele, t),
                None => {
                    tele.insert("clearcut_per_device_sampling".into(), Value::Bool(true));
                }
            }
            tele.insert("enabled".into(), Value::Bool(effective_telemetry));
            tele.insert(
                "mode".into(),
                Value::from(match telemetry_override {
                    Some(true) => "enabled",
                    Some(false) => "disabled",
                    None => "inherit",
                }),
            );
            m.insert("telemetry".into(), Value::Object(tele));
            Value::Object(m)
        }),
        _ => None,
    };
    let oauth_imported = value["oauth_imported"] == true && value["auth_method"] == "oauth";
    let sanitized_onboarding = crate::onboarding::sanitized(value.get("onboarding"));
    let merged_account = account_view(value.get("account")).unwrap_or(Value::Null);
    let live_node = &o.live_node;
    // Retired: the environment stays viewable, but live verdicts about it mean nothing.
    let retired = value.get("auth_method").and_then(Value::as_str) == Some("api_key");
    let health = if retired {
        &Value::Null
    } else {
        &live_node["health_verdict"]["gemini"]
    };
    let effective_validation = safe_google_validation_url(health.get("action_url"));
    let effective_appeal = safe_google_appeal_url(health.get("action_url"));
    let resolved_email = gemini_email_of(value).or_else(|| {
        o.slot_identity
            .as_ref()
            .and_then(|s| s.get("email"))
            .filter(|v| truthy(v))
            .map(to_js_string)
    });
    let ident = o.slot_identity.clone().unwrap_or(Value::Null);
    let slot_code = or(f(&ident, "slot_code"), f(pref, "slot_code"))
        .filter(|v| truthy(v))
        .cloned();
    let slot_seq = jsv::is_integer(f(&ident, "slot_seq"))
        .map(|_| ident["slot_seq"].clone())
        .or_else(|| jsv::is_integer(f(pref, "slot_seq")).map(|_| pref["slot_seq"].clone()));
    let lifecycle = o.credential_lifecycle.clone();
    let lc = lifecycle.clone().unwrap_or(Value::Null);
    let (mut archive_cost, mut archive_tokens) = (0.0, 0.0);
    if let Some(lifetime) = o.lifetime_accounts {
        let mut keys: Vec<String> = Vec::new();
        for k in [
            Some(Value::from(id)),
            f(&lc, "credential_key").cloned(),
            Some(Value::from(format!("gemini:slot:{id}"))),
        ]
        .into_iter()
        .flatten()
        {
            if truthy(&k) {
                let s = to_js_string(&k);
                if !keys.contains(&s) {
                    keys.push(s);
                }
            }
        }
        for key in keys {
            if let Some((_, row)) = lifetime.iter().find(|(k, _)| *k == key)
                && truthy(row)
            {
                archive_cost += num_or0(row.get("total_cost"));
                archive_tokens += num_or0(row.get("total_tokens"));
            }
        }
    }
    let usage_set = truthy(&o.usage);
    let lifecycle_set = lifecycle.as_ref().is_some_and(truthy);
    let usage_totals = |row: &Value| {
        serde_json::json!({
            "cost": number(num_or0(row.get("actual_cost").or_else(|| row.get("total_cost")))),
            "tokens": number(num_or0(row.get("total_tokens"))),
            "requests": number(num_or0(row.get("requests"))),
        })
    };
    let archive_has_usage = archive_cost > 0.0 || archive_tokens > 0.0;
    let has_any_usage = lifecycle_set || archive_has_usage || usage_set;
    let lifetime_usage = if !has_any_usage {
        None
    } else if o.billing_restarted {
        Some(usage_totals(&lc))
    } else {
        let cost = [
            archive_cost,
            num_or0(lc.get("actual_cost").or_else(|| lc.get("total_cost"))),
            num_or0(o.usage.get("total_cost")),
        ]
        .into_iter()
        .fold(0.0, f64::max);
        let tokens = [
            archive_tokens,
            num_or0(lc.get("total_tokens")),
            num_or0(o.usage.get("total_tokens")),
        ]
        .into_iter()
        .fold(0.0, f64::max);
        let requests = [
            num_or0(lc.get("requests")),
            num_or0(o.usage.get("requests")),
        ]
        .into_iter()
        .fold(0.0, f64::max);
        let mut m = Map::new();
        m.insert("cost".into(), number(cost));
        m.insert("tokens".into(), number(tokens));
        if lifecycle_set || requests > 0.0 {
            m.insert("requests".into(), number(requests));
        }
        Some(Value::Object(m))
    };
    let current_account =
        normalize_subscription_account_key(gemini_email_of(value).map(Value::from).as_ref())
            .or_else(|| {
                normalize_subscription_account_key(resolved_email.clone().map(Value::from).as_ref())
            });
    let (sub_at, sub_source) = resolve_effective_subscription_expiry(
        f(pref, "subscription_expires_at"),
        f(pref, "subscription_expires_account"),
        current_account.as_deref(),
    );
    let quota = o
        .catalog
        .quota_status(value.get("account"), &models.raw_enabled, o.now_ms);
    let max_conc = parse_concurrency(value.get("max_concurrency"));
    let effective_max_conc = resolve_effective_max_concurrency(value, live_node);
    let operator_off =
        f(pref, "schedulable") == Some(&Value::Bool(false)) || auth_state == "disabled";
    let cred = &live_node["health_verdict"]["credential"];
    let cred_kind = cred["kind"].as_str();
    let cred_action = cred["action"].as_str();
    let proxy_missing =
        proxy_id.is_some() && o.with_proxy_ready && o.proxy_pool.is_some() && proxy_url.is_none();
    let reason =
        resolve_unschedulable_reason(value, o, auth_state, retired, operator_off, proxy_missing);
    let raw_google_status = health["status"].as_str().unwrap_or("initializing");
    let google_status = if retired {
        raw_google_status
    } else {
        match (cred_kind, cred_action) {
            (Some("banned"), _) => "banned",
            (Some("revoked"), _) => "reauth_required",
            (Some("needs_user_action"), Some("verify_account")) => "verification_required",
            (Some("needs_user_action"), Some("check_eligibility")) => "account_ineligible",
            (Some("needs_user_action"), Some("reauth" | "new_credential")) => "reauth_required",
            _ if raw_google_status == "initializing" => match reason.as_str() {
                "permanent_ban" => "banned",
                "account_ineligible" => "account_ineligible",
                "verification_required" => "verification_required",
                "reauth_required" => "reauth_required",
                "location_unsupported" => "location_unsupported",
                "client_unsupported" => "client_unsupported",
                _ => raw_google_status,
            },
            _ => raw_google_status,
        }
    };
    let available = !operator_off
        && !retired
        && live_node["schedulable"] == true
        && live_node["availability_state"] != "unavailable";
    let env_status = if operator_off || retired {
        "disabled"
    } else if available {
        "ready"
    } else {
        google_status
    };
    let proxy_row_for_risk = match (o.proxy_pool, proxy_id) {
        (Some(pool), Some(pid)) => {
            proxy_record_for(pool, pid, owner.as_deref()).or_else(|| pool.with_auth(pid))
        }
        _ => None,
    };
    let proxy_risk_flags = proxy_risk_flags_for(proxy_row_for_risk.as_ref(), o.shared_slash24);
    let recommended_action =
        derive_recommended_action(available, &reason, google_status, &proxy_risk_flags);
    let restriction = &o.restriction;
    let mut restrict = attribute_gemini_saturation(
        f(live_node, "restrict_reasons"),
        inflight,
        effective_max_conc,
    );
    if google_status == "restricted" {
        restrict.push("model_test".to_owned());
    }
    if health["groups"]
        .as_array()
        .is_some_and(|groups| !groups.is_empty())
    {
        restrict.push("quota_gate_reached".to_owned());
    }
    if retired {
        restrict.clear();
    }
    let restricted = !retired && (!restrict.is_empty() || live_node["restricted"] == true);
    let restriction_until = health["next_probe_at_ms"].clone();
    let schedule_state = if operator_off {
        "off"
    } else if available {
        "on"
    } else {
        "unschedulable"
    };
    let unavailable = if available {
        vec![]
    } else {
        vec![reason.clone()]
    };
    let mut m = Map::new();
    put(&mut m, "id", id);
    put(&mut m, "main_pool", "google");
    if let Some(c) = slot_code {
        m.insert("slot_code".into(), c);
    }
    if let Some(s) = slot_seq {
        m.insert("slot_seq".into(), s);
    }
    if let Some(e) = &resolved_email {
        put(&mut m, "email", e.clone());
    }
    put(&mut m, "proxy_id", proxy_id);
    if let Some(ow) = &owner {
        put(&mut m, "owner_user_id", ow.clone());
    }
    if let Some(tag) = &o.supplier_tag {
        for (k, v) in crate::supplier::supplier_fields(Some(tag), o.now_ms) {
            m.insert(k, v);
        }
    }
    if let Some(at) = sub_at {
        put(&mut m, "subscription_expires_at", at);
        m.insert(
            "subscription_expires_source".into(),
            sub_source.map_or(Value::Null, Value::from),
        );
    }
    if proxy_id.is_none() || (o.with_proxy_ready && o.proxy_pool.is_some()) {
        put(&mut m, "proxy_ready", proxy_url.is_some());
    }
    let name = f(pref, "display_name")
        .filter(|v| truthy(v))
        .and_then(|d| text(Some(d), 80))
        .or_else(|| text(value.get("name"), 80))
        .unwrap_or_default();
    put(&mut m, "name", name);
    put(&mut m, "status", env_status);
    put(&mut m, "google_account_status", google_status);
    put(
        &mut m,
        "auth_state",
        if auth_state != "disabled" && google_status == "reauth_required" {
            "reauth_required"
        } else {
            auth_state
        },
    );
    put(
        &mut m,
        "auth_method",
        if value.get("auth_method").and_then(Value::as_str) == Some("api_key") {
            "api_key"
        } else {
            "oauth"
        },
    );
    put(&mut m, "schedulable", available);
    put(&mut m, "operator_disabled", operator_off);
    m.insert("account_health".into(), health.clone());
    put(
        &mut m,
        "availability_state",
        if available {
            "available"
        } else {
            "unavailable"
        },
    );
    put(&mut m, "restricted", restricted);
    put(
        &mut m,
        "restrict_reasons",
        Value::Array(restrict.iter().map(|s| Value::from(s.as_str())).collect()),
    );
    put(
        &mut m,
        "unavailable_reasons",
        Value::Array(if available {
            Vec::new()
        } else {
            unavailable
                .iter()
                .map(|s| Value::from(s.as_str()))
                .collect()
        }),
    );
    put(&mut m, "schedule_state", schedule_state);
    if let Some(u) = &effective_validation {
        put(&mut m, "validation_url", u.clone());
    }
    if let Some(u) = &effective_appeal {
        put(&mut m, "appeal_url", u.clone());
    }
    if restricted {
        let reason = or(f(restriction, "reason"), None)
            .filter(|v| truthy(v))
            .cloned()
            .or_else(|| restrict.first().map(|s| Value::from(s.as_str())))
            .unwrap_or(Value::Null);
        m.insert("restriction_reason".into(), reason);
        m.insert(
            "restriction_label".into(),
            f(restriction, "text")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or(Value::Null),
        );
        m.insert("restriction_until".into(), restriction_until);
    }
    let pref_mode = f(pref, "schedule_level_mode").and_then(Value::as_str);
    let pref_manual = if pref_mode == Some("auto") {
        None
    } else {
        safe_int(f(pref, "schedule_level")).filter(|n| (1..=10).contains(n))
    };
    let env_manual = if pref_mode == Some("auto")
        || value.get("schedule_level_mode").and_then(Value::as_str) == Some("auto")
    {
        None
    } else {
        safe_int(value.get("schedule_level")).filter(|n| (1..=10).contains(n))
    };
    let explicit_manual = pref_manual.or(env_manual);
    let is_manual_level = pref_mode == Some("manual") || explicit_manual.is_some();
    let reset_priority = o
        .reset_priority
        .unwrap_or_else(|| o.scheduler.is_none_or(|s| s.reset_priority()));
    let resolved_schedule_level: i64 = if is_manual_level {
        explicit_manual.unwrap_or(5)
    } else if !reset_priority {
        1
    } else {
        let now_f = o.now_ms as f64;
        let reset_ms = vm2_panel::handlers::slots::quota::gemini_auto_reset_ms(value, now_f)
            .or_else(|| {
                f(live_node, "quota_reset_7d_at_ms")
                    .and_then(Value::as_f64)
                    .filter(|ms| ms.is_finite() && *ms > now_f)
            });
        if reset_ms.is_some() {
            vm2_panel::handlers::slots::quota::automatic_schedule_level_from_ms(
                reset_ms,
                reset_priority,
                now_f,
            ) as i64
        } else {
            safe_int(f(live_node, "weight_tier"))
                .filter(|n| (1..=7).contains(n))
                .unwrap_or(1)
        }
    };
    put(&mut m, "schedule_level", resolved_schedule_level);
    put(
        &mut m,
        "schedule_level_mode",
        if is_manual_level { "manual" } else { "auto" },
    );
    put(
        &mut m,
        "weight",
        safe_int(f(pref, "weight")).unwrap_or(crate::prefs::DEFAULT_GEMINI_WEIGHT),
    );
    m.insert(
        "telemetry_enabled".into(),
        telemetry_override.map_or(Value::Null, Value::Bool),
    );
    put(&mut m, "effective_telemetry_enabled", effective_telemetry);
    if let Some(p) = sanitized_profile {
        put(&mut m, "computer_profile", p);
    }
    if !available {
        m.insert("unschedulable".into(), serde_json::json!({"reason":reason.as_str(),"upstream_reason":health["reason"],"validation_url":effective_validation,"appeal_url":effective_appeal}));
        for key in [
            "unschedulable_reason",
            "schedule_disabled_reason",
            "disabled_reason",
        ] {
            put(&mut m, key, reason.as_str());
        }
    }
    put(&mut m, "recommended_action", recommended_action);
    put(
        &mut m,
        "proxy_risk_flags",
        Value::Array(
            proxy_risk_flags
                .iter()
                .map(|s| Value::from(s.as_str()))
                .collect(),
        ),
    );
    m.insert(
        "auto_stop".into(),
        summarize_auto_stop(f(pref, "auto_stop"), o.now_ms),
    );
    // Post-login onboarding (absent on environments authorized before it existed).
    if let Some(ob) = sanitized_onboarding {
        m.insert("onboarding".into(), ob);
    }
    if truthy(restriction) {
        m.insert("restriction".into(), restriction.clone());
    }
    if truthy(&o.circuit) {
        m.insert("circuit".into(), o.circuit.clone());
    }
    if let Some(hv) = f(live_node, "health_verdict").filter(|v| truthy(v) && !retired) {
        m.insert("health_verdict".into(), hv.clone());
    }
    if let Some(hm) = f(live_node, "health_mode").filter(|v| truthy(v)) {
        m.insert("health_mode".into(), hm.clone());
    }
    if let Some(Value::Array(cds)) = f(live_node, "model_cooldowns") {
        if !cds.is_empty() {
            m.insert("model_cooldowns".into(), Value::Array(cds.clone()));
        }
    }
    if let Some(q) = safe_int(f(live_node, "session_queue_depth")).filter(|n| *n >= 0) {
        put(&mut m, "queue_depth", q);
    }
    if let Some(rpm) = safe_int(f(live_node, "recent_rpm")).filter(|n| *n >= 0) {
        put(&mut m, "rpm", rpm);
    }
    if let Some(asess) = safe_int(f(live_node, "active_sessions")).filter(|n| *n >= 0) {
        put(&mut m, "active_sessions", asess);
    }
    if oauth_imported {
        put(&mut m, "oauth_imported", true);
    }
    m.insert(
        "kernel_version".into(),
        crate::view::text_v(value.get("kernel_version"), 128),
    );
    put(
        &mut m,
        "runtime_ready",
        value.get("runtime_ready") == Some(&Value::Bool(true)),
    );
    if let Some(c) = max_conc {
        put(&mut m, "max_concurrency", c);
    }
    for key in ["concurrency_override", "max_sessions_override"] {
        if let Some(flag) = value.get(key).and_then(Value::as_bool) {
            put(&mut m, key, flag);
        }
    }
    if let Some(n) = safe_int(value.get("max_sessions")).filter(|n| (1..=256).contains(n)) {
        put(&mut m, "max_sessions", n);
    }
    if let Some(c) = effective_max_conc {
        put(&mut m, "effective_max_concurrency", c);
    }
    for key in [
        "sticky_overflow",
        "sticky_overflow_usable",
        "sticky_overflow_limit",
    ] {
        if let Some(v) = live_node.get(key) {
            put(&mut m, key, v.clone());
        }
    }
    if let Some(a) = safe_int(value.get("active_slots")).filter(|n| *n >= 0) {
        put(&mut m, "active_slots", a);
    }
    if let Some(i) = inflight {
        put(&mut m, "inflight", i);
    }
    put(
        &mut m,
        "models",
        Value::Array(
            models
                .visible
                .iter()
                .map(|s| Value::from(s.as_str()))
                .collect(),
        ),
    );
    if let Some(call) = &models.call_visible {
        put(
            &mut m,
            "call_models",
            Value::Array(call.iter().map(|s| Value::from(s.as_str())).collect()),
        );
    }
    if !models.model_efforts.is_empty() {
        put(
            &mut m,
            "model_efforts",
            Value::Object(models.model_efforts.clone()),
        );
    }
    if value.get("models_discovered") == Some(&Value::Bool(true))
        || raw_call_models_len.is_some_and(|n| n > 0)
    {
        put(&mut m, "models_discovered", true);
    }
    if let Some(Value::Array(_)) = value.get("capabilities") {
        let caps = items(value.get("capabilities"), 32, |c| {
            c.as_str()
                .filter(|s| CAPABILITY.is_match(s))
                .map(Value::from)
        });
        put(&mut m, "capabilities", Value::Array(caps));
    }
    m.insert("account".into(), merged_account);
    m.insert("quota_status".into(), quota);
    let evidence = completion.and_then(|s| {
        let mut env = value.as_object().cloned().unwrap_or_default();
        env.insert(
            "owner_user_id".into(),
            owner.clone().map_or(Value::Null, Value::from),
        );
        s.completion_evidence(&Value::Object(env), proxy_url.as_deref())
    });
    m.insert(
        "last_business_success".into(),
        evidence.filter(truthy).unwrap_or(Value::Null),
    );
    if value.get("crag_license").is_some_and(truthy) {
        m.insert(
            "crag_license".into(),
            crag_license_view(value.get("crag_license")),
        );
    }
    if usage_set {
        m.insert("usage".into(), o.usage.clone());
    }
    if lifetime_usage.is_some() || lifecycle.is_some() {
        m.insert(
            "lifetime_usage".into(),
            lifetime_usage.unwrap_or(Value::Null),
        );
    }
    if let Some(v) = &o.credential_lifecycle {
        m.insert("credential_lifecycle".into(), v.clone());
    }
    if let Some(v) = &o.credential_aggregate {
        m.insert("credential_aggregate".into(), v.clone());
    }
    if let Some(v) = &o.credential_history {
        m.insert("credential_history".into(), v.clone());
    }
    m.insert(
        "created_at".into(),
        crate::view::text_v(value.get("created_at"), 128),
    );
    m.insert(
        "updated_at".into(),
        crate::view::text_v(value.get("updated_at"), 128),
    );
    put(&mut m, "billing_ready", o.billing_ready);
    Ok(Value::Object(m))
}
