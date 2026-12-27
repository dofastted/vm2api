//! Slot terminal (`/api/panel/vms/:id/shell`): port of `createSlotShell` (`slot-shell.mjs:318-712`).
//!
//! Wire protocol (shared with the cluster node shell):
//! * client -> `{t:'d', d}` input · `{t:'r', c, r}` resize · `{t:'ping'}` keepalive (text JSON);
//!   binary client frames are ignored;
//! * server -> TTY output as **binary** frames · `{t:'pong'}` · `{t:'exit', code}` ·
//!   `{t:'error', message}` · `{t:'login', ok:true, official_cc_bootstrap}` (text JSON);
//! * closes: 1000 after `exit`, 1011 when the shell cannot open; a dead peer (missed protocol
//!   pongs: 3 x 20 s, login 20 x 15 s) is terminated without a close frame.
//!
//! Limits: 8 concurrent sessions (ticket and upgrade 429), one login session per slot (409),
//! 256 frames queued before the exec opens, 1 MiB max message.

use super::console::{
    ClaudeCheckError, ClaudeCheckReason, LoginCommit, SlotConsole, SlotShellCheck, SyncOutcome,
};
use super::{WsKind, ticket_from_query};
use crate::state::PanelState;
use crate::ws::console::Refusal;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

pub const MAX_SESSIONS: usize = 8;
pub const CREDENTIAL_SYNC_INTERVAL: Duration = Duration::from_secs(60);
pub const DEFAULT_HEARTBEAT: Duration = Duration::from_secs(20);
pub const LOGIN_HEARTBEAT: Duration = Duration::from_secs(15);
pub const DEFAULT_HEARTBEAT_MISS_LIMIT: u32 = 3;
pub const LOGIN_HEARTBEAT_MISS_LIMIT: u32 = 20;
pub const MAX_PENDING: usize = 256;
pub const MAX_MESSAGE: usize = 1 << 20;

pub const LOGIN_COMMIT_TIMEOUT_MESSAGE: &str = "凭证确认超时（节点链路无响应）。请稍后在实例详情确认凭证是否已写入；未写入则重新生成授权链接。";

/// `clampInt(v, lo, hi, dflt)`: `Number.parseInt(v, 10)` then clamp.
pub fn clamp_int(v: Option<&Value>, lo: i64, hi: i64, dflt: i64) -> i64 {
    let s = match v {
        None | Some(Value::Null) => return dflt,
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => crate::jscompat_local::js_number_string(n),
        Some(Value::Bool(b)) => b.to_string(),
        Some(other) => crate::jscompat_local::js_string(Some(other)),
    };
    match parse_int(&s) {
        Some(n) => n.clamp(lo, hi),
        None => dflt,
    }
}

/// `Number.parseInt(s, 10)`: leading whitespace, optional sign, leading digits.
fn parse_int(s: &str) -> Option<i64> {
    let t = crate::jscompat_local::js_trim(s);
    let (neg, rest) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    // Beyond i64 the clamp saturates anyway.
    let n = digits.parse::<i64>().unwrap_or(i64::MAX);
    Some(if neg { -n } else { n })
}

