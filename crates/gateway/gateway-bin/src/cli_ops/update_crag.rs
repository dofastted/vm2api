//! `kin-gateway update-crag`: the CRAG kernel and native Claude Code across slots, the port of
//! `legacy/scripts/update-crag.mjs` (run inside the control-plane container).
//!
//! The running control plane installs into slots; this command picks the package, asks for the
//! install and then checks each slot itself.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use vm2_crag::kernel_catalog::{CRAG_PINNED_RELEASES, is_crag_payload_tag};
use vm2_crag::package::{DigestCache, FsPackageTrust, PackageEnv, VerifyOpts, verify_crag_v2_tree};
use vm2_crag::shared_store::{
    StoreSyncOptions, resolve_shared_store_crag_current_dir, shared_store_crag_would_change,
    sync_shared_store_crag,
};
use vm2_kernelops::health::{HealthOpts, KernelExec, rust_kernel_health};
use vm2_panel::handlers::release::{compare_semver, normalize_version};
use vm2_slot::docker_engine::{DOCKER_SOCKET_PATH, Engine};
use vm2_slot::engine::is_crag_v2;
use vm2_slot::env::SlotEnv;
use vm2_slot::fleet::crag_update_status_supported;
use vm2_slot::jscompat_local::json::{self as jsjson, JsValue};
use vm2_slot::kind::is_kvm_runtime;
use vm2_slot::slot_exec::{SlotExecOpts, SlotRun, run_in_slot};
use vm2_slot::vm_file::list_vm_record_files;

use super::panel_client::{ApiError, Gateway, millis, with_dotenv};

const USAGE: &str = "\
Usage: kin-gateway update-crag [root] [tag] [--latest]

Installs the pinned CRAG release (or [tag]) into every CRAG slot through the running control
plane, and refreshes the dormant package copies and the host shared store.
Run it inside the control-plane container.
";

/// Read besides the slot keys.
const ENV_KEYS: [&str; 14] = [
    "HOST",
    "PORT",
    "VM2API_API_KEY",
    "KIN_API_KEY",
    "KIN_AUTO_SYNC_BASE",
    "KIN_PROJECT_ROOT",
    "KIN_ROUTING_FILE",
    "KIN_UPDATE_CRAG_TIMEOUT_MS",
    "KIN_UPDATE_CRAG_POLL_MS",
    "KIN_UPDATE_CRAG_CORE_WAIT_MS",
    "VM2D_DOCKER_SOCKET",
    "GITHUB_TOKEN",
    "VM2API_GITHUB_TOKEN",
    "KIN_CRAG_V2_ROOT",
];

const CORE_HASH_COMMAND: &str = "for p in /proc/[0-9]*/exe; do case \"$(readlink \"$p\" 2>/dev/null)\" in *memfd:crag-v2-core*) sha256sum \"$p\" || exit 1;; esac; done";
const CORE_WAIT: Duration = Duration::from_secs(30);
const CORE_POLL: Duration = Duration::from_secs(3);

pub fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return 0;
    }
    let env = process_env();
    let cli = parse(args, &env);
    let env = with_dotenv(env, &cli.root.to_string_lossy());
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("CRAG update failed: {e}");
            return 1;
        }
    };
    match runtime.block_on(async {
        let slots = DockerSlots::new(&cli.root, &env);
        update(&cli, &env, &slots, &slots).await
    }) {
        Ok(report) => {
            println!("{report}");
            0
        }
        Err(e) => {
            eprintln!("CRAG update failed: {e}; check slot state before submitting another update");
            1
        }
    }
}

fn process_env() -> SlotEnv {
    ENV_KEYS
        .into_iter()
        .fold(SlotEnv::from_process(), |env, key| {
            match std::env::var(key) {
                Ok(value) => env.with(key, &value),
                Err(_) => env,
            }
        })
}

#[derive(Debug, PartialEq)]
struct Cli {
    root: PathBuf,
    /// Empty: the pinned release, without rolling newer slots back.
    tag: String,
    latest: bool,
}

