//! Container specs of slot containers — the structured form of the
//! `docker run` argv the Node control plane builds (2.0.148.2):
//!
//! * Docker slots: `startVmRuntimeAdmitted` `vm/vm-runtime.mjs:1996-2011,2241-2354`
//!   with `dockerSlotResourceArgs` :1850, `dockerSlotUserArgs` :1559,
//!   `cragDockerSandboxArgs` :584, `cragDockerAppArmorProfile` :178,
//!   `cragCustomOsDockerMountArgs` :608, `computerDockerArgs` :1526,
//!   `slotGuestBinMountArgs` :1480, `cragSlotProfileEnvArgs` :1839,
//!   `slotContainerCommand` :751 (`kernelCpuCommand`, `vm/kernel-cpu.mjs`),
//!   `dockerLxcfsMountArgs` (`vm/custom-os-runtime.mjs:236`),
//!   `slotNetworkArgs` (`vm/egress.mjs:2914`).
//! * KVM runners: `buildKvmRunArgs` :1623 with `kvmEnvPairs` :1233,
//!   `kvmMachineFields` (`vm/kvm-machine.mjs:157`), `readFingerprintSmbios`
//!   :1293, `kvmVsockSecurityArgs` :693, `kvmContainerMemory` :189.
//!   Legacy 9p is what production runs (33 of 33 slots); the custom-erofs
//!   branch is ported but **not used in production**.
//!
//! The spec keeps Node's argument order ([`ContainerSpec::to_run_argv`] is
//! byte-identical to the Node argv) and exposes typed accessors for the later
//! Engine API mapping. Everything Node probes on the host (files, AppArmor,
//! vsock, uid) is an explicit input ([`HostFacts`], [`SlotFacts`]), so the
//! builder is a pure function. Codex/GPT records are refused.

use std::sync::OnceLock;

use crate::capacity::{
    InvalidMachine, memory_mib, slot_creation_limits, slot_disk_gb, slot_docker_cpus, slot_memory,
};
use crate::engine::{
    CragOpts, NATIVE_MULTISESSION_PROFILE, is_crag_v2, is_headless_bridge_slot,
    is_native_multisession_slot, resolve_kernel_dataplane, uses_kernel_cpu_limit,
};
use crate::env::SlotEnv;
use crate::host_path::{MountEntry, map_host_path};
use crate::jscompat_local::json::{
    self as jsjson, JsObject, JsValue, js_number_to_string, js_string_to_number, js_trim,
};
use crate::jscompat_local::path as jspath;
use crate::kind::{
    ModeOpts, RuntimeKind, guest_safe_locale, is_codex_vm, is_crag_debian13_kernel,
    is_custom_kvm_mode, is_custom_os_slot, runtime_kind, slot_guest_uid_gid, slot_user,
    str_or_empty, trimmed,
};
use crate::naming::{
    CRAG_HOST_MOUNT, container_name, crag_subscription_public_dir, display_name, docker_slot_image,
    guest_machine_id_path, is_local_egress_proxy, is_shared_mode_vm, kvm_image_for_kernel, os_spec,
    pinned_kvm_image, slot_guest_bin_dir, slot_network_for_vm, slot_paths,
};
use crate::owner::{runtime_user, socks_uid_for};

// ---------------------------------------------------------------------------
// Constants (vm-runtime.mjs / custom-os-runtime.mjs)

pub const KVM_CAPS: [&str; 6] = [
    "SETUID",
    "SETGID",
    "SETPCAP",
    "CHOWN",
    "FOWNER",
    "DAC_OVERRIDE",
];
pub const KVM_MEMORY_OVERHEAD_MIB: f64 = 512.0;
pub const KVM_STOP_TIMEOUT_SECS: u32 = 30;
pub const STANDARD_LOCALE: &str = "en_US.UTF-8";
pub const DOCKER_HOME_TMPFS_OPTS: &str = "rw,noexec,nosuid,nodev,mode=0755,size=4m";
pub const CUSTOM_OS_BRIDGE_TMPFS_DIR: &str = "/run/kin/bridge";
pub const CUSTOM_OS_BRIDGE_TMPFS_OPTS: &str = "rw,noexec,nosuid,nodev,size=16m,mode=1777";
pub const CUSTOM_OS_STORE_GUEST_DIR: &str = "/opt/kin/store";
pub const CUSTOM_OS_MANAGED_SETTINGS_D: &str =
    concat!("/", "etc", "/claude-code", "/managed-settings.d");
pub const CUSTOM_OS_ASSETS_GUEST_DIR: &str = "/opt/kin-os/crag-debian13";
pub const CUSTOM_OS_EROFS_FILENAME: &str = "kin-kvm-debian-13.erofs";
pub const DEFAULT_KVM_VSOCK_PORT: u32 = 7070;
pub const DEFAULT_KVM_AGENT_VSOCK_PORT: u32 = 7071;
pub const DEFAULT_KVM_STORE_MODE: &str = "auto";
pub const LXCFS_PROC_DIR: &str = "/var/lib/lxcfs/proc";
pub const LXCFS_PROC_FILES: [&str; 4] = ["cpuinfo", "meminfo", "stat", "uptime"];
pub const DOCKER_GUEST_BIN_DIR: &str = "/usr/local/bin";
pub const KVM_GUEST_BIN_DIR: &str = "/opt/kin-guest/usr/local/bin";
pub const CRAG_V2_SECCOMP_FILE: &str = "crag-v2-seccomp.json";
pub const KVM_VSOCK_SECCOMP_FILE: &str = "kvm-vsock-seccomp.json";

/// `docker/kin-kvm/guest/kin-kernel-cpu` (the CPU wrapper of non-CRAG kin-kernel).
pub const KERNEL_CPU_SCRIPT: &str = include_str!("../data/slotdrv/kin-kernel-cpu");
const CRAG_V2_SECCOMP_TEXT: &str = include_str!("../data/slotdrv/crag-v2-seccomp.json");
const KVM_VSOCK_SECCOMP_TEXT: &str = include_str!("../data/slotdrv/kvm-vsock-seccomp.json");

/// A seccomp profile shipped with the control plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeccompProfile {
    /// `crag-v2-seccomp.json`: CRAG v2 Docker slots (user namespaces).
    CragV2,
    /// `kvm-vsock-seccomp.json`: custom-erofs runners with vhost-vsock (Docker default + AF_VSOCK).
    KvmVsock,
}

impl SeccompProfile {
    pub fn file_name(self) -> &'static str {
        match self {
            SeccompProfile::CragV2 => CRAG_V2_SECCOMP_FILE,
            SeccompProfile::KvmVsock => KVM_VSOCK_SECCOMP_FILE,
        }
    }

    /// The profile file bytes (the Docker CLI sends the *content*; so must the Engine API).
    pub fn text(self) -> &'static str {
        match self {
            SeccompProfile::CragV2 => CRAG_V2_SECCOMP_TEXT,
            SeccompProfile::KvmVsock => KVM_VSOCK_SECCOMP_TEXT,
        }
    }

    /// Parsed profile (for comparing with what `docker inspect` reports).
    pub fn json(self) -> &'static JsValue {
        static CRAG: OnceLock<JsValue> = OnceLock::new();
        static VSOCK: OnceLock<JsValue> = OnceLock::new();
        let cell = match self {
            SeccompProfile::CragV2 => &CRAG,
            SeccompProfile::KvmVsock => &VSOCK,
        };
        cell.get_or_init(|| jsjson::parse(self.text()).expect("bundled seccomp profile is JSON"))
    }
}

/// One `--security-opt`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecurityOpt {
    NoNewPrivileges,
    /// `seccomp=<path>`: Node passes the host path of the bundled file.
    Seccomp {
        profile: SeccompProfile,
        path: String,
    },
    AppArmor(String),
}

impl SecurityOpt {
    /// The `docker run --security-opt` value (what Node passes to the CLI).
    pub fn render(&self) -> String {
        match self {
            SecurityOpt::NoNewPrivileges => "no-new-privileges".into(),
            SecurityOpt::Seccomp { path, .. } => format!("seccomp={path}"),
            SecurityOpt::AppArmor(p) => format!("apparmor={p}"),
        }
    }

    /// The `HostConfig.SecurityOpt` value for the Engine API: the Docker CLI
    /// replaces `seccomp=<file>` by `seccomp=<compact JSON of the file>`
    /// (`parseSecurityOpts`, `json.Compact`), which is also what `docker
    /// inspect` reports back and what the rebuild check compares.
    pub fn engine_value(&self) -> String {
        match self {
            SecurityOpt::Seccomp { profile, .. } => {
                format!("seccomp={}", json_compact(profile.text()))
            }
            other => other.render(),
        }
    }
}

/// Go `json.Compact`: drop insignificant whitespace, keep everything else byte for byte.
pub fn json_compact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut in_str, mut esc) = (false, false);
    for c in text.chars() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if !matches!(c, ' ' | '\t' | '\n' | '\r') {
            out.push(c);
        }
    }
    out
}

/// One element of the `docker run` command line, in Node's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunArg {
    Detach,
    Name(String),
    Hostname(String),
    Network(String),
    Ip(String),
    Restart(String),
    StopTimeout(u32),
    Memory(String),
    MemorySwap(String),
    MemoryReservation(String),
    PidsLimit(String),
    Cpus(String),
    User(String),
    GroupAdd(String),
    ReadOnly,
    Tmpfs {
        path: String,
        opts: String,
    },
    SecurityOpt(SecurityOpt),
    Init,
    CapDrop(String),
    CapAdd(String),
    Device(String),
    Label {
        key: String,
        value: String,
    },
    /// `-v src:dst[:ro]`.
    Volume {
        source: String,
        target: String,
        readonly: bool,
    },
    /// `--mount type=bind,source=…,target=…[,readonly]`.
    BindMount {
        source: String,
        target: String,
        readonly: bool,
    },
    MacAddress(String),
    Env(String),
    AddHost(String),
    Dns(String),
    DnsOpt(String),
    Workdir(String),
}