/// Query parameter as `url.searchParams.get(name)` (first occurrence, form-decoded).
pub fn query_param(query: &str, name: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

/// Process-wide slot shell state (`createSlotShell` closure: sessions, activeLogins, liveTokens).
pub struct SlotShell {
    pub console: Arc<dyn SlotConsole>,
    sessions: AtomicUsize,
    active_logins: Mutex<HashSet<String>>,
    live_tokens: Mutex<HashSet<String>>,
    heartbeat_override: Option<Duration>,
}

/// What the upgrade decided (`handleUpgrade`).
#[derive(Debug, PartialEq, Eq)]
pub enum ShellAdmit {
    /// Missing, expired, used or foreign ticket (`rejectUpgrade(socket, 401)`, built in `auth.rs`).
    BadTicket,
    Reject(u16),
    Accept(ShellSize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellSize {
    pub cols: u32,
    pub rows: u32,
    pub login: bool,
    pub actor: Option<String>,
}

impl SlotShell {
    pub fn new(console: Arc<dyn SlotConsole>, heartbeat_override: Option<Duration>) -> Self {
        Self {
            console,
            sessions: AtomicUsize::new(0),
            active_logins: Mutex::new(HashSet::new()),
            live_tokens: Mutex::new(HashSet::new()),
            heartbeat_override,
        }
    }

    pub fn session_count(&self) -> usize {
        self.sessions.load(Ordering::Acquire)
    }

    /// `liveShellTokens()` (the slot reaper must not kill these sessions' processes).
    pub fn live_tokens(&self) -> Vec<String> {
        self.live_tokens.lock().iter().cloned().collect()
    }

    /// `issueTicket(vmId, { login, actor })`: `(ticket, expires_in, cli_bin)`.
    pub fn issue_ticket(
        &self,
        state: &PanelState,
        vm_id: &str,
        login: bool,
        actor: &str,
    ) -> Result<(String, i64, Option<String>), Refusal> {
        let cli_bin = match self.console.check_shell(vm_id) {
            SlotShellCheck::Missing => {
                return Err(Refusal::new(404, "vm_not_found", "vm not found"));
            }
            SlotShellCheck::NoContainer => {
                return Err(Refusal::new(
                    409,
                    "no_container",
                    "GPT 实例没有容器，无法打开终端",
                ));
            }
            SlotShellCheck::NativeNode => {
                return Err(Refusal::new(
                    409,
                    "native_node_unsupported",
                    "此节点不支持 VM 终端",
                ));
            }
            SlotShellCheck::Ok {
                exit_ready,
                cli_bin,
            } => {
                if login && !exit_ready {
                    return Err(Refusal::new(
                        409,
                        "proxy_required",
                        "请先为实例绑定可用出口，再生成授权链接",
                    ));
                }
                cli_bin
            }
        };
        if login && self.active_logins.lock().contains(vm_id) {
            return Err(Refusal::new(
                409,
                "login_in_progress",
                "该实例已有正在进行的 Claude Code 授权会话",
            ));
        }
        if self.session_count() >= MAX_SESSIONS {
            return Err(Refusal::new(
                429,
                "shell_limit",
                format!("终端会话已达上限 {MAX_SESSIONS}"),
            ));
        }
        let data = json!({ "login": login });
        match state.tickets.issue(
            WsKind::SlotShell,
            vm_id,
            data,
            Some(actor.to_owned()),
            state.now(),
        ) {
            Ok((t, exp)) => Ok((t, exp, cli_bin)),
            Err(_) => Err(Refusal::new(
                429,
                "shell_limit",
                "终端 ticket 过多，请稍后再试",
            )),
        }
    }

    /// `handleUpgrade` after the path matched: ticket, slot, login flag, capacity.
    pub fn admit(&self, state: &PanelState, vm_id: &str, query: &str) -> ShellAdmit {
        let ticket = ticket_from_query(Some(query));
        let Some(entry) = state
            .tickets
            .consume(&ticket, WsKind::SlotShell, vm_id, state.now())
        else {
            return ShellAdmit::BadTicket;
        };
        if matches!(
            self.console.check_shell(vm_id),
            SlotShellCheck::Missing | SlotShellCheck::NoContainer
        ) {
            return ShellAdmit::Reject(404);
        }
        let login = entry.data.get("login") == Some(&Value::Bool(true));
        let requested_login = query_param(query, "login").as_deref() == Some("1");
        if requested_login != login {
            return ShellAdmit::Reject(409);
        }
        if login && self.active_logins.lock().contains(vm_id) {
            return ShellAdmit::Reject(409);
        }
        if self.session_count() >= MAX_SESSIONS {
            return ShellAdmit::Reject(429);
        }
        let num = |k: &str| query_param(query, k).map(Value::String);
        ShellAdmit::Accept(ShellSize {
            cols: clamp_int(num("cols").as_ref(), 10, 500, 80) as u32,
            rows: clamp_int(num("rows").as_ref(), 5, 200, 24) as u32,
            login,
            actor: entry.actor,
        })
    }

    /// `wss.handleUpgrade(..., ws => { sessions += 1; if (login) activeLogins.add(vmId) })`.
    pub fn begin(&self, vm_id: &str, size: &ShellSize) -> SessionGuard<'_> {
        self.sessions.fetch_add(1, Ordering::AcqRel);
        if size.login {
            self.active_logins.lock().insert(vm_id.to_owned());
        }
        SessionGuard {
            shell: self,
            vm_id: vm_id.to_owned(),
            login: size.login,
            token: None,
            released: false,
        }
    }
}

/// `release()`: undoes `begin` exactly once.
pub struct SessionGuard<'a> {
    shell: &'a SlotShell,
    vm_id: String,
    login: bool,
    token: Option<String>,
    released: bool,
}

impl SessionGuard<'_> {
    fn set_token(&mut self, token: &str) {
        self.shell.live_tokens.lock().insert(token.to_owned());
        self.token = Some(token.to_owned());
    }

    fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        if let Some(t) = &self.token {
            self.shell.live_tokens.lock().remove(t);
        }
        self.shell.sessions.fetch_sub(1, Ordering::AcqRel);
        if self.login {
            self.shell.active_logins.lock().remove(&self.vm_id);
        }
    }
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

