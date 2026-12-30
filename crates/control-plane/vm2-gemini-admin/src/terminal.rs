//! The Gemini terminal bridge (gemini/terminal.mjs `createGeminiTerminalBridge` and routes.mjs
//! :2742-2783 `createGeminiTerminal`): one-time tickets, at most 8 sessions (one per
//! environment), and a poll loop that relays browser keystrokes to the host's `terminal-io` and
//! the PTY output back as binary frames.
//!
//! Transport-agnostic: [`TerminalBridge::run_session`] talks to a [`TerminalSocket`]; the panel's
//! WebSocket (`vm2-panel` `WsAttach`) adapts axum's socket to it. Tickets live here, like Node's
//! own `tickets` map, because the bridge enforces capacity at issue and at upgrade.

use crate::envview::{ProxyForOpts, proxy_for};
use crate::error::PanelError;
use crate::gemini_host::host_tables::host_error;
use crate::host_api::HostApi;
use crate::inventory::normalize_owner_id;
use crate::panel::{GeminiPanel, valid_id};
use async_trait::async_trait;
use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

pub const TICKET_TTL_MS: i64 = 30_000;
pub const MAX_TICKETS: usize = 64;
pub const MAX_SESSIONS: usize = 8;
pub const MAX_QUEUE_BYTES: usize = 64 * 1024;
pub const MAX_QUEUE_FRAMES: usize = 256;
pub const MAX_INPUT: usize = 1024;
pub const MAX_OUTPUT: usize = 16 * 1024;
pub const MAX_BUFFERED_OUTPUT: usize = 256 * 1024;
pub const POLL_MS: u64 = 75;
pub const HEARTBEAT: Duration = Duration::from_secs(20);

pub const BACKLOG_MESSAGE: &str = "终端输入积压过多，请重新打开后分段粘贴";
pub const SLOW_READER_MESSAGE: &str = "浏览器未能及时接收终端输出，请重新打开";

/// `size(cols, rows)`: digit strings or safe integers, clamped; anything else -> 80 x 24.
pub fn size(cols: Option<&Value>, rows: Option<&Value>) -> (i64, i64) {
    let clamp = |v: Option<&Value>, min: i64, max: i64, fallback: i64| -> i64 {
        let n = match v {
            Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                s.parse::<f64>().ok()
            }
            Some(Value::Number(n)) => n.as_f64(),
            _ => None,
        };
        match n {
            Some(x) if x.fract() == 0.0 && x.abs() <= 9_007_199_254_740_991.0 => {
                (x as i64).clamp(min, max)
            }
            _ => fallback,
        }
    };
    (clamp(cols, 10, 500, 80), clamp(rows, 5, 200, 24))
}

/// `errorMessage(code, stage)` of `createGeminiTerminal`. `stage` is the host error's own stage
/// when it has one (`error?.stage || stage`), else the bridge stage.
pub fn error_message(code: &str, stage: &str) -> String {
    match code {
        "gemini_proxy_unavailable" => return "需要绑定可用的 SOCKS5 / HTTP 代理".into(),
        "gemini_environment_not_found" => return "Gemini 环境不存在".into(),
        "gemini_environment_conflict" => return "Gemini 环境状态已变化，请刷新后重试".into(),
        _ => {}
    }
    // routes.mjs:3122-3124: an authorization-stage failure keeps the host's stage text.
    if crate::gemini_host::host_tables::is_auth_stage_code(code)
        && let Some(m) = crate::error::auth_stage_message(stage)
    {
        return m.into();
    }
    if let Some((_, m)) = host_error(code).filter(|(_, m)| !m.is_empty()) {
        return m.into();
    }
    match stage {
        "resolve" => "无法读取 Gemini 环境，请检查宿主服务".into(),
        "io" => "Gemini 终端连接中断，请检查宿主服务或重新打开终端".into(),
        _ => host_error("gemini_terminal_unavailable")
            .map_or("", |(_, m)| m)
            .into(),
    }
}