impl RunArg {
    fn render(&self, out: &mut Vec<String>) {
        let mut flag = |f: &str, v: String| {
            out.push(f.to_string());
            out.push(v);
        };
        match self {
            RunArg::Detach => out.push("-d".into()),
            RunArg::Name(v) => flag("--name", v.clone()),
            RunArg::Hostname(v) => flag("--hostname", v.clone()),
            RunArg::Network(v) => flag("--network", v.clone()),
            RunArg::Ip(v) => flag("--ip", v.clone()),
            RunArg::Restart(v) => flag("--restart", v.clone()),
            RunArg::StopTimeout(v) => flag("--stop-timeout", v.to_string()),
            RunArg::Memory(v) => flag("--memory", v.clone()),
            RunArg::MemorySwap(v) => flag("--memory-swap", v.clone()),
            RunArg::MemoryReservation(v) => flag("--memory-reservation", v.clone()),
            RunArg::PidsLimit(v) => flag("--pids-limit", v.clone()),
            RunArg::Cpus(v) => flag("--cpus", v.clone()),
            RunArg::User(v) => flag("--user", v.clone()),
            RunArg::GroupAdd(v) => flag("--group-add", v.clone()),
            RunArg::ReadOnly => out.push("--read-only".into()),
            RunArg::Tmpfs { path, opts } => flag("--tmpfs", format!("{path}:{opts}")),
            RunArg::SecurityOpt(o) => flag("--security-opt", o.render()),
            RunArg::Init => out.push("--init".into()),
            RunArg::CapDrop(v) => flag("--cap-drop", v.clone()),
            RunArg::CapAdd(v) => flag("--cap-add", v.clone()),
            RunArg::Device(v) => flag("--device", v.clone()),
            RunArg::Label { key, value } => flag("--label", format!("{key}={value}")),
            RunArg::Volume {
                source,
                target,
                readonly,
            } => flag(
                "-v",
                format!("{source}:{target}{}", if *readonly { ":ro" } else { "" }),
            ),
            RunArg::BindMount {
                source,
                target,
                readonly,
            } => flag(
                "--mount",
                format!(
                    "type=bind,source={source},target={target}{}",
                    if *readonly { ",readonly" } else { "" }
                ),
            ),
            RunArg::MacAddress(v) => flag("--mac-address", v.clone()),
            RunArg::Env(v) => flag("-e", v.clone()),
            RunArg::AddHost(v) => flag("--add-host", v.clone()),
            RunArg::Dns(v) => flag("--dns", v.clone()),
            RunArg::DnsOpt(v) => flag("--dns-opt", v.clone()),
            RunArg::Workdir(v) => flag("-w", v.clone()),
        }
    }
}

/// What the container is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecKind {
    DockerSlot,
    KvmRunner,
}

/// Where the image reference came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageSource {
    /// Catalog tag (`imageForKernel` / `kvmImageForKernel`): mutable.
    Catalog,
    /// `vm.machine.kvm_image_id` (Node: compat point 8).
    Pinned,
    /// Image ID of the runner being replaced (Rust-only, DIFFERENCES.md D11).
    InheritedFromRunner,
}

/// The image a container is created from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageChoice {
    pub image: String,
    pub source: ImageSource,
}

/// A mount as Docker sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountView<'a> {
    pub source: &'a str,
    pub target: &'a str,
    pub readonly: bool,
}

/// A slot container to create.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerSpec {
    pub kind: SpecKind,
    pub args: Vec<RunArg>,
    pub image: ImageChoice,
    pub cmd: Vec<String>,
}

impl ContainerSpec {
    /// `docker run …` argv without the leading `docker` (byte-identical to Node).
    pub fn to_run_argv(&self) -> Vec<String> {
        let mut out = vec!["run".to_string()];
        for a in &self.args {
            a.render(&mut out);
        }
        out.push(self.image.image.clone());
        out.extend(self.cmd.iter().cloned());
        out
    }

