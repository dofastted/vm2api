//! Cross-process capacity. A grant belongs to exactly one scheduler lease.
//! The implementor must undo a cancelled claim and fence all releases by owner.
use scheduler_proto::NodeKey;
use std::future::Future;
use std::pin::Pin;
use tokio::sync::broadcast;

pub trait ExecutionPermit: Send + Sync {
    /// Only explicit release returns capacity. A dropped, authorized permit
    /// must stay fenced until the previous execution can be reconciled.
    fn release(self: Box<Self>);

    /// The local session check rejected this grant. Queue cleanup before
    /// returning the future, even if the caller subsequently cancels it.
    /// Success means the previous owner is absent on the board.
    fn release_unbound(self: Box<Self>) -> ReleaseAck;
}

#[derive(Debug)]
pub struct ExecutionUnavailable;

pub type ReleaseAck = Pin<Box<dyn Future<Output = Result<(), ExecutionUnavailable>> + Send>>;

pub type Claim<'a> = Pin<
    Box<
        dyn Future<Output = Result<Option<Box<dyn ExecutionPermit>>, ExecutionUnavailable>>
            + Send
            + 'a,
    >,
>;

/// A request can wait on several compatible nodes but can obtain only one
/// permit. Keep its place across unsuccessful cross-process races.
pub trait ExecutionWait: Send + Sync {
    fn update(&mut self, nodes: &[NodeKey]);
    fn retry_ready(&self, node: &NodeKey) -> bool;
}

pub trait ExecutionBoard: Send + Sync {
    fn claim<'a>(&'a self, node: &'a NodeKey, capacity: u32) -> Claim<'a>;
    /// `overflow` lets this one request exceed `capacity`, which every gateway
    /// must keep passing unchanged. Zero for all but returning sessions.
    fn claim_for_request<'a>(
        &'a self,
        node: &'a NodeKey,
        capacity: u32,
        overflow: u32,
        _request_id: &'a str,
    ) -> Claim<'a> {
        self.claim(node, capacity.saturating_add(overflow))
    }
    /// Advisory only. Never use a hint to issue a permit, or to skip the
    /// last candidate when there is no other compatible destination.
    fn prefer_alternative(&self, _node: &NodeKey, _capacity: u32) -> bool {
        false
    }
    /// A notification is a hint to re-run authorization, never a grant.
    fn listen(&self) -> broadcast::Receiver<NodeKey>;
    fn waiter(&self) -> Option<Box<dyn ExecutionWait + '_>> {
        None
    }
}