/// A frame from the browser.
#[derive(Clone, Debug, PartialEq)]
pub enum InFrame {
    Text(String),
    Binary(Vec<u8>),
    Pong,
    Close,
}

/// The browser end of a session.
#[async_trait]
pub trait TerminalSocket: Send {
    /// Next frame; `None` = the socket closed or errored.
    async fn recv(&mut self) -> Option<InFrame>;
    async fn send_text(&mut self, text: String) -> bool;
    async fn send_binary(&mut self, data: Vec<u8>) -> bool;
    async fn ping(&mut self) -> bool;
    async fn close(&mut self, code: u16);
    /// `ws.terminate()` (drop without a close handshake).
    async fn terminate(&mut self) {
        self.close(1006).await;
    }
    /// `ws.bufferedAmount` (bytes queued but not yet written).
    fn buffered_amount(&self) -> usize {
        0
    }
}

/// `resolveTarget(id, { login })`: `{ proxy_id, proxy_url, egress_options?, proxy_sha256?,
/// request_ip_address? }` of an environment the terminal may start in.
#[async_trait]
pub trait TargetResolver: Send + Sync {
    async fn resolve(&self, id: &str, login: bool) -> Result<Map<String, Value>, PanelError>;
}

/// Runs after the host committed a login (`setOnLoginComplete`): returns the environment view
/// the browser gets in its `login` frame (`None` = keep the host's view). Errors never mask a
/// committed login.
#[async_trait]
pub trait LoginComplete: Send + Sync {
    async fn on_login_start(&self, _id: &str) {}
    async fn on_login_complete(&self, id: &str, committed: Option<Value>) -> Option<Value>;
}

/// `OAUTH_ISSUES`: host runtime issues that make an OAuth login impossible.
pub const OAUTH_ISSUES: &[&str] = &[
    "gemini_oauth_tools_missing",
    "gemini_egress_unavailable",
    "gemini_ipv4_forwarding_unavailable",
    "gemini_sandbox_apparmor_restricted",
    "gemini_sandbox_unavailable",
    "gemini_crag_host_dir_permission_denied",
    "gemini_crag_host_dir_missing",
];

/// The panel's resolver (`createGeminiTerminal({ proxyPool, geminiOwnersRepo, callHost })`).
pub struct PanelTargets(pub Arc<GeminiPanel>);

#[async_trait]
impl TargetResolver for PanelTargets {
    async fn resolve(&self, id: &str, login: bool) -> Result<Map<String, Value>, PanelError> {
        let p = &self.0;
        let env = p
            .deps
            .host
            .call("get", crate::answer::obj([("id", Value::from(id))]))
            .await?;
        if env.get("id").and_then(Value::as_str) != Some(id) {
            return Err(PanelError::protocol());
        }
        if env.get("payload_state").and_then(Value::as_str) == Some("awaiting_redemption") {
            return Err(PanelError::host("gemini_release_redemption_required", 403));
        }
        if let Some(issue) = env.get("payload_issue").and_then(Value::as_str)
            && let Some((status, _)) = PAYLOAD_ISSUES
                .contains(&issue)
                .then(|| host_error(issue))
                .flatten()
        {
            return Err(PanelError::host(issue, status));
        }
        if login
            && let Some(issue) = env.get("oauth_runtime_issue").and_then(Value::as_str)
            && OAUTH_ISSUES.contains(&issue)
        {
            let status = host_error(issue).map_or(503, |(s, _)| s);
            return Err(PanelError::host(issue, status));
        }
        // `(environment.auth_method || 'oauth') !== 'oauth' || (!login && auth_state !== 'authorized')`.
        let method = env
            .get("auth_method")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .unwrap_or("oauth");
        if method != "oauth"
            || (!login && env.get("auth_state").and_then(Value::as_str) != Some("authorized"))
        {
            return Err(PanelError::host("gemini_terminal_requires_oauth", 409));
        }
        let Some(proxy_id) = env
            .get("proxy_id")
            .and_then(Value::as_str)
            .filter(|p| valid_id(p))
        else {
            return Err(PanelError::host("gemini_proxy_unavailable", 409));
        };
        let owner = normalize_owner_id(p.env_owner_of(id).as_deref());
        let egress = p.egress_options_for(proxy_id, owner.as_deref());
        let url = proxy_for(
            p.deps.proxy_pool.as_deref(),
            proxy_id,
            ProxyForOpts {
                owner: owner.as_deref(),
                ..ProxyForOpts::default()
            },
        )?;
        let bound_ip = env
            .get("computer_profile")
            .and_then(|c| c.get("egress"))
            .and_then(|e| e.get("request_ip_address"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut m = Map::new();
        m.insert("proxy_id".into(), Value::from(proxy_id));
        if login {
            m.insert("proxy_sha256".into(), Value::from(proxy_sha256(&url)));
            if let Some(ip) = bound_ip {
                m.insert("request_ip_address".into(), Value::from(ip));
            }
        }
        m.insert("proxy_url".into(), Value::from(url));
        if let Some(e) = egress {
            m.insert("egress_options".into(), e);
        }
        Ok(m)
    }
}

/// `crypto.createHash('sha256').update(proxyUrl).digest('hex')`.
pub fn proxy_sha256(url: &str) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(url.as_bytes()))
}