    fn find<'s, T: 's>(&'s self, f: impl Fn(&'s RunArg) -> Option<T>) -> Option<T> {
        self.args.iter().find_map(f)
    }

    pub fn name(&self) -> &str {
        self.find(|a| match a {
            RunArg::Name(v) => Some(v.as_str()),
            _ => None,
        })
        .unwrap_or("")
    }

    pub fn network(&self) -> &str {
        self.find(|a| match a {
            RunArg::Network(v) => Some(v.as_str()),
            _ => None,
        })
        .unwrap_or("")
    }

    pub fn memory(&self) -> Option<&str> {
        self.find(|a| match a {
            RunArg::Memory(v) => Some(v.as_str()),
            _ => None,
        })
    }

    pub fn env(&self) -> Vec<&str> {
        self.args
            .iter()
            .filter_map(|a| match a {
                RunArg::Env(v) => Some(v.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Value of an env var (last wins, like Docker).
    pub fn env_value(&self, key: &str) -> Option<&str> {
        self.env()
            .into_iter()
            .rev()
            .find_map(|e| e.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
    }

    pub fn labels(&self) -> Vec<(&str, &str)> {
        self.args
            .iter()
            .filter_map(|a| match a {
                RunArg::Label { key, value } => Some((key.as_str(), value.as_str())),
                _ => None,
            })
            .collect()
    }

    pub fn mounts(&self) -> Vec<MountView<'_>> {
        self.args
            .iter()
            .filter_map(|a| match a {
                RunArg::Volume {
                    source,
                    target,
                    readonly,
                }
                | RunArg::BindMount {
                    source,
                    target,
                    readonly,
                } => Some(MountView {
                    source,
                    target,
                    readonly: *readonly,
                }),
                _ => None,
            })
            .collect()
    }

    pub fn security_opts(&self) -> Vec<&SecurityOpt> {
        self.args
            .iter()
            .filter_map(|a| match a {
                RunArg::SecurityOpt(o) => Some(o),
                _ => None,
            })
            .collect()
    }

    /// The canonical JSON form used by the golden tests (same shape as the
    /// generator's `normalizeRun`).
    pub fn normalized(&self) -> JsValue {
        let mut o = JsObject::new();
        let one = |f: &dyn Fn(&RunArg) -> Option<String>| -> JsValue {
            self.args
                .iter()
                .filter_map(f)
                .last()
                .map(JsValue::from)
                .unwrap_or(JsValue::Null)
        };
        let many = |f: &dyn Fn(&RunArg) -> Option<String>| -> JsValue {
            JsValue::Array(self.args.iter().filter_map(f).map(JsValue::from).collect())
        };
        o.set(
            "name",
            one(&|a| matches!(a, RunArg::Name(_)).then(|| render_value(a))),
        );
        o.set(
            "hostname",
            one(&|a| matches!(a, RunArg::Hostname(_)).then(|| render_value(a))),
        );
        o.set(
            "network",
            one(&|a| matches!(a, RunArg::Network(_)).then(|| render_value(a))),
        );
        o.set(
            "ip",
            one(&|a| matches!(a, RunArg::Ip(_)).then(|| render_value(a))),
        );
        o.set(
            "restart",
            one(&|a| matches!(a, RunArg::Restart(_)).then(|| render_value(a))),
        );
        o.set(
            "stop_timeout",
            one(&|a| matches!(a, RunArg::StopTimeout(_)).then(|| render_value(a))),
        );
        o.set(
            "memory",
            one(&|a| matches!(a, RunArg::Memory(_)).then(|| render_value(a))),
        );
        o.set(
            "memory_swap",
            one(&|a| matches!(a, RunArg::MemorySwap(_)).then(|| render_value(a))),
        );
        o.set(
            "memory_reservation",
            one(&|a| matches!(a, RunArg::MemoryReservation(_)).then(|| render_value(a))),
        );
        o.set(
            "pids_limit",
            one(&|a| matches!(a, RunArg::PidsLimit(_)).then(|| render_value(a))),
        );
        o.set(
            "cpus",
            one(&|a| matches!(a, RunArg::Cpus(_)).then(|| render_value(a))),
        );
        o.set(
            "user",
            one(&|a| matches!(a, RunArg::User(_)).then(|| render_value(a))),
        );
        o.set(
            "group_add",
            many(&|a| matches!(a, RunArg::GroupAdd(_)).then(|| render_value(a))),
        );
        o.set("read_only", self.args.contains(&RunArg::ReadOnly));
        o.set("init", self.args.contains(&RunArg::Init));
        o.set(
            "tmpfs",
            many(&|a| matches!(a, RunArg::Tmpfs { .. }).then(|| render_value(a))),
        );
        o.set(
            "security_opt",
            many(&|a| matches!(a, RunArg::SecurityOpt(_)).then(|| render_value(a))),
        );
        o.set(
            "cap_drop",
            many(&|a| matches!(a, RunArg::CapDrop(_)).then(|| render_value(a))),
        );
        o.set(
            "cap_add",
            many(&|a| matches!(a, RunArg::CapAdd(_)).then(|| render_value(a))),
        );
        o.set(
            "devices",
            many(&|a| matches!(a, RunArg::Device(_)).then(|| render_value(a))),
        );
        let mut labels = JsObject::new();
        for (k, v) in self.labels() {
            labels.set(k, v);
        }
        o.set("labels", labels);
        o.set(
            "mounts",
            JsValue::Array(
                self.args
                    .iter()
                    .filter_map(|a| match a {
                        RunArg::Volume {
                            source,
                            target,
                            readonly,
                        }
                        | RunArg::BindMount {
                            source,
                            target,
                            readonly,
                        } => {
                            let mut m = JsObject::new();
                            m.set("type", "bind");
                            m.set("source", source.clone());
                            m.set("target", target.clone());
                            m.set("readonly", *readonly);
                            Some(JsValue::Object(m))
                        }
                        _ => None,
                    })
                    .collect(),
            ),
        );
        o.set(
            "env",
            many(&|a| matches!(a, RunArg::Env(_)).then(|| render_value(a))),
        );
        o.set(
            "add_host",
            many(&|a| matches!(a, RunArg::AddHost(_)).then(|| render_value(a))),
        );
        o.set(
            "dns",
            many(&|a| matches!(a, RunArg::Dns(_)).then(|| render_value(a))),
        );
        o.set(
            "dns_opt",
            many(&|a| matches!(a, RunArg::DnsOpt(_)).then(|| render_value(a))),
        );
        o.set(
            "workdir",
            one(&|a| matches!(a, RunArg::Workdir(_)).then(|| render_value(a))),
        );
        o.set(
            "mac_address",
            one(&|a| matches!(a, RunArg::MacAddress(_)).then(|| render_value(a))),
        );
        o.set("detach", self.args.contains(&RunArg::Detach));
        o.set("image", self.image.image.clone());
        o.set(
            "cmd",
            JsValue::Array(self.cmd.iter().cloned().map(JsValue::from).collect()),
        );
        JsValue::Object(o)
    }
}

fn render_value(a: &RunArg) -> String {
    let mut v = Vec::new();
    a.render(&mut v);
    v.pop().unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Inputs

/// The kernel's DMI directory, also the bind target of a Docker slot's own DMI files.
pub const SYS_DMI_ID: &str = "/sys/devices/virtual/dmi/id";

/// Host-level facts Node probes at call time.
#[derive(Clone, Debug)]
pub struct HostFacts {
    /// Project root as the control plane sees it (Node `projectRoot`).
    pub project_root: String,
    /// Working directory for `path.resolve` (the control plane runs with `/`).
    pub cwd: String,
    /// Container → host path map (`hostMapEntries`, see [`crate::host_path`]).
    pub host_map: Vec<MountEntry>,
    /// `process.getuid() === 0`.
    pub running_as_root: bool,
    /// `process.getgid()` (only used when not root: `--group-add`).
    pub gid: u32,
    /// Directory holding `crag-v2-seccomp.json` / `kvm-vsock-seccomp.json` on the
    /// host (Node: the module directory `src/lib/vm`).
    pub seccomp_dir: String,
    /// `process.platform === 'linux'`.
    pub linux: bool,
    /// `/sys/module/apparmor/parameters/enabled` is `Y`.
    pub apparmor_enabled: bool,
    /// `/proc/sys/kernel/apparmor_restrict_unprivileged_userns` is `1`.
    pub userns_restricted: bool,
    /// `/dev/vhost-vsock` opens read-write.
    pub vhost_vsock_usable: bool,
    /// `/dev/vsock` exists.
    pub vsock_device: bool,
    /// All four `/var/lib/lxcfs/proc/*` files exist.
    pub lxcfs_files: bool,
    /// [`SYS_DMI_ID`] exists. WSL2 and some ARM kernels lack it, and runc cannot create a mount
    /// point inside sysfs, so binding over it there would fail the container start.
    pub sys_dmi_id: bool,
    /// `KIN_KERNEL_BIN` is set and exists (`mountKernel`).
    pub kernel_bin: bool,
    /// `oauthAuthBinPath(projectRoot)` exists.
    pub oauth_helper: bool,
}

impl HostFacts {
    pub fn host_of(&self, p: &str) -> String {
        map_host_path(p, &self.host_map, &self.cwd)
    }

    fn seccomp(&self, profile: SeccompProfile) -> SecurityOpt {
        SecurityOpt::Seccomp {
            profile,
            path: jspath::join(&[&self.seccomp_dir, profile.file_name()]),
        }
    }
}

/// Per-slot facts gathered by the driver before building.
#[derive(Clone, Debug, Default)]
pub struct SlotFacts {
    /// `ensureSlotComputer` result: MAC (Docker slots) and hostname.
    pub computer_mac: String,
    pub computer_hostname: String,
    /// `vms/<id>/cli-home/.kin/kin-kernel` exists (wrap CLI sample).
    pub wrap_kernel: bool,
    /// The image carries `org.vm2api.regular-etc-targets=1`.
    pub regular_etc_targets: bool,
    /// Which of `os-release`, `localtime`, `timezone` under the computer's
    /// `system/etc` are regular (non-symlink) files.
    pub etc_regular_files: Vec<String>,
    /// `activeCragManifestForSlot(...).capabilities` (raw).
    pub active_crag_caps: Option<JsValue>,
    /// Contents of `vms/<id>/kvm/fingerprint/qemu-smbios.args`.
    pub smbios_args: Option<String>,
    /// Value Node would get from `crypto.randomUUID()` for an invalid SMBIOS UUID.
    pub fallback_uuid: String,
    /// Resolved accelerator of a KVM runner (`kvm` | `tcg`).
    pub accel: String,
    /// custom-erofs / custom-OS facts (not used in production).
    pub custom: CustomFacts,
    /// The computer is an Apple persona (`macos_persona.json`): a Docker slot shows it as a Mac.
    pub macos: Option<MacosFacts>,
    /// Read-only physical-machine persona overrides (`/sys/devices/virtual/dmi/id`, `/proc/cpuinfo`, etc.).
    pub physical_persona: PhysicalPersonaFacts,
}

/// Which physical-machine persona files/dirs exist and should be mounted read-only into a Docker slot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PhysicalPersonaFacts {
    pub sys_dmi_id: bool,
    pub usr_lib_os_release: bool,
    pub etc_timezone: bool,
    pub proc_cpuinfo: bool,
    pub proc_meminfo: bool,
    pub host_alias: bool,
}

fn read_trimmed(path: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn write_atomic_0644(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        if existing == content {
            return Ok(());
        }
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644));
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Materialize per-slot bare-metal `system/proc/{cpuinfo,meminfo}` from `system/hardware/*`.
/// Never emits a `hypervisor` CPUID flag. Returns `(cpuinfo_ready, meminfo_ready)`.
pub fn ensure_persona_proc_files(fingerprint_dir: &std::path::Path) -> (bool, bool) {
    let hw = fingerprint_dir.join("system").join("hardware");
    if !hw.is_dir() {
        return (false, false);
    }
    let proc_dir = fingerprint_dir.join("system").join("proc");
    if std::fs::create_dir_all(&proc_dir).is_err() {
        return (false, false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&proc_dir, std::fs::Permissions::from_mode(0o755));
    }

    let brand = read_trimmed(&hw.join("cpu_brand"))
        .unwrap_or_else(|| "12th Gen Intel(R) Core(TM) i5-12400".into());
    let is_amd =
        brand.to_ascii_lowercase().contains("amd") || brand.to_ascii_lowercase().contains("ryzen");
    let vendor_id = if is_amd {
        "AuthenticAMD"
    } else {
        "GenuineIntel"
    };
    let logical = read_trimmed(&hw.join("logical_cpus"))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(8)
        .clamp(1, 128);
    let cores = read_trimmed(&hw.join("physical_cores"))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or((logical / 2).max(1))
        .clamp(1, logical);
    let family = read_trimmed(&hw.join("cpu_family"))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(if is_amd { 25 } else { 6 });
    let model = read_trimmed(&hw.join("cpu_model"))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(if is_amd { 80 } else { 154 });
    let stepping = read_trimmed(&hw.join("cpu_stepping"))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    let (mhz, cache_kb, bogomips, flags, bugs) = if is_amd {
        (
            "3400.000",
            "512 KB",
            "7785.40",
            "fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 ht syscall nx mmxext fxsr_opt pdpe1gb rdtscp lm constant_tsc rep_good nopl nonstop_tsc cpuid extd_apicid aperfmperf rapl pni pclmulqdq monitor ssse3 fma cx16 sse4_1 sse4_2 movbe popcnt aes xsave avx f16c rdrand lahf_lm cmp_legacy svm extapic cr8_legacy abm sse4a misalignsse 3dnowprefetch osvw ibs skinit wdt tce topoext perfctr_core perfctr_nb bpext perfctr_llc mwaitx cpb cat_l3 cdp_l3 hw_pstate ssbd mba ibrs ibpb stibp vmmcall fsgsbase bmi1 avx2 smep bmi2 erms invpcid cqm rdt_a rdseed adx smap clflushopt clwb sha_ni xsaveopt xsavec xgetbv1 xsaves clzero irperf xsaveerptr rdpru wbnoinvd cppc arat npt lbrv svm_lock nrip_save tsc_scale vmcb_clean flushbyasid decodeassists pausefilter pfthreshold avic v_vmsave_vmload vgif v_spec_ctrl umip pku ospke vaes vpclmulqdq rdpid overflow_recov succor smca fsrm",
            "sysret_ss_attrs spectre_v1 spectre_v2 spec_store_bypass srso",
        )
    } else {
        (
            "2600.000",
            "18432 KB",
            "5200.00",
            "fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush dts acpi mmx fxsr sse sse2 ss ht tm pbe syscall nx pdpe1gb rdtscp lm constant_tsc art arch_perfmon pebs bts rep_good nopl xtopology nonstop_tsc cpuid aperfmperf tsc_known_freq pni pclmulqdq dtes64 monitor ds_cpl vmx smx est tm2 ssse3 sdbg fma cx16 xtpr pdcm pcid sse4_1 sse4_2 x2apic movbe popcnt tsc_deadline_timer aes xsave avx f16c rdrand lahf_lm abm 3dnowprefetch cpuid_fault epb invpcid_single ssbd ibrs ibpb stibp ibrs_enhanced tpr_shadow vnmi flexpriority ept vpid ept_ad fsgsbase tsc_adjust bmi1 avx2 smep bmi2 erms invpcid rdseed adx smap clflushopt clwb intel_pt sha_ni xsaveopt xsavec xgetbv1 xsaves split_lock_detect avx_vnni dtherm ida arat pln pts hwp hwp_notify hwp_act_window hwp_epp hwp_pkg_req hfi umip pku ospke waitpkg gfni vaes vpclmulqdq rdpid movdiri movdir64b fsrm md_clear serialize arch_lbr ibt flush_l1d arch_capabilities",
            "spectre_v1 spectre_v2 spec_store_bypass swapgs eibrs_pbrsb bhi",
        )
    };
    let mut cpuinfo = String::new();
    for i in 0..logical {
        let core_id = i % cores;
        cpuinfo.push_str(&format!(
            "processor	: {i}
vendor_id	: {vendor_id}
cpu family	: {family}
model		: {model}
model name	: {brand}
stepping	: {stepping}
microcode	: 0xa50000d
cpu MHz		: {mhz}
cache size	: {cache_kb}
physical id	: 0
siblings	: {logical}
core id		: {core_id}
cpu cores	: {cores}
apicid		: {i}
initial apicid	: {i}
fpu		: yes
fpu_exception	: yes
cpuid level	: 22
wp		: yes
flags		: {flags}
bugs		: {bugs}
bogomips	: {bogomips}
TLB size	: 2560 4K pages
clflush size	: 64
cache_alignment	: 64
address sizes	: 48 bits physical, 48 bits virtual
power management:

"
        ));
    }

    let ram_bytes = read_trimmed(&hw.join("ram_bytes"))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(16u64 * 1024 * 1024 * 1024)
        .max(4u64 * 1024 * 1024 * 1024);
    let total_kb = ram_bytes / 1024;
    let seed_byte = read_trimmed(
        &fingerprint_dir
            .join("system")
            .join("etc")
            .join("machine-id"),
    )
    .and_then(|s| s.bytes().next())
    .unwrap_or(7) as u64;
    let free_pct = 54 + (seed_byte % 14);
    let free_kb = total_kb * free_pct / 100;
    let buffers_kb = total_kb * 3 / 100;
    let cached_kb = total_kb * 18 / 100;
    let avail_kb = (free_kb + buffers_kb + cached_kb).min(total_kb * 92 / 100);
    let active_kb = total_kb * 22 / 100;
    let inactive_kb = total_kb * 16 / 100;
    let slab_kb = total_kb * 4 / 100;
    let meminfo = format!(
        "MemTotal:       {total_kb:>8} kB
MemFree:        {free_kb:>8} kB
MemAvailable:   {avail_kb:>8} kB
Buffers:        {buffers_kb:>8} kB
Cached:         {cached_kb:>8} kB
SwapCached:            0 kB
Active:         {active_kb:>8} kB
Inactive:       {inactive_kb:>8} kB
SwapTotal:       8388608 kB
SwapFree:        8388608 kB
Dirty:                64 kB
Writeback:             0 kB
AnonPages:      {active_kb:>8} kB
Mapped:           524288 kB
Shmem:            131072 kB
Slab:           {slab_kb:>8} kB
Hugepagesize:       2048 kB
"
    );

    let cpu_path = proc_dir.join("cpuinfo");
    let mem_path = proc_dir.join("meminfo");
    let cpu_ok = write_atomic_0644(&cpu_path, &cpuinfo).is_ok() && cpu_path.is_file();
    let mem_ok = write_atomic_0644(&mem_path, &meminfo).is_ok() && mem_path.is_file();
    (cpu_ok, mem_ok)
}

/// What a macOS computer directory offers for the Docker projection.
#[derive(Clone, Debug, Default)]
pub struct MacosFacts {
    /// `/System` source relative to the computer dir: `system/System` (new layout) or
    /// `persona/System` (older `kin-computer`); `None` = neither exists.
    pub system_rel: Option<String>,
    /// `system/Library` exists (`/Library/Application Support/ClaudeCode/…`).
    pub library: bool,
}

/// Where the macOS persona tools (`sw_vers`, `system_profiler`, `uname`, …) sit inside a Docker slot.
pub const MACOS_PERSONA_BIN: &str = "/var/lib/kin-persona/persona/usr/local/bin";
/// The slot images' `PATH` (a superset of every `docker/kin-os/*` image `ENV PATH`).
pub const SLOT_IMAGE_PATH: &str = "/usr/local/lib/nodejs/current/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The `/Users/<user>` home of a macOS Docker slot: the darwin profile's `machine_home`
/// when it is a plain `/Users/<name>`, else `/Users/<slot user>`.
fn macos_user_home(vm: &JsValue, slot_user: &str) -> String {
    let profile_home = vm
        .get("machine_profile")
        .filter(|p| p.get("os_family").and_then(JsValue::as_str) == Some("darwin"))
        .and_then(|p| p.get("machine_home"))
        .and_then(JsValue::as_str)
        .and_then(|h| h.strip_prefix("/Users/"))
        .filter(|u| crate::kind::is_valid_slot_username(&JsValue::from(*u)));
    format!("/Users/{}", profile_home.unwrap_or(slot_user))
}

/// Facts only the custom-OS branches read (production runs none of them).
#[derive(Clone, Debug, Default)]
pub struct CustomFacts {
    /// The shared store dir ([`shared_store_dir`]) exists after the shared-store sync.
    pub store_dir: bool,
    /// Files present in [`crag_debian13_os_dir`].
    pub os_assets: Vec<String>,
    /// `<computer>/system/etc/claude-code/managed-settings.d` exists.
    pub managed_settings: bool,
    /// `ensureSlotAgentToken(kvmDir)`.
    pub agent_token: String,
    /// `allocateCid(vm.id)` when vhost-vsock is usable.
    pub vsock_cid: Option<u32>,
}

/// Why no spec could be built (each maps to a Node failure).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpecError {
    #[error("host-runtime slots do not run in a Docker/KVM container")]
    HostRuntimeNotContainer,
    #[error("{0}")]
    InvalidMachine(#[from] InvalidMachine),
    #[error("bound SOCKS5 network required; refusing host/bridge fallback")]
    NetworkMissing,
    #[error("shared_ip_missing")]
    SharedIpMissing,
    #[error("computer MAC missing")]
    ComputerMacMissing,
    #[error("projectRoot required")]
    ProjectRootRequired,
    #[error("vm id required")]
    VmIdRequired,
}

/// Inputs of [`build_spec`].
pub struct SpecInput<'a> {
    /// The record after [`prepare_for_start`].
    pub vm: &'a JsValue,
    pub routing: &'a JsValue,
    pub env: &'a SlotEnv,
    pub host: &'a HostFacts,
    pub slot: &'a SlotFacts,
    /// `validTimezone(vm.timezone)` from [`prepare_for_start`].
    pub zone: &'a str,
    pub image: ImageChoice,
}

/// What [`prepare_for_start`] did to the record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prepared {
    pub zone: String,
}

/// The record mutations `startVmRuntimeAdmitted` makes before building argv
/// (vm-runtime.mjs:1999-2003, :2030): catalog kernel, valid time zone,
/// default locale, shared-egress address.
pub fn prepare_for_start(vm: &mut JsValue, shared_ip: Option<&str>) -> Prepared {
    let JsValue::Object(o) = vm else {
        return Prepared {
            zone: String::new(),
        };
    };
    let kernel = match o.get("kernel") {
        Some(k) if k.truthy() && os_spec(&k.to_js_string()).is_some() => k.clone(),
        _ => JsValue::from("ubuntu-24.04"),
    };
    o.set("kernel", kernel);
    let zone = crate::machine_profile::valid_timezone(&str_or_empty(o.get("timezone")));
    if !zone.is_empty() {
        o.set("timezone", zone.clone());
    }
    if !o.get("locale").is_some_and(JsValue::truthy) {
        o.set("locale", STANDARD_LOCALE);
    }
    if let Some(ip) = shared_ip.filter(|ip| !ip.is_empty()) {
        let mut runtime = match o.get("runtime") {
            Some(JsValue::Object(r)) => r.clone(),
            _ => JsObject::new(),
        };
        runtime.set("egress_mode", "shared");
        runtime.set("shared_ip", ip);
        o.set("runtime", runtime);
    }
    Prepared { zone }
}

/// The image `startVmRuntimeAdmitted` starts from (vm-runtime.mjs:2007-2011).
pub fn start_image(vm: &JsValue, env: &SlotEnv) -> ImageChoice {
    if let Some(pin) = pinned_kvm_image(vm) {
        return ImageChoice {
            image: pin,
            source: ImageSource::Pinned,
        };
    }
    let kernel = str_or_empty(vm.get("kernel"));
    let image = if crate::kind::is_kvm_runtime(vm) {
        kvm_image_for_kernel(&kernel, env)
    } else {
        docker_slot_image(vm, &JsValue::Null, env)
    };
    ImageChoice {
        image,
        source: ImageSource::Catalog,
    }
}

/// `slotRestartPolicy(vm, routing)`.
pub fn slot_restart_policy(vm: &JsValue, routing: &JsValue) -> &'static str {
    if resolve_kernel_dataplane(vm, routing) == Some("crag")
        || !is_local_egress_proxy(vm.get("proxy"))
    {
        "no"
    } else {
        "unless-stopped"
    }
}

