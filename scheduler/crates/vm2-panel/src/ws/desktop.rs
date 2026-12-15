//! Slot remote desktop (`/api/panel/vms/:id/desktop/ws`): port of `createSlotDesktop`'s ticket,
//! upgrade and viewer bridge (`slot-desktop.mjs:338-506`).
//!
//! noVNC speaks raw RFB: subprotocol `binary` (chosen when offered), every client message (text
//! or binary) is forwarded as bytes, server output is binary. Up to 1 MiB of viewer input is
//! queued before the exec stream opens (overflow -> close 1009 `desktop_input_overflow`); attach
//! failure -> close 1011 `desktop_unavailable`; stream end -> close without a code. Dead peers
//! (3 missed protocol pongs, 20 s apart) are terminated. 8 viewers, 4 MiB max message.

use super::WsKind;
use super::console::{DesktopConsole, DesktopSlot, Refusal};
use crate::state::PanelState;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

pub const MAX_VIEWERS: usize = 8;
pub const MAX_EARLY_BYTES: usize = 1 << 20;
pub const MAX_MESSAGE: usize = 4 << 20;
pub const DEFAULT_HEARTBEAT: Duration = Duration::from_secs(20);
pub const SUBPROTOCOL: &str = "binary";

pub struct SlotDesktop {
    pub console: Arc<dyn DesktopConsole>,
    viewers: AtomicUsize,
    heartbeat: Duration,
}

impl SlotDesktop {
    pub fn new(console: Arc<dyn DesktopConsole>, heartbeat: Option<Duration>) -> Self {
        Self {
            console,
            viewers: AtomicUsize::new(0),
            heartbeat: heartbeat.unwrap_or(DEFAULT_HEARTBEAT),
        }
    }

    pub fn viewer_count(&self) -> usize {
        self.viewers.load(Ordering::Acquire)
    }

    /// `issueTicket(vmId)`.
    pub async fn issue_ticket(
        &self,
        state: &PanelState,
        vm_id: &str,
    ) -> Result<(String, i64), Refusal> {
        let slot = self.console.slot(vm_id);
        if let Some(r) = slot.unsupported() {
            return Err(r);
        }
        if slot != (DesktopSlot::Ok { enabled: true }) {
            return Err(Refusal::new(
                409,
                "desktop_disabled",
                "该槽未启用桌面，请先开启",
            ));
        }
        if self.viewer_count() >= MAX_VIEWERS {
            return Err(Refusal::new(
                429,
                "desktop_limit",
                format!("桌面会话已达上限 {MAX_VIEWERS}"),
            ));
        }
        self.console.ensure(vm_id).await?;
        state
            .tickets
            .issue(
                WsKind::SlotDesktop,
                vm_id,
                serde_json::Value::Null,
                None,
                state.now(),
            )
            .map_err(|_| Refusal::new(429, "desktop_limit", "桌面 ticket 过多，请稍后再试"))
    }

    /// `handleUpgrade` after the path matched: `Err(None)` = bad ticket, `Err(Some(status))`.
    pub fn admit(&self, state: &PanelState, vm_id: &str, query: &str) -> Result<(), Option<u16>> {
        let ticket = super::ticket_from_query(Some(query));
        if state
            .tickets
            .consume(&ticket, WsKind::SlotDesktop, vm_id, state.now())
            .is_none()
        {
            return Err(None);
        }
        if self.console.slot(vm_id).unsupported().is_some() {
            return Err(Some(404));
        }
        if self.viewer_count() >= MAX_VIEWERS {
            return Err(Some(429));
        }
        Ok(())
    }
}

struct ViewerGuard<'a>(&'a AtomicUsize);

impl Drop for ViewerGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn close(code: u16, reason: &'static str) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

/// `attach(ws, vm)`.
pub async fn attach(
    desktop: Arc<SlotDesktop>,
    state: PanelState,
    vm_id: String,
    socket: WebSocket,
) {
    desktop.viewers.fetch_add(1, Ordering::AcqRel);
    let _viewer = ViewerGuard(&desktop.viewers);
    let (mut tx, mut rx) = socket.split();
    let mut handover = state.streams.register();
    let hb = desktop.heartbeat;
    let mut beat = tokio::time::interval_at(tokio::time::Instant::now() + hb, hb);
    let mut missed = 0u32;
    let mut early: Vec<Bytes> = Vec::new();
    let mut early_bytes = 0usize;
    let open = desktop.console.open_rfb(&vm_id);
    tokio::pin!(open);
    let session = loop {
        tokio::select! {
            r = &mut open => break r,
            m = rx.next() => match m {
                Some(Ok(Message::Binary(b))) => {
                    early_bytes += b.len();
                    if early_bytes > MAX_EARLY_BYTES {
                        let _ = tx.send(close(1009, "desktop_input_overflow")).await;
                        return;
                    }
                    early.push(b);
                }
                Some(Ok(Message::Text(t))) => {
                    let b = Bytes::copy_from_slice(t.as_bytes());
                    early_bytes += b.len();
                    if early_bytes > MAX_EARLY_BYTES {
                        let _ = tx.send(close(1009, "desktop_input_overflow")).await;
                        return;
                    }
                    early.push(b);
                }
                Some(Ok(Message::Pong(_))) => missed = 0,
                Some(Ok(_)) => {}
                _ => return,
            },
            _ = beat.tick() => {
                if missed >= 3 {
                    return;
                }
                missed += 1;
                if tx.send(Message::Ping(Bytes::new())).await.is_err() {
                    return;
                }
            }
            _ = handover.closed() => {
                let _ = tx.send(close(1001, "")).await;
                return;
            }
        }
    };
    let mut session = match session {
        Ok(s) => s,
        Err(_) => {
            let _ = tx.send(close(1011, "desktop_unavailable")).await;
            return;
        }
    };
    for b in early.drain(..) {
        let _ = session.input.send(b).await;
    }
    loop {
        tokio::select! {
            m = rx.next() => match m {
                Some(Ok(Message::Binary(b))) => {
                    let _ = session.input.send(b).await;
                }
                Some(Ok(Message::Text(t))) => {
                    let _ = session.input.send(Bytes::copy_from_slice(t.as_bytes())).await;
                }
                Some(Ok(Message::Pong(_))) => missed = 0,
                Some(Ok(_)) => {}
                _ => return,
            },
            o = session.output.recv() => match o {
                Some(chunk) => {
                    if tx.send(Message::Binary(chunk)).await.is_err() {
                        return;
                    }
                }
                None => {
                    // `close()` -> `ws.close()` (no status code).
                    let _ = tx.send(Message::Close(None)).await;
                    return;
                }
            },
            _ = beat.tick() => {
                if missed >= 3 {
                    return;
                }
                missed += 1;
                if tx.send(Message::Ping(Bytes::new())).await.is_err() {
                    return;
                }
            }
            _ = handover.closed() => {
                let _ = tx.send(close(1001, "")).await;
                return;
            }
        }
    }
}
