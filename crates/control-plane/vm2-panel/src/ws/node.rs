use super::console::{NodeConsole, NodeShellEvent, NodeShellInput};
use super::shell::{ClientFrame, MAX_PENDING, clamp_int, parse_client_frame};
use crate::state::PanelState;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::mpsc;

fn close(code: u16) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: "".into(),
    }))
}

fn error_frame(message: &str) -> Message {
    Message::Text(
        json!({ "t": "error", "message": message })
            .to_string()
            .into(),
    )
}

async fn apply(input: &mpsc::Sender<NodeShellInput>, f: ClientFrame) {
    match f {
        ClientFrame::Data(d) => {
            let _ = input.send(NodeShellInput::Data(Bytes::from(d))).await;
        }
        ClientFrame::Resize(c, r) => {
            let rows = clamp_int(r.as_ref(), 5, 200, 24) as u32;
            let cols = clamp_int(c.as_ref(), 10, 500, 80) as u32;
            let _ = input.send(NodeShellInput::Window { cols, rows }).await;
        }
        ClientFrame::Ping | ClientFrame::Other => {}
    }
}

pub async fn attach(
    console: Arc<dyn NodeConsole>,
    state: PanelState,
    node_id: String,
    cols: u32,
    rows: u32,
    socket: WebSocket,
) {
    let (mut tx, mut rx) = socket.split();
    let mut handover = state.streams.register();
    let mut pending: Vec<ClientFrame> = Vec::new();
    let open = console.open_shell(&node_id, cols, rows);
    tokio::pin!(open);
    let opened = loop {
        tokio::select! {
            r = &mut open => break Some(r),
            m = rx.next() => match m {
                Some(Ok(Message::Text(t))) => {
                    if let Some(f) = parse_client_frame(&t) {
                        if pending.len() < MAX_PENDING {
                            pending.push(f);
                        }
                    }
                }
                Some(Ok(_)) => {}
                _ => break None,
            },
            _ = handover.closed() => break None,
        }
    };
    let Some(opened) = opened else {
        // Client closed before shell opened; await and drop the opened shell to clean up.
        drop((&mut open).await);
        return;
    };
    let mut shell = match opened {
        Ok(s) => s,
        Err(msg) => {
            let _ = tx.send(error_frame(&msg)).await;
            let _ = tx.send(close(1011)).await;
            return;
        }
    };
    for f in pending.drain(..) {
        apply(&shell.input, f).await;
    }
    loop {
        tokio::select! {
            m = rx.next() => match m {
                Some(Ok(Message::Text(t))) => {
                    if let Some(f) = parse_client_frame(&t) {
                        apply(&shell.input, f).await;
                    }
                }
                Some(Ok(_)) => {}
                _ => return,
            },
            ev = shell.output.recv() => match ev {
                Some(NodeShellEvent::Data(chunk)) => {
                    if tx.send(Message::Binary(chunk)).await.is_err() {
                        return;
                    }
                }
                Some(NodeShellEvent::Exit(code)) => {
                    let _ = tx
                        .send(Message::Text(json!({ "t": "exit", "code": code }).to_string().into()))
                        .await;
                }
                Some(NodeShellEvent::Error(msg)) => {
                    let msg = if msg.is_empty() { "shell stream error".to_owned() } else { msg };
                    let _ = tx.send(error_frame(&msg)).await;
                    let _ = tx.send(close(1011)).await;
                    return;
                }
                None => {
                    let _ = tx.send(close(1000)).await;
                    return;
                }
            },
            _ = handover.closed() => {
                let _ = tx.send(close(1001)).await;
                return;
            }
        }
    }
}