const PAYLOAD_ISSUES: &[&str] = &[
    "gemini_public_key_missing",
    "gemini_payload_source_missing",
    "gemini_payload_incomplete",
    "gemini_payload_invalid",
    "gemini_payload_not_installed",
    "gemini_release_not_configured",
    "gemini_release_invalid",
    "gemini_release_payload_mismatch",
];

/// Why an upgrade is refused (`401 Unauthorized` / `429 Too Many Requests`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpgradeRejection {
    Unauthorized,
    TooMany,
}

struct Ticket {
    id: String,
    login: bool,
    expires_at: i64,
}

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub struct TerminalBridge {
    host: Arc<dyn HostApi>,
    targets: Arc<dyn TargetResolver>,
    clock: Clock,
    tickets: Mutex<HashMap<String, Ticket>>,
    sessions: Mutex<Vec<String>>,
    stopping: Mutex<bool>,
    /// `loginHandler` (`setOnLoginComplete`).
    login_hook: Mutex<Option<Arc<dyn LoginComplete>>>,
    poll: Duration,
    heartbeat: Duration,
}

/// `terminalLimit()`: code only (the panel maps it to 429 through `HOST_ERRORS`).
fn limit() -> PanelError {
    let mut e = crate::gemini_host::GeminiError::coded("gemini_terminal_limit", 0);
    e.status = None;
    e.into()
}

enum Item {
    Bytes {
        bytes: Vec<u8>,
        offset: usize,
        user_input: bool,
    },
    Resize(i64, i64),
}

impl TerminalBridge {
    pub fn new(
        host: Arc<dyn HostApi>,
        targets: Arc<dyn TargetResolver>,
        clock: Clock,
    ) -> Arc<Self> {
        Arc::new(Self {
            host,
            targets,
            clock,
            tickets: Mutex::new(HashMap::new()),
            sessions: Mutex::new(Vec::new()),
            stopping: Mutex::new(false),
            login_hook: Mutex::new(None),
            poll: Duration::from_millis(POLL_MS),
            heartbeat: HEARTBEAT,
        })
    }

    /// `setOnLoginComplete(fn)`.
    pub fn set_on_login_complete(&self, hook: Option<Arc<dyn LoginComplete>>) {
        *self.login_hook.lock() = hook;
    }

