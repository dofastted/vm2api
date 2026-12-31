use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum RequestOwnerState {
    Running,
    Exited,
    Unknown,
}

pub fn request_owner_id() -> String {
    let instance = Uuid::new_v4().simple();
    #[cfg(target_os = "linux")]
    if let Some((process, _)) = linux::PROCESS.as_ref() {
        return format!("{process}.{instance}");
    }
    instance.to_string()
}

pub fn request_owner_state(owner: Option<&str>) -> RequestOwnerState {
    #[cfg(target_os = "linux")]
    if let Some(state) = owner.and_then(linux::probe) {
        return state;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = owner;
    RequestOwnerState::Unknown
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{RequestOwnerState, Uuid};
    use std::io::{self, ErrorKind};
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    use std::sync::LazyLock;

    fn namespace() -> Option<String> {
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        let boot = Uuid::parse_str(boot.trim()).ok()?;
        let net = std::fs::metadata("/proc/thread-self/ns/net").ok()?.ino();
        let scope = crate::sha256_hex(format!("{boot}/{net}").as_bytes());
        Some(format!("q1.{}.", &scope[..32]))
    }

    fn bind(process: &str) -> io::Result<UnixDatagram> {
        let addr = SocketAddr::from_abstract_name(format!("vm2api.{process}"))?;
        UnixDatagram::bind_addr(&addr)
    }

    pub(super) static PROCESS: LazyLock<Option<(String, UnixDatagram)>> = LazyLock::new(|| {
        let process = format!("{}{}", namespace()?, Uuid::new_v4().simple());
        let socket = bind(&process).ok()?;
        Some((process, socket))
    });

    pub(super) fn probe(owner: &str) -> Option<RequestOwnerState> {
        let (process, instance) = owner.rsplit_once('.')?;
        let id = process.strip_prefix(&namespace()?)?;
        for part in [id, instance] {
            if Uuid::parse_str(part).ok()?.simple().to_string() != part {
                return None;
            }
        }
        match bind(process) {
            Ok(_) => Some(RequestOwnerState::Exited),
            Err(error) if error.kind() == ErrorKind::AddrInUse => Some(RequestOwnerState::Running),
            Err(_) => None,
        }
    }
}
