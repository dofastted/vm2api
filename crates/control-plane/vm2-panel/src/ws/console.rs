use async_trait::async_trait;
use bytes::Bytes;
use serde_json::Value;
use tokio::sync::mpsc;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotShellCheck {
    Missing,
    NoContainer,
    NativeNode,
    Ok {
        exit_ready: bool,
        cli_bin: Option<String>,
    },
}

pub struct TtySession {
    pub exec_id: String,
    pub output: mpsc::Receiver<Bytes>,
    /// Async `SlotConsole::resize` implementations must stay ordered after earlier input.
    pub input: mpsc::Sender<Bytes>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LoginCommit {
    /// OAuth import succeeded.
    Committed { official_cc_bootstrap: Value },
    /// Import failed; `None` uses the default error message.
    Rejected(Option<String>),
    /// Commit deadline expired.
    TimedOut,
    /// Only `auth_login_*` error codes expose their message.
    Threw {
        code: Option<String>,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    Skipped,
    Ok,
    Error(String),
    Threw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeCheckReason {
    RemotePushFailed,
    CragPackageMissingForArch,
    CragPackageInvalid,
    RemoteCliStillMissing,
    ActiveCragSlotProtected,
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

#[async_trait]
pub trait SlotConsole: Send + Sync {
    fn check_shell(&self, vm_id: &str) -> SlotShellCheck;

    async fn check_claude(&self, vm_id: &str) -> Result<(), ClaudeCheckError>;

    async fn sync_credentials(&self, vm_id: &str) -> SyncOutcome;

    async fn open_tty(
        &self,
        vm_id: &str,
        token: &str,
        login: bool,
        cols: u32,
        rows: u32,
    ) -> Result<TtySession, String>;

    async fn resize(&self, vm_id: &str, exec_id: &str, cols: u32, rows: u32);

    async fn exit_code(&self, vm_id: &str, exec_id: &str, login: bool) -> Result<Option<i64>, ()>;

    async fn commit_login(&self, vm_id: &str, token: &str, actor: &str) -> LoginCommit;

    async fn reap(&self, vm_id: &str, token: &str, login: bool);
}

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

pub struct NodeShell {
    pub output: mpsc::Receiver<NodeShellEvent>,
    pub input: mpsc::Sender<NodeShellInput>,
}

pub enum NodeShellEvent {
    Data(Bytes),
    Exit(Option<i64>),
    Error(String),
}

pub enum NodeShellInput {
    Data(Bytes),
    /// PTY window resize (`rows`, `cols`).
    Window {
        cols: u32,
        rows: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeCheck {
    Missing,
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

#[async_trait]
pub trait NodeConsole: Send + Sync {
    fn check_node(&self, node_id: &str) -> NodeCheck;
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

#[async_trait]
pub trait DesktopConsole: Send + Sync {
    fn slot(&self, vm_id: &str) -> DesktopSlot;
    async fn ensure(&self, vm_id: &str) -> Result<(), Refusal>;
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