    /// Shorter poll / heartbeat for tests driving a scripted host.
    pub fn with_timing(mut self: Arc<Self>, poll: Duration, heartbeat: Duration) -> Arc<Self> {
        if let Some(me) = Arc::get_mut(&mut self) {
            me.poll = poll;
            me.heartbeat = heartbeat;
        }
        self
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    fn check_capacity(&self, id: &str) -> Result<(), PanelError> {
        let sessions = self.sessions.lock();
        if *self.stopping.lock()
            || sessions.iter().any(|s| s == id)
            || sessions.len() >= MAX_SESSIONS
        {
            return Err(limit());
        }
        Ok(())
    }

    /// `issueTicket(id, { login })`'s checks without minting: capacity, target, capacity again.
    /// A transport with its own ticket store mints after this succeeds.
    pub async fn check_ticket(&self, id: &str, login: bool) -> Result<(), PanelError> {
        self.check_capacity(id)?;
        self.targets.resolve(id, login).await?;
        self.check_capacity(id)
    }

    /// `issueTicket(id, { login })` -> `{ ticket, expires_in, login? }`.
    pub async fn issue_ticket(&self, id: &str, login: bool) -> Result<Value, PanelError> {
        self.check_ticket(id, login).await?;
        let now = self.now();
        let mut tickets = self.tickets.lock();
        tickets.retain(|_, t| t.expires_at > now);
        if tickets.len() >= MAX_TICKETS {
            return Err(limit());
        }
        let mut raw = [0u8; 24];
        fill_random(&mut raw);
        let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        tickets.insert(
            ticket.clone(),
            Ticket {
                id: id.to_owned(),
                login,
                expires_at: now + TICKET_TTL_MS,
            },
        );
        Ok(ticket_answer(ticket, TICKET_TTL_MS / 1000, login))
    }

    /// The ticket check of `handleUpgrade`: burns the ticket, then admits or refuses. On
    /// admission the session slot is taken (released when [`Self::run_session`] ends); the
    /// ticket's `login` flag is returned for [`Self::run_session`].
    pub fn admit(&self, id: &str, ticket: &str) -> Result<bool, UpgradeRejection> {
        let entry = self.tickets.lock().remove(ticket);
        let Some(entry) = entry.filter(|e| e.id == id && e.expires_at > self.now()) else {
            return Err(UpgradeRejection::Unauthorized);
        };
        self.claim_session(id)?;
        Ok(entry.login)
    }

    /// The capacity half of [`Self::admit`], for a transport that already burned and checked a
    /// ticket of its own (the panel's `TicketStore`).
    pub fn claim_session(&self, id: &str) -> Result<(), UpgradeRejection> {
        let mut sessions = self.sessions.lock();
        if *self.stopping.lock()
            || sessions.iter().any(|s| s == id)
            || sessions.len() >= MAX_SESSIONS
        {
            return Err(UpgradeRejection::TooMany);
        }
        sessions.push(id.to_owned());
        Ok(())
    }

    /// `close()`: no new tickets or sessions.
    pub fn close(&self) {
        *self.stopping.lock() = true;
        self.tickets.lock().clear();
    }

    pub fn session_count(&self) -> usize {
        self.sessions.lock().len()
    }

    /// `attach(ws, id, size, { login })` for an admitted session; `query` is the upgrade's query
    /// string (`cols`, `rows`), `login` the ticket's flag.
    pub async fn run_session(
        self: &Arc<Self>,
        id: &str,
        query: &str,
        login: bool,
        ws: &mut dyn TerminalSocket,
    ) {
        let q = |k: &str| crate::request::query_param(&format!("/?{query}"), k).map(Value::from);
        let (cols, rows) = size(q("cols").as_ref(), q("rows").as_ref());
        self.attach(ws, id, cols, rows, login).await;
        self.sessions.lock().retain(|s| s != id);
    }

    async fn attach(
        &self,
        ws: &mut dyn TerminalSocket,
        id: &str,
        cols: i64,
        rows: i64,
        login: bool,
    ) {
        let mut sid = [0u8; 16];
        fill_random(&mut sid);
        let session_id = hex::encode(sid);
        let session = crate::answer::obj([
            ("id", Value::from(id)),
            ("session_id", Value::from(session_id.as_str())),
        ]);
        let mut st = SessionState::default();
        let mut stage = "resolve";
        let mut pong = true;
        let mut heartbeat =
            tokio::time::interval_at(tokio::time::Instant::now() + self.heartbeat, self.heartbeat);
        let mut error: Option<PanelError> = None;

        let targets = self.targets.clone();
        let rid = id.to_owned();
        let mut pending: Pending =
            Pending::Resolve(Box::pin(async move { targets.resolve(&rid, login).await }));
        loop {
            tokio::select! {
                biased;
                frame = ws.recv() => {
                    if matches!(frame, Some(InFrame::Pong)) {
                        pong = true;
                    }
                    st.on_frame(ws, frame).await;
                }
                _ = heartbeat.tick() => {
                    if !pong {
                        st.active = false;
                        ws.terminate().await;
                    } else {
                        pong = false;
                        ws.ping().await;
                    }
                }
                done = pending.wait() => {
                    // Node runs the socket's 'message' handlers as frames arrive, so a frame that
                    // came with this reply is queued before the next request is built.
                    st.drain_now(ws).await;
                    match self
                        .advance(done, ws, &mut stage, &session, (cols, rows), login, &mut st)
                        .await
                    {
                        Ok(Some(next)) => pending = next,
                        Ok(None) => break,
                        Err(e) => {
                            error = Some(e);
                            break;
                        }
                    }
                    continue;
                }
            }
            if !st.active {
                // A request in flight settles first (the host may be registering the session).
                if matches!(pending, Pending::Start(_) | Pending::Io(_)) {
                    let done = pending.wait().await;
                    if let Err(e) = self
                        .advance(done, ws, &mut stage, &session, (cols, rows), login, &mut st)
                        .await
                    {
                        error = Some(e);
                    }
                }
                break;
            }
        }
        if let Some(e) = error
            && st.active
        {
            // `errorMessage(error?.code, error?.stage || stage)`.
            let err_stage = e.inner.stage.as_deref().filter(|s| !s.is_empty());
            let msg = error_message(e.code(), err_stage.unwrap_or(stage));
            fail(ws, &mut st.active, &msg).await;
        }
        if stage != "resolve" {
            let _ = self.host.call("terminal-stop", session).await;
        }
    }

    /// One settled step -> the next one (`None` = the session is over).
    #[allow(clippy::too_many_arguments)]
    async fn advance(
        &self,
        done: Done,
        ws: &mut dyn TerminalSocket,
        stage: &mut &'static str,
        session: &Value,
        (cols, rows): (i64, i64),
        login: bool,
        st: &mut SessionState,
    ) -> Result<Option<Pending>, PanelError> {
        let io_call = |st: &mut SessionState| -> Pending {
            let mut io = session.as_object().cloned().unwrap_or_default();
            next_input(&mut st.queue, &mut st.queued_bytes, &mut io);
            let host = self.host.clone();
            Pending::Io(Box::pin(async move {
                host.call("terminal-io", Value::Object(io)).await
            }))
        };
        match done {
            Done::Resolve(target) => {
                let target = target?;
                if !st.active {
                    return Ok(None);
                }
                *stage = "start";
                let mut start = Map::new();
                for (k, v) in target {
                    start.insert(k, v);
                }
                for (k, v) in session.as_object().cloned().unwrap_or_default() {
                    start.insert(k, v);
                }
                start.insert("cols".into(), Value::from(cols));
                start.insert("rows".into(), Value::from(rows));
                if login {
                    start.insert("login".into(), Value::Bool(true));
                }
                let host = self.host.clone();
                Ok(Some(Pending::Start(Box::pin(async move {
                    host.call("terminal-start", Value::Object(start)).await
                }))))
            }
            Done::Start(started) => {
                if started?.get("ok") != Some(&Value::Bool(true)) {
                    return Err(invalid());
                }
                *stage = "io";
                if login {
                    let hook = self.login_hook.lock().clone();
                    if let Some(hook) = hook {
                        hook.on_login_start(session["id"].as_str().unwrap_or_default())
                            .await;
                    }
                }
                if !st.active {
                    return Ok(None);
                }
                Ok(Some(io_call(st)))
            }
            Done::Io(result) => {
                let result = result?;
                if result.get("login_complete") == Some(&Value::Bool(true)) {
                    self.finish_login(ws, session, &result, st).await;
                    return Ok(None);
                }
                if !st.active {
                    return Ok(None);
                }
                let data = result.get("data").and_then(Value::as_str);
                let closed = result.get("closed").and_then(Value::as_bool);
                let (Some(data), Some(closed)) = (data, closed) else {
                    return Err(invalid());
                };
                if crate::jsv::len16(data) > MAX_OUTPUT.div_ceil(3) * 4 {
                    return Err(invalid());
                }
                let b64 = base64::engine::general_purpose::STANDARD;
                let output = b64.decode(data).map_err(|_| invalid())?;
                if output.len() > MAX_OUTPUT || b64.encode(&output) != data {
                    return Err(invalid());
                }
                if ws.buffered_amount() + output.len() > MAX_BUFFERED_OUTPUT {
                    fail(ws, &mut st.active, SLOW_READER_MESSAGE).await;
                    return Ok(None);
                }
                let had_output = !output.is_empty();
                if had_output {
                    ws.send_binary(output).await;
                }
                if let Some(message) =
                    result
                        .get("auth_error")
                        .and_then(Value::as_str)
                        .filter(|message| {
                            !message.is_empty()
                                && message.len() <= 256
                                && !message.chars().any(char::is_control)
                        })
                {
                    fail(ws, &mut st.active, message).await;
                    return Ok(None);
                }
                if closed {
                    ws.send_text(r#"{"t":"exit"}"#.to_owned()).await;
                    ws.close(1000).await;
                    st.active = false;
                    return Ok(None);
                }
                if st.queue.is_empty() && !had_output {
                    let poll = self.poll;
                    return Ok(Some(Pending::Sleep(Box::pin(tokio::time::sleep(poll)))));
                }
                Ok(Some(io_call(st)))
            }
            Done::Slept => {
                if !st.active {
                    return Ok(None);
                }
                Ok(Some(io_call(st)))
            }
        }
    }

    /// terminal.mjs:205-232: the host committed the login. The last output frame (if valid) goes
    /// out, the login hook runs (its failure never masks a committed login), then the browser gets
    /// `{"t":"login","ok":true,"environment":...}` and a normal close.
    async fn finish_login(
        &self,
        ws: &mut dyn TerminalSocket,
        session: &Value,
        result: &Value,
        st: &mut SessionState,
    ) {
        if st.active
            && let Some(data) = result.get("data").and_then(Value::as_str)
            && crate::jsv::len16(data) <= MAX_OUTPUT.div_ceil(3) * 4
        {
            let b64 = base64::engine::general_purpose::STANDARD;
            if let Ok(output) = b64.decode(data)
                && !output.is_empty()
                && output.len() <= MAX_OUTPUT
                && b64.encode(&output) == data
                && ws.buffered_amount() + output.len() <= MAX_BUFFERED_OUTPUT
            {
                ws.send_binary(output).await;
            }
        }
        let id = session.get("id").and_then(Value::as_str).unwrap_or("");
        let mut committed = result.get("environment").filter(|e| e.is_object()).cloned();
        let hook = self.login_hook.lock().clone();
        if let Some(hook) = hook
            && let Some(synced) = hook.on_login_complete(id, committed.clone()).await
        {
            committed = Some(synced);
        }
        if st.active {
            let mut frame = Map::new();
            frame.insert("t".into(), Value::from("login"));
            frame.insert("ok".into(), Value::Bool(true));
            if let Some(env) = committed {
                frame.insert("environment".into(), env);
            }
            ws.send_text(Value::Object(frame).to_string()).await;
            ws.close(1000).await;
        }
        st.active = false;
    }
}

/// `{ ticket, expires_in, ...(login ? { login: true } : {}) }`.
pub fn ticket_answer(ticket: String, expires_in: i64, login: bool) -> Value {
    let mut m = Map::new();
    m.insert("ticket".into(), Value::from(ticket));
    m.insert("expires_in".into(), Value::from(expires_in));
    if login {
        m.insert("login".into(), Value::Bool(true));
    }
    Value::Object(m)
}

/// The ticket metadata a shared ticket store keeps for a Gemini terminal (`{ login: true }` or
/// `null`) and its reading at upgrade.
pub fn ticket_data(login: bool) -> Value {
    if login {
        crate::answer::obj([("login", Value::Bool(true))])
    } else {
        Value::Null
    }
}

pub fn ticket_login(data: &Value) -> bool {
    data.get("login") == Some(&Value::Bool(true))
}

/// `readBody(req, 4096).catch(() => ({}))` then `body?.login === true`.
pub fn login_requested(req: &crate::request::PanelRequest) -> bool {
    req.read_body(4096)
        .ok()
        .is_some_and(|b| b.get("login") == Some(&Value::Bool(true)))
}

/// The browser side of a session: queued input, liveness.
struct SessionState {
    queue: VecDeque<Item>,
    queued_bytes: usize,
    active: bool,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            queued_bytes: 0,
            active: true,
        }
    }
}

