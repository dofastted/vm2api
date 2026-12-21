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
}

#[derive(Debug)]
pub struct ExecutionUnavailable;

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
    /// A notification is a hint to re-run authorization, never a grant.
    fn listen(&self) -> broadcast::Receiver<NodeKey>;
    fn waiter(&self) -> Option<Box<dyn ExecutionWait + '_>> {
        None
    }
}
