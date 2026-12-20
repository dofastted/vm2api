use super::{SchedulerEngine, SessionLink};
use crate::affinity::SessionStick;
use crate::lease::{ActiveLease, SessionAncestor};
use scheduler_proto::{
    AdmissionDelta, AdmissionKey, ScopedSessionKey, SessionLinkDto, StickyQuery,
};
use std::sync::Arc;

impl SchedulerEngine {
    // The lookup shard linearizes competing publishers, including a raw ID
    // shared by different scheduling keys in the very same millisecond.
    fn publish_lookup(&self, key: ScopedSessionKey, link: SessionLink, dto: &SessionLinkDto) {
        let mut slot = self
            .session_links
            .entry(key.clone())
            .or_insert_with(|| link.clone());
        let expires_at_ms = slot.expires_at_ms.max(link.expires_at_ms);
        *slot = link;
        self.delta_ring.record_admission(AdmissionDelta {
            key: AdmissionKey::Session(key),
            expires_at_ms,
            link: Some(dto.clone()),
        });
    }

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
        let dto = SessionLinkDto {
            root: root.unwrap_or(&key.session_id).clone(),
            path: std::iter::successors(Some(&path), |p| p.parent.as_ref())
                .map(|p| (p.session_id.clone(), p.raw.clone()))
                .collect(),
            node_key: lease.node_key.clone(),
            node_type: lease.node_type,
            node_id: lease.node_id.clone(),
            machine_id: lease.machine_id.clone(),
            generation: sticky.map(|s| s.generation),
            expires_at_ms,
        };
        let link = SessionLink {
            root: ScopedSessionKey {
                session_id: dto.root.clone(),
                ..key.clone()
            },
            path,
            expires_at_ms,
            unbound: sticky.is_none().then(|| Arc::new(dto.clone())),
            publisher: Arc::downgrade(&lease.lifecycle),
        };
        if let Some(id) = alias {
            let lookup = ScopedSessionKey {
                session_id: id.clone(),
                ..key.clone()
            };
            self.publish_lookup(lookup, link.clone(), &dto);
        }
        if root.is_some() {
            self.publish_lookup(key.clone(), link, &dto);
        }
    }

    pub(super) fn clear_link(
        &self,
        key: &ScopedSessionKey,
        matches: impl FnOnce(&SessionLink) -> bool,
    ) {
        self.session_links.remove_if(key, |_, link| {
            if !matches(link) {
                return false;
            }
            self.delta_ring.record_admission(AdmissionDelta {
                key: AdmissionKey::Session(key.clone()),
                expires_at_ms: link.expires_at_ms,
                link: None,
            });
            true
        });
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
            self.delta_ring.record_admission(AdmissionDelta {
                key: AdmissionKey::Session(key.clone()),
                expires_at_ms: link.expires_at_ms,
                link: None,
            });
            false
        });
    }

    // Pre-055 producers only supplied the normalized root and optional raw ID.
    pub(super) fn import_binding_link(&self, key: &ScopedSessionKey, stick: &SessionStick) {
        let root = stick.root_session_id.as_ref();
        let raw = stick
            .raw_session_id
            .as_ref()
            .filter(|id| **id != key.session_id);
        if root.is_none() {
            self.session_links.remove(key);
            if raw.is_none() {
                return;
            }
        }
        let link = SessionLink {
            path: Arc::new(SessionAncestor {
                session_id: key.session_id.clone(),
                raw: raw.cloned(),
                parent: None,
            }),
            root: ScopedSessionKey {
                session_id: root.unwrap_or(&key.session_id).clone(),
                ..key.clone()
            },
            expires_at_ms: stick.expires_at_ms,
            unbound: None,
            publisher: Default::default(),
        };
        if let Some(id) = raw {
            self.session_links.insert(
                ScopedSessionKey {
                    session_id: id.clone(),
                    ..key.clone()
                },
                link.clone(),
            );
        }
        if root.is_some() {
            self.session_links.insert(key.clone(), link);
        }
    }

    pub(super) fn restore_lookup(
        &self,
        key: &ScopedSessionKey,
        dto: Option<&SessionLinkDto>,
        now: u64,
    ) {
        if key.api_key_id.is_empty() {
            return;
        }
        // A cleared or shorter-lived winner still suppresses the fallback
        // inferred from an older binding. Never route on a link by itself.
        self.session_links.remove(key);
        let Some(dto) = dto.filter(|row| row.expires_at_ms > now) else {
            return;
        };
        let Some((id, raw)) = dto.path.first() else {
            return;
        };
        if *id != key.session_id && raw.as_ref() != Some(&key.session_id) {
            return;
        }
        if let Some(generation) = dto.generation {
            let owner = ScopedSessionKey {
                session_id: id.clone(),
                ..key.clone()
            };
            if !self.session_sticks.get(&owner).is_some_and(|stick| {
                stick.generation == generation
                    && stick.raw_session_id == *raw
                    && *stick.root_session_id.as_ref().unwrap_or(id) == dto.root
                    && stick.expires_at_ms > now
            }) {
                return;
            }
        } else if !self
            .config
            .load()
            .is_enabled_member(&key.pool_id, &dto.node_key)
        {
            return;
        }
        let mut path = None;
        for (session_id, raw) in dto.path.iter().rev() {
            path = Some(Arc::new(SessionAncestor {
                session_id: session_id.clone(),
                raw: raw.clone(),
                parent: path,
            }));
        }
        if let Some(path) = path {
            self.session_links.insert(
                key.clone(),
                SessionLink {
                    path,
                    root: ScopedSessionKey {
                        session_id: dto.root.clone(),
                        ..key.clone()
                    },
                    expires_at_ms: dto.expires_at_ms,
                    unbound: dto.generation.is_none().then(|| Arc::new(dto.clone())),
                    publisher: Default::default(),
                },
            );
        }
    }
}