impl SessionState {
    /// The socket's 'message' / 'close' handlers.
    async fn on_frame(&mut self, ws: &mut dyn TerminalSocket, frame: Option<InFrame>) {
        if !self.active {
            return;
        }
        match frame {
            None | Some(InFrame::Close) => self.cancel(),
            Some(InFrame::Pong) | Some(InFrame::Binary(_)) => {}
            Some(InFrame::Text(raw)) if raw.len() > MAX_QUEUE_BYTES => {
                // ws `maxPayload`: the library closes the socket (1009).
                ws.close(1009).await;
                self.cancel();
            }
            Some(InFrame::Text(raw)) => {
                let Some(item) = parse_frame(&raw) else {
                    return;
                };
                let n = item.len();
                if self.queue.len() >= MAX_QUEUE_FRAMES || self.queued_bytes + n > MAX_QUEUE_BYTES {
                    fail(ws, &mut self.active, BACKLOG_MESSAGE).await;
                    self.cancel();
                    return;
                }
                self.queue.push_back(item);
                self.queued_bytes += n;
            }
        }
    }

    /// Frames already received, without waiting.
    async fn drain_now(&mut self, ws: &mut dyn TerminalSocket) {
        while self.active {
            let Some(frame) = futures_util::FutureExt::now_or_never(ws.recv()) else {
                break;
            };
            self.on_frame(ws, frame).await;
        }
    }

