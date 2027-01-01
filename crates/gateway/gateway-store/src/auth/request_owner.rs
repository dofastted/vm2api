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

    fn address(process: &str) -> io::Result<SocketAddr> {
        SocketAddr::from_abstract_name(format!("vm2api.{process}"))
    }

    fn probe_socket(addr: &SocketAddr) -> io::Result<UnixDatagram> {
        let socket = UnixDatagram::unbound()?;
        socket.connect_addr(addr)?;
        Ok(socket)
    }

    pub(super) static PROCESS: LazyLock<Option<(String, UnixDatagram)>> = LazyLock::new(|| {
        let process = format!("{}{}", namespace()?, Uuid::new_v4().simple());
        let socket = UnixDatagram::bind_addr(&address(&process).ok()?).ok()?;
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
        match probe_socket(&address(process).ok()?) {
            Ok(_) => Some(RequestOwnerState::Running),
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
                Some(RequestOwnerState::Exited)
            }
            Err(_) => None,
        }
    }

    #[test]
    fn concurrent_probes_never_occupy_the_exited_owners_address() {
        use super::request_owner_state;

        let process = format!("{}{}", namespace().unwrap(), Uuid::new_v4().simple());
        let owner = format!("{process}.{}", Uuid::new_v4().simple());
        let addr = address(&process).unwrap();
        let socket = UnixDatagram::bind_addr(&addr).unwrap();
        assert_eq!(
            request_owner_state(Some(&owner)),
            RequestOwnerState::Running
        );
        drop(socket);
        assert_eq!(request_owner_state(Some(&owner)), RequestOwnerState::Exited);

        let first = probe_socket(&addr);
        let second = std::thread::scope(|scope| {
            scope
                .spawn(|| request_owner_state(Some(&owner)))
                .join()
                .unwrap()
        });
        drop(first);
        assert_eq!(second, RequestOwnerState::Exited);
        let foreign = format!(
            "q1.{}.{}.{}",
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple()
        );
        assert_eq!(
            request_owner_state(Some(&foreign)),
            RequestOwnerState::Unknown
        );
    }
}