/// `slotNetworkArgs(vm)` + the host/bridge refusal of the start path.
pub fn slot_network_args(vm: &JsValue) -> Result<(String, Option<String>), SpecError> {
    let network = slot_network_for_vm(vm);
    if network.is_empty() {
        return Err(SpecError::NetworkMissing);
    }
    let ip = if is_shared_mode_vm(vm) {
        let ip = trimmed(vm.get("runtime").and_then(|r| r.get("shared_ip")));
        if ip.is_empty() {
            return Err(SpecError::SharedIpMissing);
        }
        Some(ip)
    } else {
        None
    };
    if network == "host" || network == "bridge" {
        return Err(SpecError::NetworkMissing);
    }
    Ok((network, ip))
}

/// `cragDockerAppArmorProfile(options)` from the two host probes.
pub fn crag_docker_apparmor_profile(
    apparmor_enabled: bool,
    userns_restricted: bool,
) -> Option<&'static str> {
    if userns_restricted {
        Some("vm2api-crag-docker")
    } else if apparmor_enabled {
        Some("unconfined")
    } else {
        None
    }
}

/// `isV4CustomOsDockerSlot(vm, routing, { capabilities })`.
pub fn is_v4_custom_os_docker_slot(
    vm: &JsValue,
    routing: &JsValue,
    caps: Option<&JsValue>,
    env: &SlotEnv,
) -> bool {
    if !is_custom_os_slot(vm, &ModeOpts::default(), env) {
        return false;
    }
    if !matches!(vm, JsValue::Object(_)) || crate::kind::is_kvm_runtime(vm) || is_codex_vm(vm) {
        return false;
    }
    if !is_crag_v2(vm, routing) {
        return false;
    }
    if is_headless_bridge_slot(Some(vm), &CragOpts::caps(caps)) {
        return true;
    }
    let explicit_caps = matches!(caps, Some(JsValue::Array(a)) if !a.is_empty());
    is_crag_debian13_kernel(&str_or_empty(vm.get("kernel"))) && !explicit_caps
}

/// `slotContainerCommand(vm, { wrapKernel, routing })`.
pub fn slot_container_command(
    vm: &JsValue,
    routing: &JsValue,
    wrap_kernel: bool,
    env: &SlotEnv,
) -> Vec<String> {
    if is_codex_vm(vm) {
        return vec!["sleep".into(), "infinity".into()];
    }
    let exe = if wrap_kernel {
        format!(
            "{}/.kin/kin-kernel",
            crate::kind::slot_home(vm, &ModeOpts::default(), env)
        )
    } else {
        "/usr/local/bin/kin-kernel".to_string()
    };
    let argv = vec![
        exe,
        "--gateway-worker".into(),
        "--config".into(),
        "/run/kin/kernel.json".into(),
    ];
    if uses_kernel_cpu_limit(vm, routing) {
        let mut cmd = vec![
            "/bin/sh".to_string(),
            "-c".into(),
            KERNEL_CPU_SCRIPT.into(),
            "kin-kernel-cpu".into(),
        ];
        cmd.extend(argv);
        cmd
    } else {
        argv
    }
}

fn vol(source: String, target: &str, readonly: bool) -> RunArg {
    RunArg::Volume {
        source,
        target: target.to_string(),
        readonly,
    }
}

fn label_args(id: &str, kernel: &str, kvm: bool) -> Vec<RunArg> {
    vec![
        RunArg::Label {
            key: "kin.vm".into(),
            value: "1".into(),
        },
        RunArg::Label {
            key: "kin.vm.id".into(),
            value: id.to_string(),
        },
        RunArg::Label {
            key: "kin.vm.name".into(),
            value: display_name(id),
        },
        RunArg::Label {
            key: "kin.vm.os".into(),
            value: kernel.to_string(),
        },
        RunArg::Label {
            key: "kin.vm.runtime".into(),
            value: if kvm { "kvm" } else { "docker" }.into(),
        },
    ]
}

fn guest_bin_args(h: &HostFacts, guest_dir: &str) -> Vec<RunArg> {
    if !(h.kernel_bin || h.oauth_helper) {
        return Vec::new();
    }
    vec![vol(
        h.host_of(&slot_guest_bin_dir(&h.project_root)),
        guest_dir,
        true,
    )]
}

fn dns_args(env: &SlotEnv, out: &mut Vec<RunArg>) {
    if env.get("KIN_VM_HOST_GATEWAY") == Some("1") {
        out.push(RunArg::AddHost("host.docker.internal:host-gateway".into()));
    }
    out.push(RunArg::Dns("8.8.8.8".into()));
    out.push(RunArg::DnsOpt("use-vc".into()));
}

fn native_profile_env(
    vm: &JsValue,
    routing: &JsValue,
    opts: &CragOpts,
    env: &SlotEnv,
) -> Vec<String> {
    if is_codex_vm(vm) || !is_native_multisession_slot(vm, routing, opts) {
        return Vec::new();
    }
    let limits = slot_creation_limits(vm, routing, opts, env);
    let mut out = vec![format!("CRAG_SHM_PROFILE={NATIVE_MULTISESSION_PROFILE}")];
    if let Some(high) = limits.memory_high_mib.filter(|m| *m != 0.0 && !m.is_nan()) {
        out.push(format!(
            "CRAG_MEMORY_HIGH_MIB={}",
            js_number_to_string(high)
        ));
    }
    out
}

/// `resolveHostSharedStoreDir(projectRoot)`: `KIN_SHARED_STORE_DIR` or `<project>/store`.
pub fn shared_store_dir(h: &HostFacts, env: &SlotEnv, vm: &JsValue) -> String {
    vm2_core::crag_target::store_dir(
        shared_store_base(h, env),
        crate::kernel_config::slot_crag_arch(vm, env, std::env::consts::ARCH),
    )
}

pub fn shared_store_base(h: &HostFacts, env: &SlotEnv) -> String {
    let explicit = env.trimmed("KIN_SHARED_STORE_DIR");
    if explicit.is_empty() {
        jspath::resolve(&h.cwd, &[&h.project_root, "store"])
    } else {
        jspath::resolve(&h.cwd, &[&explicit])
    }
}

/// `resolveHostCragDebian13OsDir(projectRoot)`: `KIN_CRAG_DEBIAN13_OS_DIR` or `<project>/share/os/crag-debian13`.
pub fn crag_debian13_os_dir(h: &HostFacts, env: &SlotEnv) -> String {
    let explicit = env.trimmed("KIN_CRAG_DEBIAN13_OS_DIR");
    if explicit.is_empty() {
        jspath::resolve(&h.cwd, &[&h.project_root, "share", "os", "crag-debian13"])
    } else {
        jspath::resolve(&h.cwd, &[&explicit])
    }
}