    /// `cancel()`.
    fn cancel(&mut self) {
        self.active = false;
        self.queue.clear();
        self.queued_bytes = 0;
    }
}

type HostFuture<T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, PanelError>> + Send>>;

/// The one host step a session waits on.
enum Pending {
    Resolve(HostFuture<Map<String, Value>>),
    Start(HostFuture<Value>),
    Io(HostFuture<Value>),
    Sleep(std::pin::Pin<Box<tokio::time::Sleep>>),
}

enum Done {
    Resolve(Result<Map<String, Value>, PanelError>),
    Start(Result<Value, PanelError>),
    Io(Result<Value, PanelError>),
    Slept,
}

impl Pending {
    async fn wait(&mut self) -> Done {
        match self {
            Pending::Resolve(f) => Done::Resolve(f.await),
            Pending::Start(f) => Done::Start(f.await),
            Pending::Io(f) => Done::Io(f.await),
            Pending::Sleep(s) => {
                s.as_mut().await;
                Done::Slept
            }
        }
    }
}

fn invalid() -> PanelError {
    // Node throws a plain Error (no code): errorMessage falls back to the stage message.
    let mut e = crate::gemini_host::GeminiError::coded("", 0);
    e.status = None;
    e.into()
}

impl Item {
    fn len(&self) -> usize {
        match self {
            Item::Bytes { bytes, .. } => bytes.len(),
            Item::Resize(..) => 0,
        }
    }
}

