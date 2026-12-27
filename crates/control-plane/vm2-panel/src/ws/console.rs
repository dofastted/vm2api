//! Backend ports of the three panel terminals/desktop. The panel owns tickets, the WebSocket and
//! its frame protocol; these traits are what the slot (`vm2-slot`) and cluster packages implement.
//! Tests drive the real WebSocket code against in-memory fakes.

use async_trait::async_trait;
use bytes::Bytes;
use serde_json::Value;
use tokio::sync::mpsc;

/// A refusal with Node's status / `error.code` / message (`refuse(status, code, message)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl Refusal {
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

/// What `slot-shell.mjs` reads off the slot record before a ticket or an upgrade.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotShellCheck {
    /// No such slot: ticket 404 `vm_not_found`, upgrade 404.
    Missing,
    /// GPT slot: ticket 409 `no_container`, upgrade 404.
    NoContainer,
    /// Slot on a native node: ticket 409 `native_node_unsupported` (upgrade proceeds, like Node).
    NativeNode,
    Ok {
        /// `hasBoundExit(vm.proxy) && !proxyBlockedReason(vm.proxy)` (login sessions need it).
        exit_ready: bool,
        /// `terminalClaudeBin(vm, { projectRoot })` (the `cli_bin` in the ticket response).
        cli_bin: Option<String>,
    },
}

/// One open TTY session inside a slot (`openExecTty`).
pub struct TtySession {
    /// Docker exec id (or the KVM agent's session id).
    pub exec_id: String,
    /// Raw TTY output; the sender side closing = the exec stream ended.
    pub output: mpsc::Receiver<Bytes>,
    /// Keystrokes into the TTY (desktop: raw RFB bytes). Resizes go through
    /// [`SlotConsole::resize`]; an implementation whose resize is asynchronous must keep it
    /// ordered after earlier input (Node writes and resizes synchronously, in message order).
    pub input: mpsc::Sender<Bytes>,
}

/// Outcome of a native `claude auth login` session committing its credentials
/// (`readNativeLoginOauth` + `importOauth`, `slot-shell.mjs:603-648`). The panel maps these to
/// Node's user-facing messages.
#[derive(Clone, Debug, PartialEq)]
pub enum LoginCommit {
    /// `committed.ok` -> `{ t: 'login', ok: true, official_cc_bootstrap }`.
    Committed { official_cc_bootstrap: Value },
    /// `importOauth` answered `!ok`: its `error.message` (None -> `授权成功，但面板未能同步凭证`).
    Rejected(Option<String>),
    /// The commit deadline (or a docker step timeout) expired.
    TimedOut,
    /// It threw: `code` decides between the thrown message (`auth_login_*`) and the generic text.
    Threw {
        code: Option<String>,
        message: String,
    },
}

/// `prepareClaudeClientCredentials` result for one `sync()` run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    /// The slot moved or vanished: nothing sent, last error kept.
    Skipped,
    Ok,
    /// `result.error.message`.
    Error(String),
    /// It threw.
    Threw,
}

/// Why the in-slot Claude Code is missing after a remote self-heal (`reason` of the `error` frame).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeCheckReason {
    /// SSH / SFTP / the node refused or timed out.
    RemotePushFailed,
    /// The control plane has no CRAG package for the slot's architecture.
    CragPackageMissingForArch,
    /// The control plane's own package is damaged or fails verification; no node is at fault.
    CragPackageInvalid,
    /// Pushed, but the binary is still missing or not executable.
    RemoteCliStillMissing,
    /// The slot serves inference from that tree, so a login leaves it alone.
    ActiveCragSlotProtected,
    /// The slot was moved or rebuilt meanwhile.
    SlotChanged,
}

impl ClaudeCheckReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RemotePushFailed => "remote_push_failed",
            Self::CragPackageMissingForArch => "crag_package_missing_for_arch",
            Self::CragPackageInvalid => "crag_package_invalid",
            Self::RemoteCliStillMissing => "remote_cli_still_missing",
            Self::ActiveCragSlotProtected => "active_crag_slot_protected",
            Self::SlotChanged => "slot_changed",
        }
    }
}

/// A failed [`SlotConsole::check_claude`]. `message` is shown to the operator as is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeCheckError {
    pub code: String,
    pub message: String,
    pub reason: Option<ClaudeCheckReason>,
}

