//! Cross-process capacity: undo cancelled claims and fence releases by owner.
use scheduler_proto::NodeKey;
use std::future::Future;
use std::pin::Pin;
use tokio::sync::broadcast;

pub trait ExecutionPermit: Send + Sync {
    /// Only explicit release returns capacity; a dropped authorized permit stays fenced until reconciled.
    fn release(self: Box<Self>);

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

pub trait ExecutionWait: Send + Sync {
    fn update(&mut self, nodes: &[NodeKey]);
    fn retry_ready(&self, node: &NodeKey) -> bool;
    /// `full` must only contain board-full nodes; queuing unusable nodes stalls later tickets.
    fn update_full(&mut self, blocked: &[NodeKey], _full: &[NodeKey]) {
        self.update(blocked);
    }
    fn ticket(&self) -> u64 {
        0
    }
    fn take_turns(&mut self) -> Vec<NodeKey> {
        Vec::new()
    }
}

pub trait ExecutionBoard: Send + Sync {
    fn claim<'a>(&'a self, node: &'a NodeKey, capacity: u32) -> Claim<'a>;
    fn claim_for_request<'a>(
        &'a self,
        node: &'a NodeKey,
        capacity: u32,
        overflow: u32,
        _request_id: &'a str,
    ) -> Claim<'a> {
        self.claim(node, capacity.saturating_add(overflow))
    }
    fn shares_queue(&self) -> bool {
        false
    }
    fn claim_waiting<'a>(
        &'a self,
        node: &'a NodeKey,
        capacity: u32,
        overflow: u32,
        request_id: &'a str,
        _ticket: u64,
        _offered: bool,
    ) -> Claim<'a> {
        self.claim_for_request(node, capacity, overflow, request_id)
    }
    /// Advisory only; never issue a permit or skip the sole compatible candidate from this hint.
    fn prefer_alternative(&self, _node: &NodeKey, _capacity: u32) -> bool {
        false
    }
    fn listen(&self) -> broadcast::Receiver<NodeKey>;
    fn waiter(&self) -> Option<Box<dyn ExecutionWait + '_>> {
        None
    }
}