fn text(v: Value) -> Message {
    Message::Text(v.to_string().into())
}

fn error_frame(message: &str) -> Message {
    text(json!({ "t": "error", "message": message }))
}

/// [`error_frame`] plus the machine-readable `reason` when there is one.
fn check_error_frame(message: &str, reason: Option<ClaudeCheckReason>) -> Message {
    match reason {
        None => error_frame(message),
        Some(r) => text(json!({ "t": "error", "message": message, "reason": r.as_str() })),
    }
}

/// A parsed client frame (`JSON.parse` of a text message; anything else is dropped).
#[derive(Debug, PartialEq)]
pub enum ClientFrame {
    Ping,
    Data(String),
    Resize(Option<Value>, Option<Value>),
    /// Any other object (still resets the missed-pong counter only for d/r).
    Other,
}

pub fn parse_client_frame(raw: &str) -> Option<ClientFrame> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let obj = v.as_object()?;
    Some(match obj.get("t") {
        Some(Value::String(t)) if t == "ping" => ClientFrame::Ping,
        Some(Value::String(t)) if t == "d" => match obj.get("d") {
            Some(Value::String(d)) => ClientFrame::Data(d.clone()),
            _ => ClientFrame::Other,
        },
        Some(Value::String(t)) if t == "r" => {
            ClientFrame::Resize(obj.get("c").cloned(), obj.get("r").cloned())
        }
        _ => ClientFrame::Other,
    })
}

enum Event {
    Client(Option<Result<Message, axum::Error>>),
    Output(Option<Bytes>),
    Beat,
    Sync,
    Closed,
}

