use super::{SchedulerEngine, SessionLink};
use crate::affinity::SessionStick;
use crate::lease::{ActiveLease, SessionAncestor};
use scheduler_proto::{ScopedSessionKey, StickyQuery};
use std::sync::Arc;

impl SchedulerEngine {
    pub(super) fn publish_session_link(
        &self,
        lease: &ActiveLease,
        sticky: Option<&SessionStick>,
        expires_at_ms: u64,
    ) {
        let key = &lease.session_key;
        if key.api_key_id.is_empty() || key.session_id.is_empty() {
            return;
        }
        let (raw, root) = match sticky {
            Some(stick) => (
                stick.raw_session_id.as_ref(),
                stick.root_session_id.as_ref(),
            ),
            None => (
                lease.raw_session_id.as_ref(),
                lease.parent_session_key.as_ref().map(|k| &k.session_id),
            ),
        };
        let alias = raw.filter(|id| **id != key.session_id);
        if root.is_none() {
            self.clear_link(key, |_| true);
            if alias.is_none() {
                return;
            }
        }
        let path = Arc::new(SessionAncestor {
            session_id: key.session_id.clone(),
            raw: raw.cloned(),
            parent: lease.ancestors.clone(),
        });
        let link = SessionLink {
            root: ScopedSessionKey {
                session_id: root.unwrap_or(&key.session_id).clone(),
                ..key.clone()
            },
            path,
            expires_at_ms,
            unbound: sticky.is_none().then(|| {
                Arc::new(super::LinkOwner {
                    node_key: lease.node_key.clone(),
                    node_type: lease.node_type,
                    node_id: lease.node_id.clone(),
                    machine_id: lease.machine_id.clone(),
                })
            }),
            publisher: Arc::downgrade(&lease.lifecycle),
        };
        if let Some(id) = alias {
            let lookup = ScopedSessionKey {
                session_id: id.clone(),
                ..key.clone()
            };
            self.session_links.insert(lookup, link.clone());
        }
        if root.is_some() {
            self.session_links.insert(key.clone(), link);
        }
    }

    pub(super) fn clear_link(
        &self,
        key: &ScopedSessionKey,
        matches: impl FnOnce(&SessionLink) -> bool,
    ) {
        self.session_links.remove_if(key, |_, link| matches(link));
    }

    pub(super) fn clear_unbound_links(&self, q: &StickyQuery) {
        self.session_links.retain(|key, link| {
            let Some(owner) = &link.unbound else {
                return true;
            };
            let id = &link.path.session_id;
            if q.pool_id.as_ref().is_some_and(|p| *p != key.pool_id)
                || q.model_family.is_some_and(|f| f != key.model_family)
                || q.session_id.as_ref().is_some_and(|s| s != id)
                || q.machine_id
                    .as_ref()
                    .is_some_and(|m| owner.machine_id.as_ref() != Some(m))
                || !q.matches_binding(id, owner.node_type, &owner.node_id, &owner.node_key)
            {
                return true;
            }
            false
        });
    }
}