impl ClaudeCheckError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            reason: None,
        }
    }
}

/// What the slot terminal needs from the slot layer (`slot-shell.mjs` imports: vm-registry,
/// slot-host, slot-exec, docker-remote, claude-auth-login, go-worker-client).
#[async_trait]
pub trait SlotConsole: Send + Sync {
    /// `getVm` + the checks in `issueTicket` / `handleUpgrade`.
    fn check_shell(&self, vm_id: &str) -> SlotShellCheck;

    /// `checkClaude(projectRoot, vm)` (`assertAuthLoginReady`).
    async fn check_claude(&self, vm_id: &str) -> Result<(), ClaudeCheckError>;

    /// `sync()` in `attach`: `prepareClaudeClientCredentials(slotExec(projectRoot, currentVm))`
    /// when the slot still has the same container and node.
    async fn sync_credentials(&self, vm_id: &str) -> SyncOutcome;

    /// Open the interactive shell (`panelShellLaunch`) or the native login (`nativeLoginLaunch`)
    /// with the session marker `KIN_PANEL_SHELL=<token>`. `Err(message)` -> `打开终端失败：<message>`.
    async fn open_tty(
        &self,
        vm_id: &str,
        token: &str,
        login: bool,
        cols: u32,
        rows: u32,
    ) -> Result<TtySession, String>;

    /// `resizeExec` (errors ignored by the caller). Called in message order with input; the
    /// panel waits for queued input to be accepted by the TTY writer before calling it.
    async fn resize(&self, vm_id: &str, exec_id: &str, cols: u32, rows: u32);

    /// `inspectExec(...).ExitCode` (`None` when unknown or the inspect failed); `Err(())` = the
    /// inspect stalled past its deadline (login: `login_commit_timeout` / `docker_timeout`).
    async fn exit_code(&self, vm_id: &str, exec_id: &str, login: bool) -> Result<Option<i64>, ()>;

    /// Login only: read the native login's OAuth and import it (`readNativeLoginOauth` +
    /// `importOauth`), under Node's commit deadline.
    async fn commit_login(&self, vm_id: &str, token: &str, actor: &str) -> LoginCommit;

    /// `closeExec()` / `reap()`: HUP/KILL every process carrying the session marker (login also
    /// removes `/tmp/kin-auth-<token>`).
    async fn reap(&self, vm_id: &str, token: &str, login: bool);
}

/// No slot backend wired: every slot is missing.
pub struct NoSlotConsole;

#[async_trait]
impl SlotConsole for NoSlotConsole {
    fn check_shell(&self, _vm_id: &str) -> SlotShellCheck {
        SlotShellCheck::Missing
    }
    async fn check_claude(&self, _vm_id: &str) -> Result<(), ClaudeCheckError> {
        Ok(())
    }
    async fn sync_credentials(&self, _vm_id: &str) -> SyncOutcome {
        SyncOutcome::Ok
    }
    async fn open_tty(
        &self,
        _vm_id: &str,
        _token: &str,
        _login: bool,
        _cols: u32,
        _rows: u32,
    ) -> Result<TtySession, String> {
        Err("no slot backend".to_owned())
    }
    async fn resize(&self, _vm_id: &str, _exec_id: &str, _cols: u32, _rows: u32) {}
    async fn exit_code(
        &self,
        _vm_id: &str,
        _exec_id: &str,
        _login: bool,
    ) -> Result<Option<i64>, ()> {
        Ok(None)
    }
    async fn commit_login(&self, _vm_id: &str, _token: &str, _actor: &str) -> LoginCommit {
        LoginCommit::Rejected(None)
    }
    async fn reap(&self, _vm_id: &str, _token: &str, _login: bool) {}
}

/// An SSH PTY on a cluster node (`client.shell({ term: 'xterm-256color', cols, rows })`).
pub struct NodeShell {
    /// stdout and stderr chunks, in arrival order.
    pub output: mpsc::Receiver<NodeShellEvent>,
    pub input: mpsc::Sender<NodeShellInput>,
}

pub enum NodeShellEvent {
    Data(Bytes),
    /// `stream.on('exit', code)` (`null` code = signal).
    Exit(Option<i64>),
    /// `stream.on('error')`.
    Error(String),
}