/// Fingerprint directory of a slot (`fingerprintDir`).
pub fn fingerprint_dir(project_root: &str, vm_id: &str) -> String {
    jspath::join(&[project_root, "vms", vm_id, "kvm", "fingerprint"])
}

/// `ensureGuestMachineIdFile` path when the record carries a valid guest machine-id.
pub fn guest_machine_id_file(project_root: &str, vm: &JsValue) -> Option<String> {
    let id = trimmed(
        vm.get("fingerprint")
            .and_then(|f| f.get("guest_machine_id")),
    );
    let vm_id = str_or_empty(vm.get("id"));
    let valid = id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit());
    (valid && !vm_id.is_empty() && !project_root.is_empty())
        .then(|| guest_machine_id_path(project_root, &vm_id))
}

/// Build the container spec for a local slot (Docker slot or KVM runner).
pub fn build_spec(i: &SpecInput) -> Result<ContainerSpec, SpecError> {
    if i.host.project_root.is_empty() {
        return Err(SpecError::ProjectRootRequired);
    }
    if str_or_empty(i.vm.get("id")).is_empty() {
        return Err(SpecError::VmIdRequired);
    }
    match runtime_kind(i.vm) {
        RuntimeKind::Host => Err(SpecError::HostRuntimeNotContainer),
        RuntimeKind::Kvm => kvm_runner_spec(i),
        RuntimeKind::Docker => docker_slot_spec(i),
    }
}

fn docker_slot_spec(i: &SpecInput) -> Result<ContainerSpec, SpecError> {
    let (vm, routing, env, h, s) = (i.vm, i.routing, i.env, i.host, i.slot);
    let cpus = slot_docker_cpus(vm)?;
    let id = str_or_empty(vm.get("id"));
    let kernel = str_or_empty(vm.get("kernel"));
    let paths = slot_paths(&h.project_root, &id, vm, env);
    let home = paths.home_dir.clone();
    let (network, ip) = slot_network_args(vm)?;
    if s.computer_mac.is_empty() {
        return Err(SpecError::ComputerMacMissing);
    }
    let crag = resolve_kernel_dataplane(vm, routing) == Some("crag");
    let caps = if crag {
        s.active_crag_caps.as_ref()
    } else {
        None
    };
    let opts = CragOpts::caps(caps);
    let mode = ModeOpts::default();

    let mut a = vec![
        RunArg::Detach,
        RunArg::Name(container_name(&id)),
        RunArg::Hostname(s.computer_hostname.clone()),
    ];
    a.push(RunArg::Network(network));
    if let Some(ip) = ip {
        a.push(RunArg::Ip(ip));
    }
    a.push(RunArg::Restart(slot_restart_policy(vm, routing).into()));
    // dockerSlotResourceArgs
    let limits = slot_creation_limits(vm, routing, &opts, env);
    a.push(RunArg::Memory(limits.memory.clone()));
    a.push(RunArg::MemorySwap(limits.memory.clone()));
    if let Some(high) = limits.memory_high() {
        a.push(RunArg::MemoryReservation(high));
    }
    a.push(RunArg::PidsLimit(js_number_to_string(limits.pids)));
    if cpus > 0.0 {
        a.push(RunArg::Cpus(js_number_to_string(cpus)));
    }
    a.push(RunArg::User(runtime_user(vm, env)));
    if !h.running_as_root {
        a.push(RunArg::GroupAdd(h.gid.to_string()));
    }
    a.push(RunArg::ReadOnly);
    let native = is_native_multisession_slot(vm, routing, &opts);
    a.push(RunArg::Tmpfs {
        path: "/tmp".into(),
        opts: format!(
            "rw,noexec,nosuid,size={}",
            if native { "64m" } else { "32m" }
        ),
    });
    // cragDockerSandboxArgs
    a.push(RunArg::SecurityOpt(SecurityOpt::NoNewPrivileges));
    if is_crag_v2(vm, routing) {
        a.push(RunArg::Init);
        if !(is_v4_custom_os_docker_slot(vm, routing, caps, env) && !native) {
            a.push(RunArg::SecurityOpt(h.seccomp(SeccompProfile::CragV2)));
            if let Some(p) = crag_docker_apparmor_profile(h.apparmor_enabled, h.userns_restricted) {
                a.push(RunArg::SecurityOpt(SecurityOpt::AppArmor(p.into())));
            }
        }
    }
    a.push(RunArg::CapDrop("ALL".into()));
    a.extend(label_args(&id, &kernel, false));
    if crate::naming::native_arm_crag(vm, routing, env) {
        a.push(RunArg::Label {
            key: "kin.vm.platform".into(),
            value: "linux/arm64".into(),
        });
    }
    if is_codex_vm(vm) {
        a.push(RunArg::Label {
            key: "kin.vm.role".into(),
            value: crate::recreate::CODEX_SLOT_ROLE.into(),
        });
    }
    // dockerSlotUserArgs
    let user = slot_user(vm, &mode, env);
    let user_home = format!("/home/{user}");
    let claude_dir = format!("{user_home}/.claude");
    if user != crate::kind::DEFAULT_SLOT_USER {
        a.push(RunArg::Tmpfs {
            path: "/home".into(),
            opts: DOCKER_HOME_TMPFS_OPTS.into(),
        });
        a.push(vol(h.host_of(&home), &user_home, false));
        let etc = jspath::join(&[&fingerprint_dir(&h.project_root, &id), "runtime-etc"]);
        a.push(vol(
            h.host_of(&jspath::join(&[&etc, "passwd"])),
            "/etc/passwd",
            true,
        ));
        a.push(vol(
            h.host_of(&jspath::join(&[&etc, "group"])),
            "/etc/group",
            true,
        ));
    } else {
        a.push(vol(h.host_of(&home), "/home/kincli", false));
    }
    a.push(vol(h.host_of(&paths.run_dir), "/run/kin", false));
    a.extend(guest_bin_args(h, DOCKER_GUEST_BIN_DIR));
    // machineMounts
    if let Some(file) = guest_machine_id_file(&h.project_root, vm) {
        a.push(vol(h.host_of(&file), "/etc/machine-id", true));
        a.push(vol(h.host_of(&file), "/var/lib/dbus/machine-id", true));
    }
    if h.linux && !vm.get("node_id").is_some_and(JsValue::truthy) && is_crag_v2(vm, routing) {
        let dir = crag_subscription_public_dir(&h.project_root, env, &h.cwd);
        a.push(RunArg::BindMount {
            source: h.host_of(&dir),
            target: CRAG_HOST_MOUNT.into(),
            readonly: true,
        });
    }
    // computerDockerArgs
    let computer_dir = fingerprint_dir(&h.project_root, &id);
    let etc = jspath::join(&[&computer_dir, "system", "etc"]);
    a.push(RunArg::MacAddress(s.computer_mac.clone()));
    a.push(vol(h.host_of(&computer_dir), "/var/lib/kin-persona", true));
    a.push(vol(
        h.host_of(&jspath::join(&[&etc, "hostname"])),
        "/etc/hostname",
        true,
    ));
    a.push(vol(
        h.host_of(&jspath::join(&[&etc, "kin-computer"])),
        "/etc/kin-computer",
        true,
    ));
    a.push(vol(
        h.host_of(&jspath::join(&[&computer_dir, "system", "dmi", "id"])),
        "/etc/kin-dmi",
        true,
    ));
    a.push(vol(
        h.host_of(&jspath::join(&[&computer_dir, "system", "hardware"])),
        "/etc/kin-hardware",
        true,
    ));
    if s.regular_etc_targets {
        for name in ["os-release", "localtime", "timezone"] {
            if s.etc_regular_files.iter().any(|f| f == name) {
                a.push(vol(
                    h.host_of(&jspath::join(&[&etc, name])),
                    &format!("/etc/{name}"),
                    true,
                ));
            }
        }
    } else {
        if s.physical_persona.usr_lib_os_release {
            a.push(vol(
                h.host_of(&jspath::join(&[&etc, "os-release"])),
                "/usr/lib/os-release",
                true,
            ));
        }
        if s.physical_persona.etc_timezone {
            a.push(vol(
                h.host_of(&jspath::join(&[&etc, "timezone"])),
                "/etc/timezone",
                true,
            ));
        }
    }
    if s.physical_persona.sys_dmi_id && h.sys_dmi_id {
        a.push(vol(
            h.host_of(&jspath::join(&[&computer_dir, "system", "dmi", "id"])),
            SYS_DMI_ID,
            true,
        ));
    }
    if s.physical_persona.host_alias && !js_trim(&s.computer_hostname).is_empty() {
        a.push(RunArg::AddHost(format!(
            "{}:127.0.1.1",
            js_trim(&s.computer_hostname)
        )));
    }
    // cragCustomOsDockerMountArgs (custom OS — not used in production)
    if is_v4_custom_os_docker_slot(vm, routing, caps, env) {
        a.push(RunArg::Tmpfs {
            path: CUSTOM_OS_BRIDGE_TMPFS_DIR.into(),
            opts: CUSTOM_OS_BRIDGE_TMPFS_OPTS.into(),
        });
        if s.custom.store_dir {
            let store = shared_store_dir(h, env, vm);
            a.push(RunArg::BindMount {
                source: h.host_of(&store),
                target: CUSTOM_OS_STORE_GUEST_DIR.into(),
                readonly: true,
            });
        }
        if s.custom.managed_settings {
            let dir = jspath::join(&[
                &computer_dir,
                "system",
                "etc",
                "claude-code",
                "managed-settings.d",
            ]);
            a.push(RunArg::BindMount {
                source: h.host_of(&dir),
                target: CUSTOM_OS_MANAGED_SETTINGS_D.into(),
                readonly: true,
            });
        }
    }
    // The macOS projection: `/Users/<user>` (same host dir as the Linux home), read-only
    // `/System` and `/Library` from the computer (top-level mounts: the root is read-only).
    let macos = s.macos.as_ref().filter(|_| !is_codex_vm(vm));
    if let Some(m) = macos {
        a.push(RunArg::Tmpfs {
            path: "/Users".into(),
            opts: DOCKER_HOME_TMPFS_OPTS.into(),
        });
        a.push(vol(h.host_of(&home), &macos_user_home(vm, &user), false));
        if let Some(rel) = &m.system_rel {
            a.push(vol(
                h.host_of(&jspath::join(&[&computer_dir, rel])),
                "/System",
                true,
            ));
        }
        if m.library {
            a.push(vol(
                h.host_of(&jspath::join(&[&computer_dir, "system", "Library"])),
                "/Library",
                true,
            ));
        }
    }
    // dockerLxcfsMountArgs
    let lxcfs = js_trim(env.get_or_empty("KIN_DOCKER_LXCFS")).to_lowercase();
    if matches!(lxcfs.as_str(), "1" | "true" | "yes") && h.lxcfs_files {
        for f in LXCFS_PROC_FILES {
            a.push(vol(
                h.host_of(&format!("{LXCFS_PROC_DIR}/{f}")),
                &format!("/proc/{f}"),
                true,
            ));
        }
    } else {
        if s.physical_persona.proc_cpuinfo {
            a.push(vol(
                h.host_of(&jspath::join(&[&computer_dir, "system", "proc", "cpuinfo"])),
                "/proc/cpuinfo",
                true,
            ));
        }
        if s.physical_persona.proc_meminfo {
            a.push(vol(
                h.host_of(&jspath::join(&[&computer_dir, "system", "proc", "meminfo"])),
                "/proc/meminfo",
                true,
            ));
        }
    }
    a.push(RunArg::Env(format!("HOME={user_home}")));
    a.push(RunArg::Env(format!("USER={user}")));
    a.push(RunArg::Env(format!("LOGNAME={user}")));
    a.push(RunArg::Env(format!("CLAUDE_CONFIG_DIR={claude_dir}")));
    let locale = {
        let fp = vm.get("fingerprint");
        let mp = vm.get("machine_profile");
        let locale = [
            vm.get("locale"),
            fp.and_then(|f| f.get("locale")),
            mp.and_then(|p| p.get("locale")),
        ]
        .into_iter()
        .flatten()
        .find(|v| v.truthy())
        .map(JsValue::to_js_string)
        .filter(|s| !js_trim(s).is_empty())
        .unwrap_or_else(|| STANDARD_LOCALE.into());
        guest_safe_locale(&kernel, &locale)
    };
    let tz = {
        let fp = vm.get("fingerprint");
        let mp = vm.get("machine_profile");
        let from_vm = [
            vm.get("timezone"),
            fp.and_then(|f| f.get("timezone")),
            mp.and_then(|p| p.get("timezone")),
        ]
        .into_iter()
        .flatten()
        .find(|v| v.truthy())
        .map(JsValue::to_js_string)
        .filter(|s| !js_trim(s).is_empty());
        if !js_trim(i.zone).is_empty() {
            i.zone.to_owned()
        } else {
            from_vm.unwrap_or_else(|| "UTC".into())
        }
    };
    a.push(RunArg::Env(format!("TZ={tz}")));
    a.push(RunArg::Env(format!("LANG={locale}")));
    a.push(RunArg::Env(format!("LC_ALL={locale}")));
    a.push(RunArg::Env("TERM=xterm-256color".into()));
    a.push(RunArg::Env("SHELL=/bin/bash".into()));
    a.push(RunArg::Env(format!("KIN_VM_ID={id}")));
    a.push(RunArg::Env(format!("KIN_VM_NAME={}", display_name(&id))));
    a.push(RunArg::Env(format!("KIN_VM_OS={kernel}")));
    if macos.is_some() {
        a.push(RunArg::Env("CLAUDE_CODE_HOST_PLATFORM=darwin".into()));
        let terminal = vm
            .get("machine_profile")
            .and_then(|p| p.get("terminal"))
            .and_then(JsValue::as_str)
            .map(js_trim)
            .filter(|t| !t.is_empty() && *t != "unknown");
        if let Some(t) = terminal {
            a.push(RunArg::Env(format!("TERM_PROGRAM={t}")));
        }
        a.push(RunArg::Env(format!(
            "PATH={MACOS_PERSONA_BIN}:{SLOT_IMAGE_PATH}"
        )));
    }
    a.extend(
        native_profile_env(vm, routing, &opts, env)
            .into_iter()
            .map(RunArg::Env),
    );
    dns_args(env, &mut a);
    a.push(RunArg::Workdir(user_home));
    Ok(ContainerSpec {
        kind: SpecKind::DockerSlot,
        args: a,
        image: i.image.clone(),
        cmd: slot_container_command(vm, routing, s.wrap_kernel, env),
    })
}

