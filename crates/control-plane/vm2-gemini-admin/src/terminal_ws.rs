//! The Gemini terminal on the panel's WebSocket plumbing (vm2-panel `WsAttach`): the panel mints
//! and burns the one-time ticket (`TicketStore`, kind `GeminiTerminal`), this adapter claims the
//! session slot (429 when full) and runs [`TerminalBridge::run_session`] over the axum socket.

use crate::collab::TerminalTickets;
use crate::error::PanelError;
use crate::terminal::{InFrame, TerminalBridge, TerminalSocket};
use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::http::StatusCode;
use serde_json::Value;
use std::sync::Arc;
use vm2_panel::handlers::ws::WsAttach;
use vm2_panel::ws::{TicketEntry, TicketError, TicketStore, WsKind};

/// `POST /environments/:id/terminal-ticket` minting into the panel's ticket store.
pub struct PanelTerminalTickets {
    pub bridge: Arc<TerminalBridge>,
    pub tickets: Arc<dyn Fn() -> Option<Arc<TicketStore>> + Send + Sync>,
    pub clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

#[async_trait]
impl TerminalTickets for PanelTerminalTickets {
    async fn issue_ticket(&self, env_id: &str, login: bool) -> Result<Value, PanelError> {
        let Some(store) = (self.tickets)() else {
            return self.bridge.issue_ticket(env_id, login).await;
        };
        self.bridge.check_ticket(env_id, login).await?;
        match store.issue(
            WsKind::GeminiTerminal,
            env_id,
            crate::terminal::ticket_data(login),
            None,
            (self.clock)(),
        ) {
            Ok((ticket, expires_in)) => {
                Ok(crate::terminal::ticket_answer(ticket, expires_in, login))
            }
            Err(TicketError::TooMany) => {
                let mut e = crate::gemini_host::GeminiError::coded("gemini_terminal_limit", 0);
                e.status = None;
                Err(e.into())
            }
        }
    }
}

#[async_trait]
impl TerminalTickets for TerminalBridge {
    async fn issue_ticket(&self, env_id: &str, login: bool) -> Result<Value, PanelError> {
        TerminalBridge::issue_ticket(self, env_id, login).await
    }
}

/// `WsAttach` for `/api/panel/gemini/environments/:id/terminal/ws`.
pub struct GeminiTerminalWs {
    pub bridge: Arc<TerminalBridge>,
}

#[async_trait]
impl WsAttach for GeminiTerminalWs {
    async fn admit(&self, entry: &TicketEntry, _query: &str) -> Result<(), StatusCode> {
        if entry.kind != WsKind::GeminiTerminal {
            return Err(StatusCode::NOT_FOUND);
        }
        self.bridge
            .claim_session(&entry.resource_id)
            .map_err(|_| StatusCode::TOO_MANY_REQUESTS)
    }

    async fn attach(&self, entry: TicketEntry, query: String, socket: WebSocket) {
        let mut ws = AxumSocket { socket, open: true };
        let login = crate::terminal::ticket_login(&entry.data);
        self.bridge
            .run_session(&entry.resource_id, &query, login, &mut ws)
            .await;
    }
}

struct AxumSocket {
    socket: WebSocket,
    open: bool,
}

#[async_trait]
impl TerminalSocket for AxumSocket {
    async fn recv(&mut self) -> Option<InFrame> {
        if !self.open {
            return std::future::pending().await;
        }
        loop {
            let msg = match self.socket.recv().await {
                Some(Ok(m)) => m,
                Some(Err(_)) | None => {
                    self.open = false;
                    return None;
                }
            };
            return Some(match msg {
                Message::Text(t) => InFrame::Text(t.as_str().to_owned()),
                Message::Binary(b) => InFrame::Binary(b.to_vec()),
                Message::Pong(_) => InFrame::Pong,
                Message::Ping(_) => continue,
                Message::Close(_) => {
                    self.open = false;
                    InFrame::Close
                }
            });
        }
    }

    async fn send_text(&mut self, text: String) -> bool {
        self.open && self.socket.send(Message::Text(text.into())).await.is_ok()
    }

    async fn send_binary(&mut self, data: Vec<u8>) -> bool {
        self.open
            && self
                .socket
                .send(Message::Binary(Bytes::from(data)))
                .await
                .is_ok()
    }

    async fn ping(&mut self) -> bool {
        self.open && self.socket.send(Message::Ping(Bytes::new())).await.is_ok()
    }

    async fn close(&mut self, code: u16) {
        if !self.open {
            return;
        }
        self.open = false;
        let frame = CloseFrame {
            code,
            reason: "".into(),
        };
        let _ = self.socket.send(Message::Close(Some(frame))).await;
    }

    async fn terminate(&mut self) {
        // Dropping the socket (when the session returns) ends the TCP connection; no close frame.
        self.open = false;
    }
}