/// `parseUpdateCragArgs`: `--latest` anywhere, then `[root] [tag]`; an empty word is absent.
fn parse(args: &[String], env: &SlotEnv) -> Cli {
    let positional: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| *a != "--latest")
        .collect();
    let pick = |i: usize| positional.get(i).copied().unwrap_or("");
    let root = [pick(0).to_owned(), env.trimmed("KIN_PROJECT_ROOT")]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| "/opt/vm2api".to_owned());
    Cli {
        root: std::path::absolute(&root).unwrap_or_else(|_| root.into()),
        tag: pick(1).to_owned(),
        latest: args.iter().any(|a| a == "--latest"),
    }
}

/// What the command looks at inside a running local slot.
#[async_trait::async_trait]
trait Slots: Sync {
    /// SHA-256 of every running `crag-v2-core`; empty when none has spawned yet.
    async fn core_hashes(&self, vm: &Value) -> Result<Vec<String>, String>;
    async fn health(&self, vm: &Value) -> Value;
}

/// The release download for an architecture the panel's pull does not cover.
#[async_trait::async_trait]
trait ArchPull: Sync {
    async fn pull(&self, arch: &str, tag: &str, latest: bool) -> Value;
}

struct DockerSlots {
    root: PathBuf,
    socket: PathBuf,
    token: Option<String>,
}

impl DockerSlots {
    fn new(root: &Path, env: &SlotEnv) -> Self {
        let socket = env.trimmed("VM2D_DOCKER_SOCKET");
        let token = [
            env.trimmed("GITHUB_TOKEN"),
            env.trimmed("VM2API_GITHUB_TOKEN"),
        ]
        .into_iter()
        .find(|s| !s.is_empty());
        Self {
            root: root.to_path_buf(),
            socket: if socket.is_empty() {
                DOCKER_SOCKET_PATH.into()
            } else {
                socket.into()
            },
            token,
        }
    }
}

#[async_trait::async_trait]
impl Slots for DockerSlots {
    async fn core_hashes(&self, vm: &Value) -> Result<Vec<String>, String> {
        let record = jsjson::parse(&vm.to_string()).map_err(|_| "vm_record_invalid".to_owned())?;
        let engine = Engine::unix(&self.socket, "127.0.0.1");
        // Guest root can inspect memfds across guest users. A capability-dropped Docker root
        // cannot inspect kincli's processes, so that container keeps its default user.
        let user = is_kvm_runtime(&record).then(|| "0".to_owned());
        let run = SlotRun {
            argv: ["sh", "-c", CORE_HASH_COMMAND].map(str::to_owned).to_vec(),
            opts: SlotExecOpts {
                user,
                ..SlotExecOpts::default()
            },
            stdin: None,
            timeout: Duration::from_secs(10),
            max_output: 64 * 1024,
        };
        let out = run_in_slot(&engine, &record, &run)
            .await
            .map_err(|e| e.message)?;
        if out.exit_code != 0 {
            return Err(format!("core probe exited {}", out.exit_code));
        }
        core_hash_lines(&out.stdout_text())
    }

    async fn health(&self, vm: &Value) -> Value {
        let opts = HealthOpts {
            require_internal_token: true,
            ..HealthOpts::default()
        };
        rust_kernel_health(&KernelExec::new(&self.root, vm), opts, millis_now()).await
    }
}

#[async_trait::async_trait]
impl ArchPull for DockerSlots {
    async fn pull(&self, arch: &str, tag: &str, latest: bool) -> Value {
        use vm2_kernelops::install::InstallRegistry;
        use vm2_kernelops::release::{PullEnv, ReleaseSource};
        let mut package = PackageEnv::from_process(self.root.clone());
        package.host_arch = arch.to_owned();
        package.docker_default_platform = format!("linux/{arch}");
        let pull = PullEnv {
            project_root: self.root.clone(),
            crag_v2_root: package.crag_v2_root.clone(),
            package: FsPackageTrust::new(package),
            wrap_cli_root: String::new(),
            kernel_bin: String::new(),
            registry: Arc::new(InstallRegistry::default()),
            now_ms: || millis_now() as i64,
            uuid: Arc::new(vm2_slot::lifecycle::power::uuid_v4),
        };
        let source =
            ReleaseSource::github(Arc::new(vm2_crag::fetch::NodeFetch), self.token.clone());
        pull.pull(&source, "crag", tag, latest).await
    }
}

fn millis_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or_default()
}