/// SMBIOS type-1 identity of a runner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Smbios {
    pub manufacturer: String,
    pub product: String,
    pub version: String,
    pub family: String,
    pub serial: String,
    pub uuid: String,
}

/// `coerceRfc4122Uuid(value)`; `fallback` stands in for `crypto.randomUUID()`.
pub fn coerce_rfc4122_uuid(value: &str, fallback: &str) -> String {
    let s = js_trim(value);
    let b = s.as_bytes();
    let valid = s != "-"
        && b.len() == 36
        && b.iter().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    if valid {
        s.to_lowercase()
    } else {
        fallback.to_string()
    }
}

/// `splitSmbios(body)`: `,` separates, `,,` is a literal comma.
pub fn split_smbios(body: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut it = body.chars().peekable();
    while let Some(c) = it.next() {
        if c == ',' {
            if it.peek() == Some(&',') {
                it.next();
                cur.push(',');
            } else {
                parts.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    parts.push(cur);
    parts
}

/// `readFingerprintSmbios(kvmDir)` on the file contents.
pub fn read_fingerprint_smbios(text: &str, fallback_uuid: &str) -> Option<Smbios> {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .map(js_trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut uuid = "";
    let mut type1 = "";
    let mut i = 0;
    while i < lines.len() {
        if lines[i] == "-uuid" && lines.get(i + 1).is_some_and(|n| !n.starts_with('-')) {
            i += 1;
            uuid = lines[i];
        } else if lines[i] == "-smbios"
            && lines.get(i + 1).is_some_and(|n| n.starts_with("type=1,"))
        {
            i += 1;
            type1 = lines[i];
        }
        i += 1;
    }
    if type1.is_empty() && uuid.is_empty() {
        return None;
    }
    let mut fields: Vec<(String, String)> = Vec::new();
    for part in split_smbios(type1) {
        if let Some(eq) = part.find('=').filter(|e| *e > 0) {
            let (k, v) = (part[..eq].to_string(), part[eq + 1..].to_string());
            if let Some(slot) = fields.iter_mut().find(|(fk, _)| *fk == k) {
                slot.1 = v;
            } else {
                fields.push((k, v));
            }
        }
    }
    let field = |k: &str| {
        fields
            .iter()
            .find(|(fk, _)| fk == k)
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    };
    let pick = |k: &str| {
        let v = js_trim(field(k));
        if v.is_empty() {
            "-".to_string()
        } else {
            v.to_string()
        }
    };
    let raw_uuid = if field("uuid").is_empty() {
        uuid
    } else {
        field("uuid")
    };
    Some(Smbios {
        manufacturer: pick("manufacturer"),
        product: pick("product"),
        version: pick("version"),
        family: pick("family"),
        serial: pick("serial"),
        uuid: coerce_rfc4122_uuid(js_trim(raw_uuid), fallback_uuid),
    })
}

/// `macOk(value)`: lower-cased `xx:xx:xx:xx:xx:xx` or `""`.
pub fn mac_ok(v: Option<&JsValue>) -> String {
    let text = match v {
        None | Some(JsValue::Null) => return String::new(),
        Some(v) => js_trim(&v.to_js_string()).to_lowercase(),
    };
    let b = text.as_bytes();
    let ok = b.len() == 17
        && b.iter().enumerate().all(|(i, c)| {
            if i % 3 == 2 {
                *c == b':'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    if ok { text } else { String::new() }
}

/// `diskSerialOk(value)`: 1–64 printable ASCII, no comma, or `""`.
pub fn disk_serial_ok(v: Option<&JsValue>) -> String {
    let text = match v {
        None | Some(JsValue::Null) => return String::new(),
        Some(v) => js_trim(&v.to_js_string()).to_string(),
    };
    let ok = !text.is_empty()
        && text.len() <= 64
        && text.bytes().all(|b| (0x20..=0x7e).contains(&b))
        && !text.contains(',');
    if ok { text } else { String::new() }
}

fn truthy_str(v: Option<&JsValue>, fallback: &str) -> String {
    match v {
        Some(v) if v.truthy() => v.to_js_string(),
        _ => fallback.to_string(),
    }
}

/// `kvmMachineFields(vm, routing)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KvmMachineFields {
    pub vcpus: String,
    pub disk_gb: String,
    pub cpu_model: String,
    pub mac: String,
    pub smbios: Smbios,
    pub disk_serial: String,
}

pub fn kvm_machine_fields(vm: &JsValue, routing: &JsValue) -> KvmMachineFields {
    let m = vm
        .get("machine")
        .filter(|m| m.truthy() && matches!(m, JsValue::Object(_) | JsValue::Array(_)));
    let sm = m
        .and_then(|m| m.get("smbios"))
        .filter(|s| s.truthy() && matches!(s, JsValue::Object(_) | JsValue::Array(_)));
    let g = |k: &str| m.and_then(|m| m.get(k));
    let sg = |k: &str| sm.and_then(|s| s.get(k));
    let vcpus = match g("vcpus") {
        Some(JsValue::Number(n)) if n.is_finite() && n.fract() == 0.0 => js_number_to_string(*n),
        _ => "2".to_string(),
    };
    KvmMachineFields {
        vcpus,
        disk_gb: js_number_to_string(slot_disk_gb(vm, routing)),
        cpu_model: truthy_str(g("cpu_model"), "host"),
        mac: mac_ok(g("mac")),
        smbios: Smbios {
            manufacturer: truthy_str(sg("manufacturer"), "Dell Inc."),
            product: truthy_str(sg("product"), "OptiPlex 7090"),
            version: truthy_str(sg("version"), "1.0"),
            family: truthy_str(sg("family"), "OptiPlex"),
            serial: truthy_str(sg("serial"), ""),
            uuid: truthy_str(sg("uuid"), ""),
        },
        disk_serial: disk_serial_ok(g("disk_serial")),
    }
}

fn kvm_track(vm: &JsValue, env: &SlotEnv) -> &'static str {
    if trimmed(vm.get("node_id")).is_empty() {
        let runtime_track = vm.get("runtime").and_then(|r| r.get("kernel_track"));
        let raw = match runtime_track {
            None | Some(JsValue::Null) => match vm.get("kernel_track") {
                None | Some(JsValue::Null) => env.get_or_empty("KIN_KVM_KERNEL_TRACK").to_string(),
                Some(v) => v.to_js_string(),
            },
            Some(v) => v.to_js_string(),
        };
        if js_trim(&raw).to_lowercase() == "custom" {
            return "custom";
        }
    }
    "official"
}

fn kvm_runner_spec(i: &SpecInput) -> Result<ContainerSpec, SpecError> {
    let (vm, routing, env, h, s) = (i.vm, i.routing, i.env, i.host, i.slot);
    let id = str_or_empty(vm.get("id"));
    let kernel = str_or_empty(vm.get("kernel"));
    let paths = slot_paths(&h.project_root, &id, vm, env);
    let kvm_dir = jspath::join(&[&h.project_root, "vms", &id, "kvm"]);
    let (network, ip) = slot_network_args(vm)?;
    let memory = slot_memory(vm, routing);
    let mem_mb = memory_mib(&memory);
    let container_mem = format!("{}m", js_number_to_string(mem_mb + KVM_MEMORY_OVERHEAD_MIB));
    let fp = vm.get("fingerprint");
    let machine_id = {
        let a = fp.and_then(|f| f.get("guest_machine_id"));
        let v = if a.is_some_and(JsValue::truthy) {
            a
        } else {
            fp.and_then(|f| f.get("machine_id"))
        };
        trimmed(v)
    };
    let mode = ModeOpts::default();
    let custom = is_custom_kvm_mode(vm, &mode, env);
    let has_vhost = custom && s.accel == "kvm" && h.vhost_vsock_usable;
    let cid = if has_vhost {
        s.custom.vsock_cid.filter(|c| *c >= 1000)
    } else {
        None
    };
    let vsock_active = has_vhost && cid.is_some();

    // kvmEnvPairs
    let m = kvm_machine_fields(vm, routing);
    let smbios = s
        .smbios_args
        .as_deref()
        .and_then(|t| read_fingerprint_smbios(t, &s.fallback_uuid))
        .unwrap_or_else(|| m.smbios.clone());
    let uid = js_number_to_string(js_string_to_number(&socks_uid_for(vm, env)));
    let gid = js_number_to_string(match env.get("KIN_VM_GID") {
        Some(v) if !v.is_empty() => js_string_to_number(v),
        _ => 987.0,
    });
    let tz = {
        let mp = vm.get("machine_profile");
        [
            vm.get("timezone"),
            fp.and_then(|f| f.get("timezone")),
            mp.and_then(|p| p.get("timezone")),
        ]
        .into_iter()
        .flatten()
        .find(|v| v.truthy())
        .map(JsValue::to_js_string)
        .filter(|s| !js_trim(s).is_empty())
        .or_else(|| (!js_trim(i.zone).is_empty()).then(|| i.zone.to_owned()))
    };
    let lang = {
        let mp = vm.get("machine_profile");
        let locale = [
            vm.get("locale"),
            fp.and_then(|f| f.get("locale")),
            mp.and_then(|p| p.get("locale")),
        ]
        .into_iter()
        .flatten()
        .find(|v| v.truthy())
        .map(JsValue::to_js_string)
        .filter(|s| !js_trim(s).is_empty())
        .unwrap_or_else(|| STANDARD_LOCALE.into());
        guest_safe_locale(&kernel, &locale)
    };
    let mut envs = vec![
        format!("KIN_VM_ID={id}"),
        format!("KIN_VM_NAME={}", display_name(&id)),
        format!("KIN_VM_OS={kernel}"),
    ];
    if let Some(tz_val) = tz {
        envs.push(format!("TZ={tz_val}"));
    }
    envs.extend([
        format!("LANG={lang}"),
        format!("LC_ALL={lang}"),
        "TERM=xterm-256color".into(),
        "SHELL=/bin/bash".into(),
        format!("KIN_KVM_UID={uid}"),
        format!("KIN_KVM_GID={gid}"),
        format!("KIN_KVM_MEMORY_MB={}", js_number_to_string(mem_mb)),
        format!("KIN_KVM_VCPUS={}", m.vcpus),
        format!("KIN_KVM_DISK_GB={}", m.disk_gb),
        format!("KIN_KVM_CPU_MODEL={}", m.cpu_model),
        format!("KIN_KVM_MAC={}", m.mac),
        format!("KIN_KVM_SMBIOS_MANUFACTURER={}", smbios.manufacturer),
        format!("KIN_KVM_SMBIOS_PRODUCT={}", smbios.product),
        format!("KIN_KVM_SMBIOS_VERSION={}", smbios.version),
        format!("KIN_KVM_SMBIOS_FAMILY={}", smbios.family),
        format!("KIN_KVM_SMBIOS_SERIAL={}", smbios.serial),
        format!(
            "KIN_KVM_SMBIOS_UUID={}",
            coerce_rfc4122_uuid(&smbios.uuid, &s.fallback_uuid)
        ),
        format!("KIN_KVM_DISK_SERIAL={}", m.disk_serial),
        format!("KIN_KVM_HOSTNAME={}", s.computer_hostname),
        format!("KIN_KVM_MACHINE_ID={machine_id}"),
        format!("KIN_KVM_ACCEL={}", s.accel),
        format!("KIN_SLOT_USER={}", slot_user(vm, &mode, env)),
        "KIN_KVM_SMBIOS_ARGS_FILE=/slot/kvm/fingerprint/qemu-smbios.args".into(),
        "KIN_KVM_HW_PLAN_FILE=/slot/kvm/fingerprint/hardware.json".into(),
        "KIN_KVM_SHARES=home,run".to_string(),
    ]);
    if uses_kernel_cpu_limit(vm, routing) {
        envs.push("KIN_KVM_KERNEL_CPU_LIMIT=1".into());
    }
    envs.extend(native_profile_env(vm, routing, &CragOpts::none(), env));

    // custom-erofs (ported, not used in production)
    let mut custom_mounts = Vec::new();
    if custom {
        let (guest_uid, guest_gid) = slot_guest_uid_gid(vm, &mode, env);
        let track = kvm_track(vm, env);
        let (kernel_file, initrd_file) = if track == "custom" {
            ("vmlinuz-custom", "initrd.img-custom")
        } else {
            ("vmlinuz", "initrd.img")
        };
        envs.push("KIN_KVM_MODE=custom-erofs".into());
        envs.push(format!("KIN_SLOT_UID={guest_uid}"));
        envs.push(format!("KIN_SLOT_GID={guest_gid}"));
        envs.push(format!("KIN_KVM_KERNEL_TRACK={track}"));
        envs.push(format!("KIN_KVM_VSOCK_PORT={DEFAULT_KVM_VSOCK_PORT}"));
        envs.push(format!(
            "KIN_KVM_AGENT_VSOCK_PORT={DEFAULT_KVM_AGENT_VSOCK_PORT}"
        ));
        // `storeMode` defaults to 'auto' in buildKvmRunArgs, so KIN_KVM_STORE_MODE never applies here.
        envs.push(format!("KIN_KVM_STORE_MODE={DEFAULT_KVM_STORE_MODE}"));
        envs.push(format!("KIN_KVM_STORE_DIR={CUSTOM_OS_STORE_GUEST_DIR}"));
        envs.push("KIN_KVM_AGENT_SOCK=/slot/kvm/agent.sock".into());
        envs.push("KIN_KVM_KERNEL_SOCK=/slot/run/kernel.sock".into());
        if let (true, Some(c)) = (vsock_active, cid) {
            envs.push(format!("KIN_KVM_VSOCK_CID={c}"));
        }
        let blk = js_trim(env.get_or_empty("KIN_KVM_STORE_BLK_IMAGE")).to_string();
        if !blk.is_empty() {
            envs.push(format!("KIN_KVM_STORE_BLK_IMAGE={blk}"));
        }
        let token = js_trim(&s.custom.agent_token);
        if !token.is_empty() {
            envs.push(format!("KIN_AGENT_TOKEN={token}"));
        }
        if s.custom.store_dir {
            let store = shared_store_base(h, env);
            custom_mounts.push(vol(h.host_of(&store), CUSTOM_OS_STORE_GUEST_DIR, true));
        }
        let assets = crag_debian13_os_dir(h, env);
        let has = |f: &str| s.custom.os_assets.iter().any(|a| a == f);
        if has(CUSTOM_OS_EROFS_FILENAME) && has(kernel_file) {
            custom_mounts.push(vol(h.host_of(&assets), CUSTOM_OS_ASSETS_GUEST_DIR, true));
            envs.push(format!(
                "KIN_KVM_EROFS_IMAGE={CUSTOM_OS_ASSETS_GUEST_DIR}/{CUSTOM_OS_EROFS_FILENAME}"
            ));
            envs.push(format!(
                "KIN_KVM_KERNEL={CUSTOM_OS_ASSETS_GUEST_DIR}/{kernel_file}"
            ));
            if track == "custom" || has(initrd_file) {
                envs.push(format!(
                    "KIN_KVM_INITRD={CUSTOM_OS_ASSETS_GUEST_DIR}/{initrd_file}"
                ));
            }
        }
    }

    let limits = slot_creation_limits(vm, routing, &CragOpts::none(), env);
    let mut a = vec![
        RunArg::Detach,
        RunArg::Name(container_name(&id)),
        RunArg::Hostname(s.computer_hostname.clone()),
        RunArg::Network(network),
    ];
    if let Some(ip) = ip {
        a.push(RunArg::Ip(ip));
    }
    a.push(RunArg::Restart(slot_restart_policy(vm, routing).into()));
    a.push(RunArg::StopTimeout(KVM_STOP_TIMEOUT_SECS));
    a.push(RunArg::Memory(container_mem.clone()));
    a.push(RunArg::MemorySwap(container_mem));
    a.push(RunArg::PidsLimit(js_number_to_string(limits.pids)));
    a.push(RunArg::SecurityOpt(SecurityOpt::NoNewPrivileges));
    if vsock_active {
        a.push(RunArg::SecurityOpt(h.seccomp(SeccompProfile::KvmVsock)));
        if h.apparmor_enabled {
            a.push(RunArg::SecurityOpt(SecurityOpt::AppArmor(
                "unconfined".into(),
            )));
        }
    }
    a.push(RunArg::CapDrop("ALL".into()));
    a.extend(KVM_CAPS.iter().map(|c| RunArg::CapAdd((*c).into())));
    if s.accel == "kvm" {
        a.push(RunArg::Device("/dev/kvm".into()));
    }
    if vsock_active {
        a.push(RunArg::Device("/dev/vhost-vsock".into()));
        if h.vsock_device {
            a.push(RunArg::Device("/dev/vsock".into()));
        }
    }
    a.extend(label_args(&id, &kernel, true));
    a.push(vol(h.host_of(&paths.home_dir), "/slot/home", false));
    a.push(vol(h.host_of(&paths.run_dir), "/slot/run", false));
    a.push(vol(h.host_of(&kvm_dir), "/slot/kvm", false));
    a.extend(custom_mounts);
    a.extend(guest_bin_args(h, KVM_GUEST_BIN_DIR));
    a.extend(envs.into_iter().map(RunArg::Env));
    dns_args(env, &mut a);
    Ok(ContainerSpec {
        kind: SpecKind::KvmRunner,
        args: a,
        image: i.image.clone(),
        cmd: Vec::new(),
    })
}

/// Whether a KVM slot runs the custom-erofs mode (for callers outside this module).
pub fn is_custom_erofs(vm: &JsValue, env: &SlotEnv) -> bool {
    is_custom_kvm_mode(vm, &ModeOpts::default(), env)
}

/// `isCragDebian13Kernel` for callers outside this module.
pub fn crag_debian13(vm: &JsValue) -> bool {
    is_crag_debian13_kernel(&str_or_empty(vm.get("kernel")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> HostFacts {
        HostFacts {
            project_root: "/srv/vm2".into(),
            cwd: "/".into(),
            host_map: Vec::new(),
            running_as_root: true,
            gid: 0,
            seccomp_dir: "/srv/vm2/seccomp".into(),
            linux: true,
            apparmor_enabled: false,
            userns_restricted: false,
            vhost_vsock_usable: false,
            vsock_device: false,
            lxcfs_files: false,
            sys_dmi_id: false,
            kernel_bin: false,
            oauth_helper: false,
        }
    }

    fn docker_args(vm: &JsValue, macos: Option<MacosFacts>) -> Vec<RunArg> {
        let env = SlotEnv::empty();
        let h = host();
        let slot = SlotFacts {
            computer_mac: "02:aa:bb:cc:dd:ee".into(),
            computer_hostname: "mbp-a1".into(),
            macos,
            ..SlotFacts::default()
        };
        let routing = JsValue::Object(JsObject::new());
        build_spec(&SpecInput {
            vm,
            routing: &routing,
            env: &env,
            host: &h,
            slot: &slot,
            zone: "",
            image: start_image(vm, &env),
        })
        .unwrap()
        .args
    }

    fn slot_vm() -> JsValue {
        let profile = crate::machine_profile::derive_slot_machine_profile(
            &crate::machine_profile::ProfileInput {
                fallback_seed: "vm-07".into(),
                os_family: "darwin".into(),
                ..Default::default()
            },
        );
        JsValue::Object(
            JsObject::new()
                .with("id", "vm-07")
                .with("kernel", "debian-13")
                .with("target_computer_os", "macos")
                .with("fingerprint", JsObject::new().with("username", "alice"))
                .with("machine_profile", profile)
                .with(
                    "proxy",
                    JsObject::new().with("id", "px-local").with("kind", "local"),
                ),
        )
    }

    fn envs(args: &[RunArg]) -> Vec<String> {
        args.iter()
            .filter_map(|a| match a {
                RunArg::Env(e) => Some(e.clone()),
                _ => None,
            })
            .collect()
    }

    fn mount<'a>(args: &'a [RunArg], target: &str) -> Option<(&'a str, bool)> {
        args.iter().find_map(|a| match a {
            RunArg::Volume {
                source,
                target: t,
                readonly,
            } if t == target => Some((source.as_str(), *readonly)),
            _ => None,
        })
    }

    #[test]
    fn guest_bin_mount_requires_a_staged_helper() {
        for dir in [DOCKER_GUEST_BIN_DIR, KVM_GUEST_BIN_DIR] {
            let mut h = host();
            assert!(guest_bin_args(&h, dir).is_empty());
            for (kernel, oauth) in [(true, false), (false, true)] {
                h.kernel_bin = kernel;
                h.oauth_helper = oauth;
                let args = guest_bin_args(&h, dir);
                assert_eq!(
                    mount(&args, dir),
                    Some(("/srv/vm2/data/run/slot-guest-bin", true))
                );
            }
        }
    }

    /// `LANG` / `LC_ALL` carry a locale the guest image compiles (the stock images only
    /// ship `C.UTF-8`), so `/bin/bash` never prints `setlocale` warnings; `vm.locale` is
    /// left as the slot's language tag.
    #[test]
    fn docker_and_kvm_locale_env_is_guest_safe() {
        for (kernel, locale, want) in [
            ("debian-12", "en_US.UTF-8", "C.UTF-8"),
            ("ubuntu-24.04", "en_US.UTF-8", "C.UTF-8"),
            ("fedora-41", "zh_CN.UTF-8", "C.UTF-8"),
            ("debian-13", "en_US.UTF-8", "en_US.UTF-8"),
            ("debian-13", "ja_JP.UTF-8", "C.UTF-8"),
        ] {
            let mut vm = slot_vm();
            if let JsValue::Object(o) = &mut vm {
                o.set("kernel", kernel);
                o.set("locale", locale);
            }
            let e = envs(&docker_args(&vm, None));
            assert!(
                e.contains(&format!("LANG={want}")),
                "{kernel} {locale}: {e:?}"
            );
            assert!(
                e.contains(&format!("LC_ALL={want}")),
                "{kernel} {locale}: {e:?}"
            );
            assert_eq!(vm.get("locale"), Some(&JsValue::from(locale)));

            if let JsValue::Object(o) = &mut vm {
                o.set("runtime", JsObject::new().with("type", "kvm"));
            }
            let env = SlotEnv::empty();
            let h = host();
            let slot = SlotFacts {
                computer_mac: "02:aa:bb:cc:dd:ee".into(),
                computer_hostname: "mbp-a1".into(),
                ..SlotFacts::default()
            };
            let routing = JsValue::Object(JsObject::new());
            let kvm = build_spec(&SpecInput {
                vm: &vm,
                routing: &routing,
                env: &env,
                host: &h,
                slot: &slot,
                zone: "",
                image: start_image(&vm, &env),
            })
            .unwrap();
            let e = envs(&kvm.args);
            assert!(e.contains(&format!("LANG={want}")), "kvm {kernel}: {e:?}");
            assert!(e.contains(&format!("LC_ALL={want}")), "kvm {kernel}: {e:?}");
        }
    }

    /// A macOS Docker slot shows `/Users/<user>` (the same host dir as `/home/<user>`),
    /// read-only `/System` and `/Library`, a darwin host platform and the persona tools
    /// first on `PATH`; a Linux slot gets none of it.
    #[test]
    fn docker_macos_slot_projects_the_apple_persona() {
        let vm = slot_vm();
        let args = docker_args(
            &vm,
            Some(MacosFacts {
                system_rel: Some("system/System".into()),
                library: true,
            }),
        );
        assert!(args.contains(&RunArg::ReadOnly));
        assert!(args.contains(&RunArg::Tmpfs {
            path: "/Users".into(),
            opts: DOCKER_HOME_TMPFS_OPTS.into(),
        }));
        let user = vm
            .get("machine_profile")
            .and_then(|p| p.get("username"))
            .and_then(JsValue::as_str)
            .unwrap()
            .to_string();
        let home = mount(&args, "/home/alice").expect("linux home");
        let users = mount(&args, &format!("/Users/{user}")).expect("/Users home");
        assert_eq!(users, (home.0, false));
        assert_eq!(
            mount(&args, "/System"),
            Some(("/srv/vm2/vms/vm-07/kvm/fingerprint/system/System", true))
        );
        assert_eq!(
            mount(&args, "/Library"),
            Some(("/srv/vm2/vms/vm-07/kvm/fingerprint/system/Library", true))
        );
        let e = envs(&args);
        assert!(e.contains(&"CLAUDE_CODE_HOST_PLATFORM=darwin".to_string()));
        assert!(e.iter().any(|v| v.starts_with("TERM_PROGRAM=")));
        assert!(e.contains(&format!("PATH={MACOS_PERSONA_BIN}:{SLOT_IMAGE_PATH}")));
        assert!(
            SLOT_IMAGE_PATH
                .ends_with(":/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        );

        // Older computer layout: `/System` from the persona tree, no `/Library`.
        let old = docker_args(
            &vm,
            Some(MacosFacts {
                system_rel: Some("persona/System".into()),
                library: false,
            }),
        );
        assert_eq!(
            mount(&old, "/System"),
            Some(("/srv/vm2/vms/vm-07/kvm/fingerprint/persona/System", true))
        );
        assert!(mount(&old, "/Library").is_none());

        let linux = docker_args(&vm, None);
        assert!(mount(&linux, "/System").is_none());
        assert!(
            !linux
                .iter()
                .any(|a| matches!(a, RunArg::Tmpfs { path, .. } if path == "/Users"))
        );
        assert!(
            !envs(&linux)
                .iter()
                .any(|e| e.starts_with("PATH=") || e.starts_with("CLAUDE_CODE_HOST_PLATFORM="))
        );
    }

    #[test]
    fn physical_persona_proc_and_ro_mounts() {
        let tmp = std::env::temp_dir().join(format!("vm2-persona-{}", std::process::id()));
        let hw = tmp.join("system/hardware");
        let etc = tmp.join("system/etc");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&hw).unwrap();
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::write(
            hw.join("cpu_brand"),
            "AMD Ryzen 5 5600G with Radeon Graphics",
        )
        .unwrap();
        std::fs::write(hw.join("cpu_family"), "25").unwrap();
        std::fs::write(hw.join("cpu_model"), "80").unwrap();
        std::fs::write(hw.join("cpu_stepping"), "0").unwrap();
        std::fs::write(hw.join("logical_cpus"), "12").unwrap();
        std::fs::write(hw.join("physical_cores"), "6").unwrap();
        std::fs::write(hw.join("ram_bytes"), "34359738368").unwrap();
        std::fs::write(etc.join("machine-id"), "149b5019514b4fc7eb9ccfa604361d85").unwrap();

        let (cpu_ok, mem_ok) = ensure_persona_proc_files(&tmp);
        assert!(cpu_ok && mem_ok);
        let cpuinfo = std::fs::read_to_string(tmp.join("system/proc/cpuinfo")).unwrap();
        assert_eq!(cpuinfo.matches("processor	:").count(), 12);
        assert!(cpuinfo.contains("AMD Ryzen 5 5600G with Radeon Graphics"));
        assert!(!cpuinfo.contains("hypervisor"));
        let meminfo = std::fs::read_to_string(tmp.join("system/proc/meminfo")).unwrap();
        assert!(meminfo.contains("33554432 kB"));
        let _ = std::fs::remove_dir_all(&tmp);

        let vm = JsValue::Object(
            JsObject::new()
                .with("id", "gpt-slot-10")
                .with("platform", "openai")
                .with("family", "codex")
                .with("runtime_type", "docker")
                .with("kernel", "debian-12")
                .with(
                    "proxy",
                    JsObject::new().with("id", "px-1").with("kind", "local"),
                ),
        );
        let env = SlotEnv::empty();
        let mut host = HostFacts {
            project_root: "/srv/vm2".into(),
            cwd: "/srv/vm2".into(),
            linux: true,
            sys_dmi_id: true,
            ..host()
        };
        let slot = SlotFacts {
            computer_mac: "70:85:c2:47:51:1b".into(),
            computer_hostname: "deskmini-x300-series-149b50".into(),
            physical_persona: PhysicalPersonaFacts {
                sys_dmi_id: true,
                usr_lib_os_release: true,
                etc_timezone: true,
                proc_cpuinfo: true,
                proc_meminfo: true,
                host_alias: true,
            },
            ..SlotFacts::default()
        };
        let routing = JsValue::Object(JsObject::new());
        let build = |host: &HostFacts| {
            build_spec(&SpecInput {
                vm: &vm,
                routing: &routing,
                env: &env,
                host,
                slot: &slot,
                zone: "America/Denver",
                image: ImageChoice {
                    image: "ghcr.io/dofastted/kin-os-debian:12".into(),
                    source: ImageSource::Catalog,
                },
            })
            .unwrap()
        };
        let spec = build(&host);
        for target in [
            SYS_DMI_ID,
            "/usr/lib/os-release",
            "/etc/timezone",
            "/proc/cpuinfo",
            "/proc/meminfo",
        ] {
            assert!(
                spec.args.iter().any(|a| matches!(
                    a,
                    RunArg::Volume { target: t, readonly: true, .. } if t == target
                )),
                "missing ro bind for {target}"
            );
        }
        assert!(spec.args.iter().any(|a| matches!(
            a,
            RunArg::AddHost(h) if h == "deskmini-x300-series-149b50:127.0.1.1"
        )));
        // The image's own UTC data must survive: `TZ=UTC` and `ZoneInfo("UTC")` read it.
        assert!(!spec.args.iter().any(|a| matches!(
            a,
            RunArg::Volume { target, .. } if target.starts_with("/usr/share/zoneinfo")
        )));
        // A host kernel without DMI (WSL2, some ARM) loses only the sysfs bind.
        host.sys_dmi_id = false;
        let without_dmi = build(&host);
        let expected: Vec<_> = spec
            .args
            .iter()
            .filter(|a| !matches!(a, RunArg::Volume { target, .. } if target == SYS_DMI_ID))
            .collect();
        assert_eq!(without_dmi.args.iter().collect::<Vec<_>>(), expected);
    }
}
