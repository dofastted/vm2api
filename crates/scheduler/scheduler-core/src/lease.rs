use crate::session_gate::GateToken;
use compact_str::CompactString;
use scheduler_proto::{
    AcquireResponse, LeaseId, ModelFamily, NodeKey, NodeType, PoolId, Provider, RequestId,
    ScopedSessionKey,
};

pub const IDEMPOTENCY_TTL_MS: u64 = 60_000;

#[derive(Debug)]
pub(crate) struct SessionAncestor {
    pub session_id: CompactString,
    pub raw: Option<CompactString>,
    pub parent: Option<std::sync::Arc<Self>>,
}

impl SessionAncestor {
    pub fn find(self: &std::sync::Arc<Self>, id: &str) -> Option<std::sync::Arc<Self>> {
        std::iter::successors(Some(self), |entry| entry.parent.as_ref())
            .find(|entry| entry.session_id == id || entry.raw.as_deref() == Some(id))
            .cloned()
    }
}

/// Immutable `(gate_key, gate_token)` is inherited verbatim by `/schedule/switch` without releasing `SessionGate`.
#[derive(Clone, Debug)]
pub struct ActiveLease {
    /// Serialize sticky publication with release/switch without holding a DashMap shard.
    pub(crate) lifecycle: std::sync::Arc<parking_lot::Mutex<SessionPublication>>,
    pub codex_grant: scheduler_proto::CodexGrant,
    pub(crate) credential_epoch: u64,
    pub image_scope: Option<Box<scheduler_proto::ApiKeyScope>>,
    pub lease_id: LeaseId,
    pub request_id: RequestId,
    pub attempt_no: u32,
    pub controller_epoch: CompactString,
    pub origin_pool_id: PoolId,
    pub resolved_pool_id: PoolId,
    pub model: CompactString,
    pub input_audio: bool,
    pub model_group: Option<CompactString>,
    pub model_family: ModelFamily,
    pub settings_family: ModelFamily,
    pub quota_group: Option<CompactString>,
    pub provider: Provider,
    pub node_key: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    pub session_key: ScopedSessionKey,
    pub(crate) unverified_parent: bool,
    pub raw_session_id: Option<CompactString>,
    pub session_id_source: Option<CompactString>,
    pub parent_session_key: Option<ScopedSessionKey>,
    pub(crate) ancestors: Option<std::sync::Arc<SessionAncestor>>,
    pub machine_id: Option<CompactString>,
    pub daily_account_key: Option<CompactString>,
    pub daily_image_account_key: Option<CompactString>,
    pub account_key: Option<CompactString>,
    pub is_ephemeral_probe: bool,
    pub is_probe_one: bool,
    pub stood_in: bool,
    pub preserve_machine_home: bool,
    /// Borrowed while session home was model-gated; commit must not move the session pin.
    pub keep_session_pin: bool,
    pub prior_node_key: Option<NodeKey>,
    pub prior_generation: u64,
    pub parent_node_key: Option<NodeKey>,
    pub reset_generation: u64,
    pub target_generation: u64,
    pub committed: bool,
    pub strict_session_overflow: bool,
    pub gate_hold: Option<(ScopedSessionKey, GateToken)>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SessionPublication {
    #[default]
    None,
    LinkOnly,
    Sticky,
    /// The primary lease remains the sole publisher of the sticky binding.
    CodexBranch {
        holder: GateToken,
        followup: Option<[u8; 32]>,
    },
}

#[derive(Clone, Debug)]
pub struct CachedLeaseReply {
    pub response: AcquireResponse,
    pub expires_at_ms: u64,
}