fn core_hash_lines(text: &str) -> Result<Vec<String>, String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|line| {
            let mut words = line.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some(sha), Some(exe), None)
                    if is_sha256(sha) && exe.starts_with("/proc/") && exe.ends_with("/exe") =>
                {
                    Ok(sha.to_owned())
                }
                _ => Err("crag_process_hash_invalid".to_owned()),
            }
        })
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    /// A CRAG slot: its package, kernel and store follow the release.
    Sync,
    /// Another slot still holding a package copy: only the copy follows.
    Cache,
    /// The installer would preserve this slot without installing the pinned package.
    Defer,
    Skip,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::Cache => "cache",
            Self::Defer | Self::Skip => "skip",
        }
    }

    fn needs_package(self) -> bool {
        matches!(self, Self::Sync | Self::Cache)
    }
}

struct Entry {
    id: String,
    vm: Value,
    action: Action,
    installed: PathBuf,
    newer: bool,
}

impl Entry {
    fn node_id(&self) -> Option<&str> {
        self.vm
            .get("node_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    fn status(&self) -> &str {
        self.vm.get("status").and_then(Value::as_str).unwrap_or("")
    }
}

fn js(vm: &Value) -> JsValue {
    jsjson::parse(&vm.to_string()).unwrap_or(JsValue::Null)
}

/// `.update-lock`, removed on every way out.
struct Lock(PathBuf);

impl Lock {
    fn take(root: &Path) -> Result<Self, String> {
        let base = root.join("share/crag/kernels/v2");
        fs::create_dir_all(&base).map_err(|e| e.to_string())?;
        let lock = base.join(".update-lock");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&lock)
            .map_err(|e| format!("cannot take {} ({e})", lock.display()))?;
        Ok(Self(lock))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

struct Package {
    src: PathBuf,
    manifest: Vec<u8>,
    core: String,
    version: String,
}

struct Ctx {
    root: PathBuf,
    env: PackageEnv,
    digests: DigestCache,
    target_arch: String,
}

impl Ctx {
    fn verify_opts(&self, arch: &str, vm: Option<&Value>) -> VerifyOpts {
        let store = self.env.store_for_arch(arch);
        let custom = match vm {
            Some(vm) => self.env.is_custom_os_slot(Some(vm)),
            None => !store.is_empty() && Path::new(&store).exists(),
        };
        let mut opts = VerifyOpts::new(arch);
        if custom && !store.is_empty() {
            opts.allow_unbundled_store = true;
            opts.shared_claude_store_root = store;
        }
        opts
    }

