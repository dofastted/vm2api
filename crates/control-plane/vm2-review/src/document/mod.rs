//! Stage S7/S9 input: the classifier documents (`vm2api-policy-v1` JSON) and their readers.

mod active;
mod bounded;
mod read;
mod v1;
mod v2;

pub(crate) use active::select_active_review;
pub use active::{ACTIVE_REVIEW_MAX_CHARS, ActiveReview, ToolIndex, bounded_active_review};
pub use bounded::{bounded_policy_document, clip, slice_jev_state};
pub use read::{map_policy_document, read_policy_document};
pub use v1::{
    HardView, JEV_USER_ONLY_MAX_TOKENS, Omitted, adopts_tool_reference,
    append_gemini_tool_evidence, hard_policy_views, is_negated_policy_match,
    is_policy_term_discussion, jev_document, jev_model_document, jev_model_document_with_tools,
    jev_user_only_document, policy_document, policy_intent_text,
};
pub use v2::{
    ASSISTANT_CONTEXT_MAX, ASSISTANT_CONTEXT_SHORT, CLIENT_AUTHORED_BUDGET, CLIENT_ENVIRONMENT_MAX,
    CLIENT_SYSTEM_BUDGET, CLIENT_SYSTEM_FIRST_TAIL, CLIENT_SYSTEM_HEAD, CLIENT_SYSTEM_REST_TAIL,
    COMPACTION_SUMMARY_MAX, HistoryMode, V2Options, cap_client_authored, condense_client_system,
    needs_assistant_context, policy_document_v2, policy_document_v2_object, source_summary_v2,
    source_summary_v2_of,
};

pub use crate::node_consts::policy_document::{DOCUMENT_KIND, POLICY_SOURCE_INSTRUCTION};
