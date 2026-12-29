//! P2 Native Public Routes & Parity Helpers:
//! - RFC-4648 Base64URL cursor & IANA TZif v1/v2/v3 midnight math (`GET /v1/me/usage`)
//! - Self-service `GET /v1/me/quota` & `GET /v1/me/usage`
//! - Model catalog `GET /v1/models`, `GET /models`, `GET /v1beta/models`, and single-model `GET`
//! - Account quota peek `GET /v1/usage`
//! - RFC-2046 `multipart/form-data` normalizer for `POST /v1/images/edits`
//! - Native action routes (`POST /v1/alpha/search`, `POST /v1/images/*`, and image-model bridge)

mod action_common;
mod codex_ops;
mod image_bridge;
pub(crate) mod image_keepalive;
mod image_only;
pub(crate) use image_only::ImageRequest;
mod image_params;
mod image_routes;
pub use image_routes::{ImageRouteError, validate_and_save_image_policy};
mod images;
mod models_catalog;
mod self_service;
mod user_usage;

pub(crate) use action_common::{
    ActionAcquireSpec, ActionBillingLogSpec, MediaBilling, action_timeouts_for_codex,
    build_action_acquire_request, codex_account_ref, codex_billing_account_id, codex_free_plan,
    read_decompressed_request_parts, record_action_billing_and_log, resolve_codex_env_generation,
    schedule_error_to_response,
};
use action_common::{
    ActionRisk, MAX_ACTION_RESPONSE_BYTES, QueueBudget, acquire_action_conc_and_recheck_quota,
    action_failure_report, build_sanitized_codex_op_headers, classify_action_failed_node,
    codex_vm_is_free_plan, codex_workspace_privacy_enabled, desensitize_action_terminal_outcome,
    header_trimmed, is_failoverable_action_status, is_failoverable_gemini_image_response,
    parse_json_object_or_400, parse_retry_after_header, prepare_redacted_action_body,
};
#[cfg(test)]
use action_common::{
    clamp_utf8_tail_8kb, extract_action_pre_dispatch_text, resolve_action_session_identity,
};

pub use codex_ops::handle_alpha_search;
#[cfg(test)]
pub(crate) use codex_ops::observe_image_response;
use codex_ops::{
    CodexAccountOpSpec, execute_codex_account_op_stream_with_failover,
    execute_codex_account_op_with_failover,
};

use image_bridge::{
    ImageBridgeRendered, images_request_from_turn, map_remote_image_materialize_error,
    materialize_images_request_body, render_image_model_answer,
};

#[cfg(test)]
use image_params::parse_aspect_or_size_to_agy_ratio;
pub(crate) use image_params::split_multipart_form;
use image_params::{
    CodexImageStreamEvidence, body_has_gif_data_url, canonicalize_gemini_image_model,
    forward_codex_image_quota_headers, is_gemini_routed_image_model,
    normalize_gemini_image_outbound_body, payload_image_count,
};
pub use image_params::{is_multipart_form_data, normalize_image_edit_body};

pub(crate) use images::handle_image_model_bridge;
pub use images::{handle_images, prepare_image_acquire};

use models_catalog::resolve_pool_for_models_or_usage;
pub use models_catalog::{ModelsEndpointRoute, handle_models_route, parse_models_route};
#[cfg(test)]
use models_catalog::{
    build_api_endpoints_catalog, build_gpt_public_and_image_models, default_gpt_seed_models,
    model_ids_for_api_endpoint,
};
pub(crate) use models_catalog::{image_models_response, probed_gemini_accounts};

pub(crate) use self_service::percent_decode;
pub use self_service::{
    InvalidCursorError, decode_base64url, decode_cursor, encode_base64_std, encode_base64_with,
    encode_base64url_nopad, encode_cursor, handle_me_quota, handle_me_usage, report_timezone,
    zoned_day_start_ms,
};
use self_service::{parse_iso_timestamp, parse_query_params};

pub use user_usage::handle_user_usage;
#[cfg(test)]
use user_usage::{
    UsagePlatformParam, resolve_api_endpoint_usage_platform, resolve_usage_allowed_node_keys,
    resolve_usage_explain_pool_id, usage_candidate_families,
};

#[cfg(test)]
use axum::http::header::HeaderValue;
#[cfg(test)]
use axum::http::{HeaderMap, StatusCode};
#[cfg(test)]
use compact_str::CompactString;
#[cfg(test)]
use gateway_ir::WireProtocol;
#[cfg(test)]
use gateway_store::{
    ApiKeyAuthRecord, FleetSnapshotStore, NO_ELIGIBLE_NODE_SENTINEL, VmRuntimeRecord,
};
#[cfg(test)]
use scheduler_proto::{
    AcquireRequest, ApiKeyScope, BackendNodeConfig, ErrorClass, ModelFamily, NodeType, PoolConfig,
    Provider,
};
#[cfg(test)]
use serde_json::json;
#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
mod models_catalog_tests;
#[cfg(test)]
mod tests;