pub enum NodeShellInput {
    Data(Bytes),
    /// `stream.setWindow(rows, cols, 0, 0)`.
    Window {
        cols: u32,
        rows: u32,
    },
}

/// `manager.client(id)` (`cluster-manager.mjs:940-947`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeCheck {
    /// 404 `node_not_found` `节点不存在`.
    Missing,
    /// 409 `node_not_ready` `节点未连接（<state>）`.
    NotReady(String),
    Ready,
}

impl NodeCheck {
    pub fn refusal(&self) -> Option<Refusal> {
        match self {
            NodeCheck::Missing => Some(Refusal::new(404, "node_not_found", "节点不存在")),
            NodeCheck::NotReady(state) => Some(Refusal::new(
                409,
                "node_not_ready",
                format!("节点未连接（{state}）"),
            )),
            NodeCheck::Ready => None,
        }
    }
}

/// The cluster manager's part of `/api/panel/cluster/nodes/:id/shell`.
#[async_trait]
pub trait NodeConsole: Send + Sync {
    fn check_node(&self, node_id: &str) -> NodeCheck;
    /// `manager.openShell(id, size)`; `Err(message)` is sent as `{t:'error'}` then close 1011
    /// (Node: `打开终端失败：<ssh error>` from `ClusterError(502, 'shell_failed')`).
    async fn open_shell(&self, node_id: &str, cols: u32, rows: u32) -> Result<NodeShell, String>;
}

pub struct NoNodeConsole;

#[async_trait]
impl NodeConsole for NoNodeConsole {
    fn check_node(&self, _node_id: &str) -> NodeCheck {
        NodeCheck::Missing
    }
    async fn open_shell(
        &self,
        _node_id: &str,
        _cols: u32,
        _rows: u32,
    ) -> Result<NodeShell, String> {
        Err("no cluster backend".to_owned())
    }
}

/// `desktopUnsupported(vm)` / `desktopEnabled(vm)` (`slot-desktop.mjs:74-91`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopSlot {
    Missing,
    /// GPT slot.
    NoContainer,
    Kvm,
    NativeNode,
    Ok {
        enabled: bool,
    },
}

impl DesktopSlot {
    pub fn unsupported(self) -> Option<Refusal> {
        match self {
            DesktopSlot::Missing => Some(Refusal::new(404, "vm_not_found", "vm not found")),
            DesktopSlot::NoContainer => Some(Refusal::new(
                409,
                "no_container",
                "GPT 槽没有容器，无法挂载桌面",
            )),
            DesktopSlot::Kvm => Some(Refusal::new(
                409,
                "kvm_unsupported",
                "KVM 槽暂不支持伴生桌面",
            )),
            DesktopSlot::NativeNode => Some(Refusal::new(
                409,
                "native_node_unsupported",
                "此节点不支持伴生桌面",
            )),
            DesktopSlot::Ok { .. } => None,
        }
    }
}

/// The slot desktop (`slot-desktop.mjs`): companion container + RFB over `socat` exec.
#[async_trait]
pub trait DesktopConsole: Send + Sync {
    fn slot(&self, vm_id: &str) -> DesktopSlot;
    /// `ensureSlotDesktop(vm)`: `Err` = its `{ status || 409, code, message }`, or 502
    /// `desktop_start_failed` with the thrown message cut to 240 UTF-16 units.
    async fn ensure(&self, vm_id: &str) -> Result<(), Refusal>;
    /// `openExecStream(..., ['socat','STDIO','UNIX-CONNECT:<sock>'])`: RFB bytes both ways.
    async fn open_rfb(&self, vm_id: &str) -> Result<TtySession, String>;
}

pub struct NoDesktopConsole;

#[async_trait]
impl DesktopConsole for NoDesktopConsole {
    fn slot(&self, _vm_id: &str) -> DesktopSlot {
        DesktopSlot::Missing
    }
    async fn ensure(&self, _vm_id: &str) -> Result<(), Refusal> {
        Err(Refusal::new(404, "vm_not_found", "vm not found"))
    }
    async fn open_rfb(&self, _vm_id: &str) -> Result<TtySession, String> {
        Err("no slot backend".to_owned())
    }
}