/// A browser text frame: `{t:'d', d:'<keys>'}` or `{t:'r', c, r}`; anything else is ignored.
fn parse_frame(raw: &str) -> Option<Item> {
    let frame: Value = serde_json::from_str(raw).ok()?;
    match frame.get("t").and_then(Value::as_str) {
        Some("d") => match frame.get("d") {
            Some(Value::String(d)) if !d.is_empty() => Some(Item::Bytes {
                bytes: d.as_bytes().to_vec(),
                offset: 0,
                user_input: frame.get("user").and_then(Value::as_bool).unwrap_or(false),
            }),
            _ => None,
        },
        Some("r") => {
            let (c, r) = size(frame.get("c"), frame.get("r"));
            Some(Item::Resize(c, r))
        }
        _ => None,
    }
}

/// `nextInput()`: a resize, or up to 1024 input bytes cut at a UTF-8 boundary.
fn next_input(queue: &mut VecDeque<Item>, queued_bytes: &mut usize, io: &mut Map<String, Value>) {
    let mut pop_front = false;
    match queue.front_mut() {
        None => {}
        Some(Item::Resize(c, r)) => {
            io.insert("cols".into(), Value::from(*c));
            io.insert("rows".into(), Value::from(*r));
            pop_front = true;
        }
        Some(Item::Bytes {
            bytes,
            offset,
            user_input,
        }) => {
            let start = *offset;
            let mut end = (start + MAX_INPUT).min(bytes.len());
            while end < bytes.len() && (bytes[end] & 0xc0) == 0x80 {
                end -= 1;
            }
            let chunk = String::from_utf8_lossy(&bytes[start..end]).into_owned();
            *offset = end;
            if end == bytes.len() {
                *queued_bytes -= bytes.len();
                pop_front = true;
            }
            let is_user_input = *user_input;
            io.insert("input".into(), Value::from(chunk));
            if is_user_input {
                io.insert("user_input".into(), Value::Bool(true));
            }
        }
    }
    if pop_front {
        queue.pop_front();
    }
}

