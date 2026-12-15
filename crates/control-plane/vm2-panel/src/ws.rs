//! WebSocket plumbing: one-time tickets and upgrade routing.
//!
//! The four panel WebSockets never see the session: `POST .../shell-ticket` (and friends) mint a
//! 30-second single-use ticket bound to one resource, and the upgrade presents `?ticket=`
//! (`slot-shell.mjs:333-363`, same shape in slot-desktop / gemini terminal / cluster shell).
//! A ticket is burned on first use whether or not it matches. Upgrade dispatch order follows
//! `server.mjs:3227-3236`: gemini terminal -> cluster shell -> slot desktop -> slot shell.

pub mod console;
pub mod desktop;
pub mod node;
pub mod shell;

use crate::jscompat_local::random_bytes;
use base64::Engine as _;
use parking_lot::Mutex;
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

pub const TICKET_TTL_MS: i64 = 30_000;
/// Outstanding-ticket cap of slot shell, slot desktop and gemini terminal (each its own map in
/// Node). The cluster node shell has no cap in Node (`cluster-manager.mjs:1228-1235`); Rust caps it
/// at the same 64 (DIFFERENCES.md).
pub const MAX_TICKETS: usize = 64;

/// The four ticketed WebSockets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WsKind {
    GeminiTerminal,
    ClusterShell,
    SlotDesktop,
    SlotShell,
}

static GEMINI_TERMINAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/gemini/environments/([^/]+)/terminal/ws$").unwrap());
static CLUSTER_SHELL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/cluster/nodes/([a-z0-9-]{1,64})/shell$").unwrap());
static SLOT_DESKTOP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/vms/([^/]+)/desktop/ws$").unwrap());
static SLOT_SHELL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/vms/([^/]+)/shell$").unwrap());

/// Which WebSocket (if any) an upgrade path belongs to, and its raw resource id.
pub fn classify_upgrade(path: &str) -> Option<(WsKind, String)> {
    for (kind, re) in [
        (WsKind::GeminiTerminal, &*GEMINI_TERMINAL),
        (WsKind::ClusterShell, &*CLUSTER_SHELL),
        (WsKind::SlotDesktop, &*SLOT_DESKTOP),
        (WsKind::SlotShell, &*SLOT_SHELL),
    ] {
        if let Some(c) = re.captures(path) {
            let id = crate::jscompat_local::decode_uri_component(&c[1])
                .unwrap_or_else(|| c[1].to_owned());
            return Some((kind, id));
        }
    }
    None
}

/// What a ticket was minted for.
#[derive(Clone, Debug, PartialEq)]
pub struct TicketEntry {
    pub kind: WsKind,
    pub resource_id: String,
    pub exp: i64,
    /// Handler-specific flags (e.g. slot shell `login`), plus the actor that asked for it.
    pub data: serde_json::Value,
    pub actor: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicketError {
    /// 429 `shell_limit` (too many outstanding tickets).
    TooMany,
}

/// In-memory ticket store, one per process (tickets are not shared across a handover).
#[derive(Default)]
pub struct TicketStore {
    tickets: Mutex<HashMap<String, TicketEntry>>,
}

impl TicketStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mint a ticket; returns `(ticket, expires_in_seconds)`.
    pub fn issue(
        &self,
        kind: WsKind,
        resource_id: &str,
        data: serde_json::Value,
        actor: Option<String>,
        now: i64,
    ) -> Result<(String, i64), TicketError> {
        let mut g = self.tickets.lock();
        // `for (const [t, v] of tickets) if (v.exp <= now) tickets.delete(t)`.
        g.retain(|_, v| v.exp > now);
        let outstanding = g.values().filter(|v| v.kind == kind).count();
        if outstanding >= MAX_TICKETS {
            return Err(TicketError::TooMany);
        }
        let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes::<24>());
        g.insert(
            ticket.clone(),
            TicketEntry {
                kind,
                resource_id: resource_id.to_owned(),
                exp: now + TICKET_TTL_MS,
                data,
                actor,
            },
        );
        Ok((ticket, TICKET_TTL_MS / 1000))
    }

    /// Single use: burned whether or not it matches.
    pub fn consume(
        &self,
        ticket: &str,
        kind: WsKind,
        resource_id: &str,
        now: i64,
    ) -> Option<TicketEntry> {
        let entry = self.tickets.lock().remove(ticket)?;
        if entry.kind != kind || entry.resource_id != resource_id || entry.exp <= now {
            return None;
        }
        Some(entry)
    }

    pub fn len(&self) -> usize {
        self.tickets.lock().len()
    }

    /// Outstanding (unexpired, unused) tickets of one kind.
    pub fn outstanding(&self, kind: WsKind, now: i64) -> usize {
        self.tickets
            .lock()
            .values()
            .filter(|v| v.kind == kind && v.exp > now)
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drop every unused ticket of `kind` minted for `resource_id` (cluster-manager.mjs:878: a
    /// node connection edit revokes that node's outstanding shell tickets). Returns how many.
    pub fn revoke_target(&self, kind: WsKind, resource_id: &str) -> usize {
        let mut g = self.tickets.lock();
        let before = g.len();
        g.retain(|_, v| !(v.kind == kind && v.resource_id == resource_id));
        before - g.len()
    }
}

/// `?ticket=` from a query string (form-decoded, first occurrence; missing -> empty).
pub fn ticket_from_query(query: Option<&str>) -> String {
    let Some(q) = query else { return String::new() };
    url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| k == "ticket")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}