/// `attach(ws, vm, size)`: runs the session to its end.
pub async fn attach(
    shell: Arc<SlotShell>,
    state: PanelState,
    vm_id: String,
    size: ShellSize,
    socket: WebSocket,
) {
    let console = shell.console.clone();
    let mut guard = shell.begin(&vm_id, &size);
    let token = hex_token();
    guard.set_token(&token);
    let (mut tx, mut rx) = socket.split();
    let mut stream_closed = state.streams.register();
    let heartbeat = shell.heartbeat_override.unwrap_or(if size.login {
        LOGIN_HEARTBEAT
    } else {
        DEFAULT_HEARTBEAT
    });
    let max_missed = if size.login {
        LOGIN_HEARTBEAT_MISS_LIMIT
    } else {
        DEFAULT_HEARTBEAT_MISS_LIMIT
    };
    let mut missed: u32 = 0;
    let mut beat = tokio::time::interval_at(tokio::time::Instant::now() + heartbeat, heartbeat);
    let mut pending: Vec<ClientFrame> = Vec::new();
    let mut last_sync_error = String::new();

    // Open phase: claude check / credential sync, then the TTY. Client frames keep flowing.
    let open = {
        let console = console.clone();
        let vm = vm_id.clone();
        let tok = token.clone();
        let login = size.login;
        let (cols, rows) = (size.cols, size.rows);
        async move {
            let mut notes: Vec<ClaudeCheckError> = Vec::new();
            if login {
                if let Err(e) = console.check_claude(&vm).await {
                    return (notes, Err((e.message, e.reason)), None);
                }
            } else {
                if let Err(e) = console.check_claude(&vm).await {
                    if e.code != "claude_cli_missing" {
                        return (notes, Err((e.message, e.reason)), None);
                    }
                    notes.push(e);
                }
                let s = console.sync_credentials(&vm).await;
                return (
                    notes,
                    console
                        .open_tty(&vm, &tok, login, cols, rows)
                        .await
                        .map_err(|m| (m, None)),
                    Some(s),
                );
            }
            (
                notes,
                console
                    .open_tty(&vm, &tok, login, cols, rows)
                    .await
                    .map_err(|m| (m, None)),
                None,
            )
        }
    };
    tokio::pin!(open);
    let opened = loop {
        tokio::select! {
            r = &mut open => break Some(r),
            m = rx.next() => match m {
                Some(Ok(Message::Text(t))) => {
                    match parse_client_frame(&t) {
                        Some(ClientFrame::Ping) => {
                            missed = 0;
                            let _ = tx.send(text(json!({ "t": "pong" }))).await;
                        }
                        Some(f) => {
                            if matches!(f, ClientFrame::Data(_) | ClientFrame::Resize(..)) {
                                missed = 0;
                            }
                            if pending.len() < MAX_PENDING {
                                pending.push(f);
                            }
                        }
                        None => {}
                    }
                }
                Some(Ok(Message::Pong(_))) => missed = 0,
                Some(Ok(_)) => {}
                // Closed before the shell opened: Node waits for the open, then reaps.
                _ => break None,
            },
            _ = beat.tick() => {
                if missed >= max_missed {
                    break None;
                }
                missed += 1;
                if tx.send(Message::Ping(Bytes::new())).await.is_err() {
                    break None;
                }
            }
            _ = stream_closed.closed() => break None,
        }
    };
    let (notes, session, sync) = match opened {
        Some(r) => r,
        None => {
            // `if (closed) { release(); return }` / `session.stream.destroy(); closeExec()`.
            let r = (&mut open).await;
            if r.1.is_ok() {
                console.reap(&vm_id, &token, size.login).await;
            }
            guard.release();
            return;
        }
    };
    for n in &notes {
        let _ = tx.send(check_error_frame(&n.message, n.reason)).await;
    }
    if let Some(s) = sync {
        apply_sync(s, &mut last_sync_error, &mut tx).await;
    }
    let mut session = match session {
        Ok(s) => s,
        Err((msg, reason)) => {
            let _ = tx
                .send(check_error_frame(&format!("打开终端失败：{msg}"), reason))
                .await;
            if size.login {
                console.reap(&vm_id, &token, true).await;
            }
            guard.release();
            let _ = tx
                .send(Message::Close(Some(CloseFrame {
                    code: 1011,
                    reason: "".into(),
                })))
                .await;
            return;
        }
    };
    // ConsoleSize on exec start is API >= 1.42; resize covers older daemons.
    console
        .resize(&vm_id, &session.exec_id, size.cols, size.rows)
        .await;
    let mut sync_timer = tokio::time::interval_at(
        tokio::time::Instant::now() + CREDENTIAL_SYNC_INTERVAL,
        CREDENTIAL_SYNC_INTERVAL,
    );
    for f in pending.drain(..) {
        apply(&console, &vm_id, &session.exec_id, &session.input, f).await;
    }
    loop {
        let ev = tokio::select! {
            m = rx.next() => Event::Client(m),
            o = session.output.recv() => Event::Output(o),
            _ = beat.tick() => Event::Beat,
            _ = sync_timer.tick(), if !size.login => Event::Sync,
            _ = stream_closed.closed() => Event::Closed,
        };
        match ev {
            Event::Client(Some(Ok(Message::Text(t)))) => match parse_client_frame(&t) {
                Some(ClientFrame::Ping) => {
                    missed = 0;
                    let _ = tx.send(text(json!({ "t": "pong" }))).await;
                }
                Some(f) => {
                    if matches!(f, ClientFrame::Data(_) | ClientFrame::Resize(..)) {
                        missed = 0;
                    }
                    apply(&console, &vm_id, &session.exec_id, &session.input, f).await;
                }
                None => {}
            },
            Event::Client(Some(Ok(Message::Pong(_)))) => missed = 0,
            Event::Client(Some(Ok(_))) => {}
            // Viewer gone (or handover): destroy the stream and reap the session processes.
            Event::Client(_) | Event::Closed => {
                drop(session);
                console.reap(&vm_id, &token, size.login).await;
                guard.release();
                if matches!(ev, Event::Closed) {
                    let _ = tx
                        .send(Message::Close(Some(CloseFrame {
                            code: 1001,
                            reason: "".into(),
                        })))
                        .await;
                }
                return;
            }
            Event::Output(Some(chunk)) => {
                // Binary frames; the socket sink applies backpressure (Node: 8 MiB high water).
                if tx.send(Message::Binary(chunk)).await.is_err() {
                    drop(session);
                    console.reap(&vm_id, &token, size.login).await;
                    guard.release();
                    return;
                }
            }
            Event::Output(None) => {
                on_end(&console, &vm_id, &token, &session.exec_id, &size, &mut tx).await;
                guard.release();
                let _ = tx
                    .send(Message::Close(Some(CloseFrame {
                        code: 1000,
                        reason: "".into(),
                    })))
                    .await;
                return;
            }
            Event::Beat => {
                if missed >= max_missed {
                    // `ws.terminate()`: no close frame.
                    drop(session);
                    console.reap(&vm_id, &token, size.login).await;
                    guard.release();
                    return;
                }
                missed += 1;
                let _ = tx.send(Message::Ping(Bytes::new())).await;
            }
            Event::Sync => {
                let s = console.sync_credentials(&vm_id).await;
                apply_sync(s, &mut last_sync_error, &mut tx).await;
            }
        }
    }
}