/// `fail(message)`: an error frame, close 1011.
async fn fail(ws: &mut dyn TerminalSocket, active: &mut bool, message: &str) {
    if *active {
        let frame = crate::answer::obj([
            ("t", Value::from("error")),
            ("message", Value::from(message)),
        ]);
        ws.send_text(frame.to_string()).await;
        ws.close(1011).await;
    }
    *active = false;
}

fn fill_random(buf: &mut [u8]) {
    // A ticket must be unguessable; without an OS RNG no ticket is issued that could be guessed.
    if getrandom::getrandom(buf).is_err() {
        buf.fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::{Item, MAX_INPUT, next_input, parse_frame};
    use serde_json::{Map, Value};
    use std::collections::VecDeque;

    #[test]
    fn terminal_input_frame_preserves_user_marker() {
        let item = parse_frame(r#"{"t":"d","d":"\u001b[A","user":true}"#).expect("input frame");
        assert!(matches!(
            item,
            Item::Bytes {
                user_input: true,
                ..
            }
        ));
        let plain =
            parse_frame(r#"{"t":"d","d":"\u001b[?2026;1$y"}"#).expect("terminal response frame");
        assert!(matches!(
            plain,
            Item::Bytes {
                user_input: false,
                ..
            }
        ));
    }

    #[test]
    fn next_input_forwards_user_marker_only_for_real_input() {
        for user_input in [false, true] {
            let mut queue = VecDeque::from([Item::Bytes {
                bytes: b"enter".to_vec(),
                offset: 0,
                user_input,
            }]);
            let mut queued_bytes = 5;
            let mut io = Map::new();
            next_input(&mut queue, &mut queued_bytes, &mut io);
            assert_eq!(io.get("input"), Some(&Value::from("enter")));
            if user_input {
                assert_eq!(io.get("user_input"), Some(&Value::Bool(true)));
            } else {
                assert!(!io.contains_key("user_input"));
            }
            assert!(queued_bytes <= MAX_INPUT);
        }
    }
}