    fn package(&self, arch: &str) -> Result<Package, String> {
        let src = self
            .env
            .package_root(arch)?
            .ok_or("crag_v2_package_missing")?;
        let verified = verify_crag_v2_tree(&src, &self.verify_opts(arch, None), &self.digests)
            .map_err(|e| e.code)?;
        let manifest = fs::read(src.join("manifest.json")).map_err(|e| e.to_string())?;
        let version = verified.manifest["software_version"]
            .as_str()
            .unwrap_or_default();
        Ok(Package {
            core: verified.manifest["payload"]["plaintext_sha256"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            version: normalize_version(version),
            src,
            manifest,
        })
    }

    /// `matchLocalPinnedCrag`: the package the image shipped or an earlier pull left, when it
    /// is byte for byte the release the payload manifest pins.
    fn local_pinned(&self, arch: &str, tag: &str) -> Option<Value> {
        let doc: Value =
            serde_json::from_slice(&fs::read(self.root.join("deploy/payload.json")).ok()?).ok()?;
        let pinned = doc["crag_release"].as_str()?.trim();
        if pinned.is_empty() {
            return None;
        }
        let pinned_version = if is_crag_payload_tag(pinned) {
            pinned.split_once("-crag-").map_or("", |(_, v)| v)
        } else {
            ""
        };
        if !tag.is_empty()
            && tag != pinned
            && (pinned_version.is_empty() || tag.strip_prefix('v').unwrap_or(tag) != pinned_version)
        {
            return None;
        }
        let path = format!("share/crag/kernels/v2/{arch}/manifest.json");
        let listed = doc["files"]
            .as_array()
            .and_then(|files| files.iter().find(|f| f["path"] == path.as_str()))
            .and_then(|f| f["sha256"].as_str());
        let expected = listed.or_else(|| {
            (arch == "amd64")
                .then(|| CRAG_PINNED_RELEASES.iter().find(|r| r.tag == pinned))
                .flatten()
                .map(|r| r.manifest_sha256)
        })?;
        let src = self.env.package_root(arch).ok().flatten()?;
        let verified =
            verify_crag_v2_tree(&src, &self.verify_opts(arch, None), &self.digests).ok()?;
        let actual = sha256_hex(&fs::read(src.join("manifest.json")).ok()?);
        if actual != expected {
            return None;
        }
        let auth = &doc["crag_authorization"];
        for (pin, got) in [
            (
                &auth["issuer_public_key_id"],
                &verified.manifest["authorization"]["public_key_id"],
            ),
            (
                &auth["payload_key_id"],
                &verified.manifest["payload"]["key_id"],
            ),
        ] {
            if pin.as_str().is_some_and(|p| !p.is_empty()) && pin != got {
                return None;
            }
        }
        let version = normalize_version(
            verified.manifest["software_version"]
                .as_str()
                .unwrap_or_default(),
        );
        let version = if version.is_empty() {
            pinned_version.to_owned()
        } else {
            version
        };
        let mut release = json!({ "payload_tag": pinned, "source": "local_cache" });
        if version.is_empty() {
            release["tag"] = json!(pinned);
        } else {
            release["tag"] = json!(format!("v{version}"));
            release["version"] = json!(version);
        }
        Some(release)
    }

    fn inventory(&self, routing: &JsValue) -> Result<Vec<Entry>, String> {
        let dir = self.root.join("vms");
        let mut records = Vec::new();
        for name in list_vm_record_files(&dir.to_string_lossy()) {
            let text = fs::read_to_string(dir.join(&name)).map_err(|e| e.to_string())?;
            let vm: Value = serde_json::from_str(&text).map_err(|_| "vm_record_invalid")?;
            let id = vm["id"].as_str().unwrap_or_default().to_owned();
            if format!("{id}.json") != name {
                return Err("vm_record_invalid".into());
            }
            let action = if !is_crag_v2(&js(&vm), routing) {
                Action::Skip
            } else if crag_update_status_supported(vm["status"].as_str()) {
                Action::Sync
            } else {
                Action::Defer
            };
            records.push((id, vm, action));
        }
        let active: BTreeSet<String> = records
            .iter()
            .filter(|(_, _, action)| *action == Action::Sync)
            .map(|(_, vm, _)| self.env.slot_arch(vm))
            .chain([self.target_arch.clone()])
            .filter(|arch| !arch.is_empty() && arch != "darwin")
            .collect();
        Ok(records
            .into_iter()
            .map(|(id, vm, mut action)| {
                let installed = self
                    .root
                    .join("vms")
                    .join(&id)
                    .join("cli-home/.kin/crag-v2");
                if action == Action::Skip
                    && !vm2_slot::kind::is_codex_vm(&js(&vm))
                    && !vm_is_remote(&vm)
                    && active.contains(&self.env.slot_arch(&vm))
                    && installed.exists()
                {
                    action = Action::Cache;
                }
                Entry {
                    id,
                    vm,
                    action,
                    installed,
                    newer: false,
                }
            })
            .collect())
    }

    fn uses_shared_store(&self, vm: &Value) -> bool {
        if vm_is_remote(vm) || !self.env.is_custom_os_slot(Some(vm)) {
            return false;
        }
        let kernel = vm["kernel"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        kernel == "crag-debian13"
            || kernel == "debian-13"
            || Path::new(&self.env.store_for_arch(&self.env.slot_arch(vm))).exists()
    }

    fn matching_tree(&self, dir: &Path, vm: &Value, package: &Package) -> bool {
        let arch = self.env.slot_arch(vm);
        let mut opts = self.verify_opts(&arch, Some(vm));
        opts.allow_previous_claude = true;
        verify_crag_v2_tree(dir, &opts, &self.digests).is_ok()
            && fs::read(dir.join("manifest.json")).is_ok_and(|m| m == package.manifest)
    }

    fn matching_store(&self, vm: &Value, package: &Package) -> bool {
        if !self.uses_shared_store(vm) {
            return true;
        }
        let arch = self.env.slot_arch(vm);
        !shared_store_crag_would_change(
            &package.src,
            Path::new(&self.env.store_for_arch(&arch)),
            &self.verify_opts(&arch, Some(vm)),
            &self.digests,
        )
    }

    /// Only the package directory of a slot that does not run CRAG; its owner stays the slot's.
    fn refresh_copy(&self, entry: &Entry, package: &Package) -> Result<(), String> {
        let arch = self.env.slot_arch(&entry.vm);
        let parent = entry.installed.parent().ok_or("crag_cache_path_invalid")?;
        let owner = fs::symlink_metadata(parent).map_err(|e| e.to_string())?;
        if !owner.is_dir()
            || fs::symlink_metadata(&entry.installed).is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err("crag_cache_path_invalid".into());
        }
        vm2_hostports::rollback::stage_crag_v2_tree(
            &package.src,
            &entry.installed,
            &self.verify_opts(&arch, Some(&entry.vm)),
            &self.digests,
        )?;
        vm2_hostports::materialize::chown_tree(
            &entry.installed,
            Some(owner.uid()),
            Some(owner.gid()),
        );
        // `chown_tree` is best effort; a copy the slot cannot own must not pass silently.
        let copied =
            fs::metadata(entry.installed.join("manifest.json")).map_err(|e| e.to_string())?;
        if (copied.uid(), copied.gid()) != (owner.uid(), owner.gid()) {
            return Err(format!("crag_cache_owner_failed:{}", entry.id));
        }
        Ok(())
    }
}

fn vm_is_remote(vm: &Value) -> bool {
    vm["node_id"].as_str().is_some_and(|s| !s.is_empty())
}

fn routing(root: &Path, env: &SlotEnv) -> Result<JsValue, String> {
    let file = match env.trimmed("KIN_ROUTING_FILE") {
        f if f.is_empty() => crate::config::resolve_project_config_file(root, "routing.json"),
        f => f.into(),
    };
    let text =
        fs::read_to_string(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    jsjson::parse(&text).map_err(|_| format!("{} is not JSON", file.display()))
}

async fn update(
    cli: &Cli,
    env: &SlotEnv,
    slots: &dyn Slots,
    arch_pull: &dyn ArchPull,
) -> Result<Value, String> {
    let gateway = Gateway::new(env)?;
    if gateway.key.is_empty() {
        return Err("panel_api_key_missing: provide VM2API_API_KEY or KIN_API_KEY".into());
    }
    let _lock = Lock::take(&cli.root)?;
    let mut package_env = PackageEnv::from_process(cli.root.clone());
    for (key, field) in [
        (
            "DOCKER_DEFAULT_PLATFORM",
            &mut package_env.docker_default_platform,
        ),
        ("KIN_CRAG_V2_ROOT", &mut package_env.crag_v2_root),
        ("KIN_OS_RUNTIME_MODE", &mut package_env.os_runtime_mode),
        ("KIN_SHARED_STORE_DIR", &mut package_env.shared_store_dir),
    ] {
        let value = env.get_or_empty(key);
        if !value.is_empty() {
            *field = value.to_owned();
        }
    }
    let ctx = Ctx {
        root: cli.root.clone(),
        target_arch: package_env.target_arch(),
        env: package_env,
        digests: DigestCache::default(),
    };
    let routing = routing(&cli.root, env)?;
    let mut inventory = ctx.inventory(&routing)?;

    // Main package: the pinned one already on disk, else the panel downloads it.
    let local = (!cli.latest)
        .then(|| ctx.local_pinned(&ctx.target_arch, &cli.tag))
        .flatten();
    let cached = local.is_some();
    let release = match local {
        Some(release) => release,
        None => pull_through_panel(&gateway, env, &cli.tag, cli.latest).await?,
    };
    let text = |k: &str| {
        release[k]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let pinned_tag = text("payload_tag")
        .or_else(|| text("tag"))
        .unwrap_or_else(|| cli.tag.clone());
    let extra: BTreeSet<String> = inventory
        .iter()
        .filter(|e| e.action == Action::Sync)
        .map(|e| ctx.env.slot_arch(&e.vm))
        .filter(|arch| !arch.is_empty() && arch != "darwin" && *arch != ctx.target_arch)
        .collect();
    for arch in &extra {
        let latest = pinned_tag.is_empty() && cli.latest;
        if !latest && ctx.local_pinned(arch, &pinned_tag).is_some() {
            continue;
        }
        let pulled = arch_pull.pull(arch, &pinned_tag, latest).await;
        if pulled["ok"] != true {
            return Err(pulled["code"]
                .as_str()
                .unwrap_or("crag_pull_failed")
                .to_owned());
        }
    }

    let mut packages = BTreeMap::new();
    let arches: BTreeSet<String> = inventory
        .iter()
        .filter(|e| e.action.needs_package())
        .map(|e| ctx.env.slot_arch(&e.vm))
        .chain([ctx.target_arch.clone()])
        .collect();
    for arch in arches {
        packages.insert(arch.clone(), ctx.package(&arch)?);
    }
    let package_of = |vm: &Value| {
        packages
            .get(&ctx.env.slot_arch(vm))
            .ok_or_else(|| "crag_v2_arch_mismatch".to_owned())
    };
    let primary = &packages[&ctx.target_arch];

    // A panel upgrade may have advanced individual slots beyond the app pin. Only an explicit
    // version request authorizes rolling those slots back.
    if cli.tag.is_empty() {
        for entry in &mut inventory {
            if !entry.action.needs_package() {
                continue;
            }
            let current = if vm_is_remote(&entry.vm) {
                let receipt = &entry.vm["kernel_installation"];
                if receipt["kernel"] == "crag" {
                    receipt["version"].as_str().unwrap_or_default().to_owned()
                } else {
                    String::new()
                }
            } else {
                let mut opts = ctx.verify_opts(&ctx.env.slot_arch(&entry.vm), Some(&entry.vm));
                opts.allow_previous_claude = true;
                verify_crag_v2_tree(&entry.installed, &opts, &ctx.digests)
                    .ok()
                    .and_then(|v| v.manifest["software_version"].as_str().map(str::to_owned))
                    .unwrap_or_default()
            };
            let current = normalize_version(&current);
            let target = &package_of(&entry.vm)?.version;
            if !current.is_empty() && !target.is_empty() && compare_semver(&current, target) > 0 {
                entry.action = Action::Skip;
                entry.newer = true;
            }
        }
    }

    let mut targets = Vec::new();
    for entry in inventory.iter().filter(|e| e.action == Action::Sync) {
        let package = package_of(&entry.vm)?;
        if !vm_is_remote(&entry.vm)
            && ctx.matching_tree(&entry.installed, &entry.vm, package)
            && ctx.matching_store(&entry.vm, package)
            // A running slot must have exactly one core, and it must be this one.
            && (entry.status() == "stopped"
                || slots.core_hashes(&entry.vm).await?.as_slice() == [package.core.clone()])
        {
            continue;
        }
        targets.push(entry.id.clone());
    }

    let results = if targets.is_empty() {
        BTreeMap::new()
    } else {
        install(&gateway, env, &release, &targets).await?
    };

    let mut deferred = Vec::new();
    let mut items = Vec::new();
    for entry in &inventory {
        let result = results.get(&entry.id);
        let status = result
            .and_then(|r| r["status"].as_str())
            .unwrap_or(entry.status())
            .to_owned();
        let mut item = json!({
            "id": entry.id,
            "action": entry.action.name(),
            "status": status,
            "node_id": entry.node_id(),
            "ok": true,
        });
        let deferral = if entry.action == Action::Defer {
            Some(("crag_slot_status_unsupported", "slot_status_unsupported"))
        } else if result.is_some_and(is_not_idle) {
            Some(("crag_slot_not_idle", "slot_not_idle"))
        } else {
            None
        };
        if let Some((code, reason)) = deferral {
            deferred.push(entry.id.clone());
            item["ok"] = json!(false);
            item["deferred"] = json!(true);
            item["code"] = json!(code);
            item["reason"] = json!(reason);
            items.push(item);
            continue;
        }
        if entry.newer {
            item["reason"] = json!("newer_version");
        }
        if entry.action == Action::Skip {
            items.push(item);
            continue;
        }
        let package = package_of(&entry.vm)?;
        let local = !vm_is_remote(&entry.vm);
        if entry.action == Action::Cache && !ctx.matching_tree(&entry.installed, &entry.vm, package)
        {
            ctx.refresh_copy(entry, package)?;
        }
        if local && !ctx.matching_tree(&entry.installed, &entry.vm, package) {
            return Err(format!("crag_installed_hash_mismatch:{}", entry.id));
        }
        if entry.action == Action::Sync {
            if !ctx.matching_store(&entry.vm, package) {
                return Err(format!("crag_shared_store_mismatch:{}", entry.id));
            }
            if !local {
                item["verified_by"] = json!("panel_install");
            } else if status == "running" {
                check_running(cli, env, slots, entry, package, &mut item).await?;
            }
        }
        items.push(item);
    }

    // The host shared store follows even with no custom-OS CRAG slot, when it already exists.
    let mut store_synced = false;
    let store = ctx.env.store_for_arch(&ctx.target_arch);
    let store_in_use = inventory
        .iter()
        .any(|e| matches!(e.action, Action::Sync | Action::Defer) && ctx.uses_shared_store(&e.vm));
    if !store_in_use && !store.is_empty() && Path::new(&store).exists() {
        let store = PathBuf::from(store);
        let opts = ctx.verify_opts(&ctx.target_arch, None);
        if shared_store_crag_would_change(&primary.src, &store, &opts, &ctx.digests)
            && !(cli.tag.is_empty() && store_is_newer(&store, &primary.version))
        {
            let synced = sync_shared_store_crag(
                &store,
                &ctx.target_arch,
                &primary.src,
                &ctx.digests,
                &StoreSyncOptions::default(),
            )
            .map_err(|e| e.code)?;
            store_synced = synced.changed;
        }
    }

    let mut report = Map::new();
    report.insert("ok".into(), json!(true));
    if cached {
        report.insert("cached".into(), json!(true));
    }
    if !deferred.is_empty() {
        report.insert("partial".into(), json!(true));
        report.insert("deferred".into(), json!(deferred));
    }
    if store_synced {
        report.insert("shared_store_synced".into(), json!(true));
    }
    let manifest_sha256 = sha256_hex(&primary.manifest);
    report.insert("release".into(), release);
    report.insert("manifest_sha256".into(), json!(manifest_sha256));
    report.insert("items".into(), json!(items));
    Ok(Value::Object(report))
}

fn is_not_idle(item: &Value) -> bool {
    item["ok"] == false && item["code"] == "crag_slot_not_idle"
}

fn store_is_newer(store: &Path, version: &str) -> bool {
    if version.is_empty() {
        return false;
    }
    let Some(current) = resolve_shared_store_crag_current_dir(store)
        .and_then(|dir| fs::read(dir.join("manifest.json")).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    else {
        return false;
    };
    let current = normalize_version(current["software_version"].as_str().unwrap_or_default());
    !current.is_empty() && compare_semver(&current, version) > 0
}

fn failure(path: &str, error: ApiError) -> String {
    match error {
        ApiError::Unanswered(reason) => format!("panel_api_failed:{path}:{reason}"),
        ApiError::Refused { status, code, .. } => {
            let code = if code.is_empty() { "unknown" } else { &code };
            format!("panel_api_failed:{path}:{status}:{code}")
        }
    }
}

async fn pull_through_panel(
    gateway: &Gateway,
    env: &SlotEnv,
    tag: &str,
    latest: bool,
) -> Result<Value, String> {
    let body = json!({ "kernel": "crag", "tag": tag, "latest": latest });
    let timeout = millis(env, "KIN_UPDATE_CRAG_TIMEOUT_MS", 15 * 60_000);
    let path = "/api/panel/kernels/pull";
    match gateway.post(path, &body, timeout).await {
        Ok(data) => Ok(data["release"].clone()),
        // This refusal's text says which asset the release lacks.
        Err(ApiError::Refused { code, message, .. }) if code == "crag_v2_asset_missing" => {
            Err(message)
        }
        Err(e) => Err(failure(path, e)),
    }
}

/// `crag-update` in the background, then its job until it finishes (at most 15 minutes).
async fn install(
    gateway: &Gateway,
    env: &SlotEnv,
    release: &Value,
    targets: &[String],
) -> Result<BTreeMap<String, Value>, String> {
    let text = |k: &str| release[k].as_str().filter(|s| !s.is_empty());
    let payload_tag = text("payload_tag");
    let (key, pin) = payload_tag
        .map(|tag| ("payload_tag", tag))
        .or_else(|| text("tag").map(|tag| ("expected_tag", tag)))
        .ok_or("crag_release_pin_missing")?;
    let body = json!({
        "targets": targets.iter().map(|id| json!({ "id": id, "kernel": "crag", key: pin })).collect::<Vec<_>>(),
        "background": true,
    });
    let path = "/api/panel/kernels/crag-update";
    let receipt = gateway
        .post(path, &body, Duration::from_secs(120))
        .await
        .map_err(|e| failure(path, e))?;
    let job = receipt["job_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("crag_install_unconfirmed")?;
    let path = format!(
        "/api/panel/kernels/install?job_id={}",
        url::form_urlencoded::byte_serialize(job.as_bytes()).collect::<String>()
    );
    let poll = millis(env, "KIN_UPDATE_CRAG_POLL_MS", 1000);
    let deadline =
        tokio::time::Instant::now() + millis(env, "KIN_UPDATE_CRAG_TIMEOUT_MS", 15 * 60_000);
    let mut report = Value::Null;
    while tokio::time::Instant::now() < deadline {
        let (status, mut reply) = gateway.get(&path, Duration::from_secs(120)).await?;
        if status != 200 {
            let code = reply["error"]["code"].as_str().unwrap_or("unknown");
            return Err(format!("panel_api_failed:{path}:{status}:{code}"));
        }
        match reply["data"]["state"].as_str() {
            Some("completed") => {
                report = reply["data"]["report"].take();
                break;
            }
            Some("running") => tokio::time::sleep(poll).await,
            _ => break,
        }
    }
    let items = report["items"]
        .as_array()
        .filter(|items| items.len() == targets.len())
        .ok_or("crag_install_unconfirmed")?;
    let results: BTreeMap<String, Value> = items
        .iter()
        .map(|i| (i["id"].as_str().unwrap_or_default().to_owned(), i.clone()))
        .collect();
    let mut busy = 0;
    let failed: Vec<String> = targets
        .iter()
        .filter_map(|id| {
            let item = results.get(id).unwrap_or(&Value::Null);
            if is_not_idle(item) {
                busy += 1;
                return None;
            }
            if item["ok"] != true {
                let code = item["code"].as_str().unwrap_or("crag_install_unconfirmed");
                return Some(format!("{id}:{code}"));
            }
            payload_tag
                .is_some_and(|tag| item["payload_tag"] != tag)
                .then(|| format!("{id}:crag_payload_changed"))
        })
        .collect();
    if !failed.is_empty() || (report["ok"] != true && busy == 0) {
        return Err(format!("crag_install_failed:{}", failed.join(",")));
    }
    Ok(results)
}

/// A running slot: no core from another tree, and an authenticated healthy CRAG v2 kernel.
async fn check_running(
    cli: &Cli,
    env: &SlotEnv,
    slots: &dyn Slots,
    entry: &Entry,
    package: &Package,
    item: &mut Value,
) -> Result<(), String> {
    let id = &entry.id;
    // The install may have moved the slot: probe the record as it is now.
    let text = fs::read_to_string(cli.root.join("vms").join(format!("{id}.json")))
        .map_err(|e| e.to_string())?;
    let vm: Value = serde_json::from_str(&text).map_err(|_| "vm_record_invalid")?;
    if vm_is_remote(&vm) {
        return Err(format!("crag_inventory_changed:{id}"));
    }
    if !is_sha256(&package.core) {
        return Err(format!("crag_core_expected_invalid:{id}"));
    }
    // Cores spawn lazily: none up yet is pending, one from another tree is a fault.
    let deadline = tokio::time::Instant::now()
        + millis(
            env,
            "KIN_UPDATE_CRAG_CORE_WAIT_MS",
            CORE_WAIT.as_millis() as u64,
        );
    let verified = loop {
        let probe = slots.core_hashes(&vm).await;
        if let Ok(hashes) = &probe
            && !hashes.is_empty()
        {
            if hashes.iter().any(|h| *h != package.core) {
                return Err(format!("crag_running_core_mismatch:{id}"));
            }
            break true;
        }
        if tokio::time::Instant::now() + CORE_POLL > deadline {
            if probe.is_err() {
                return Err(format!("crag_core_probe_failed:{id}"));
            }
            break false;
        }
        tokio::time::sleep(CORE_POLL).await;
    };
    let health = slots.health(&vm).await;
    let healthy = health["internalTokenAuthenticated"] == true
        && health["status"] == 200
        && health["ok"] == true
        && health["healthy"] == true
        && health["runtime_variant"] == "crag-v2"
        && health["license_valid"] == true;
    if !healthy {
        return Err(format!("crag_slot_not_healthy:{id}"));
    }
    if verified {
        item["running_core_sha256"] = json!(package.core);
    } else {
        item["core_pending"] = json!(true);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