type Sink = futures_util::stream::SplitSink<WebSocket, Message>;

async fn apply_sync(s: SyncOutcome, last: &mut String, tx: &mut Sink) {
    let message = match s {
        SyncOutcome::Skipped => return,
        SyncOutcome::Ok => String::new(),
        SyncOutcome::Error(m) => m,
        SyncOutcome::Threw => "客户端凭证同步失败，请在面板检查实例凭证".to_owned(),
    };
    if !message.is_empty() && message != *last {
        let _ = tx.send(error_frame(&message)).await;
    }
    *last = message;
}

async fn apply(
    console: &Arc<dyn SlotConsole>,
    vm_id: &str,
    exec_id: &str,
    input: &mpsc::Sender<Bytes>,
    f: ClientFrame,
) {
    match f {
        ClientFrame::Data(d) => {
            let _ = input.send(Bytes::from(d)).await;
        }
        ClientFrame::Resize(c, r) => {
            let cols = clamp_int(c.as_ref(), 10, 500, 80) as u32;
            let rows = clamp_int(r.as_ref(), 5, 200, 24) as u32;
            // Keep input/resize order: wait until the TTY writer has taken all queued input.
            wait_drained(input).await;
            console.resize(vm_id, exec_id, cols, rows).await;
        }
        ClientFrame::Ping | ClientFrame::Other => {}
    }
}

/// Until every queued keystroke has been taken by the TTY writer (bounded wait).
async fn wait_drained(input: &mpsc::Sender<Bytes>) {
    for _ in 0..200 {
        if input.capacity() == input.max_capacity() || input.is_closed() {
            return;
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// `onEnd`: exit code, login commit, reap, `{t:'exit'}`.
async fn on_end(
    console: &Arc<dyn SlotConsole>,
    vm_id: &str,
    token: &str,
    exec_id: &str,
    size: &ShellSize,
    tx: &mut Sink,
) {
    let info = console.exit_code(vm_id, exec_id, size.login).await;
    let code = match info {
        Err(()) => {
            let _ = tx.send(error_frame(LOGIN_COMMIT_TIMEOUT_MESSAGE)).await;
            None
        }
        Ok(code) => {
            if size.login && code != Some(124) {
                let actor = size.actor.as_deref().unwrap_or("operator");
                match console.commit_login(vm_id, token, actor).await {
                    LoginCommit::Committed {
                        official_cc_bootstrap,
                    } => {
                        let _ = tx
                            .send(text(json!({
                                "t": "login",
                                "ok": true,
                                "official_cc_bootstrap": official_cc_bootstrap,
                            })))
                            .await;
                    }
                    LoginCommit::Rejected(m) => {
                        let m = m.filter(|m| !m.is_empty());
                        let _ = tx
                            .send(error_frame(
                                m.as_deref().unwrap_or("授权成功，但面板未能同步凭证"),
                            ))
                            .await;
                    }
                    LoginCommit::TimedOut => {
                        let _ = tx.send(error_frame(LOGIN_COMMIT_TIMEOUT_MESSAGE)).await;
                    }
                    LoginCommit::Threw { code, message } => {
                        let auth = code
                            .as_deref()
                            .is_some_and(|c| c.starts_with("auth_login_"));
                        let _ = tx
                            .send(error_frame(if auth {
                                &message
                            } else {
                                "面板未能保存 Claude Code 凭证，请检查实例状态后重试"
                            }))
                            .await;
                    }
                }
            } else if size.login {
                let _ = tx.send(error_frame("授权会话已超时，请重新生成链接")).await;
            }
            code
        }
    };
    console.reap(vm_id, token, size.login).await;
    let _ = tx.send(text(json!({ "t": "exit", "code": code }))).await;
}

/// `crypto.randomBytes(12).toString('hex')`.
fn hex_token() -> String {
    hex::encode(crate::jscompat_local::random_bytes::<12>())
}
