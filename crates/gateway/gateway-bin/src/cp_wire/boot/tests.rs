use super::*;
use std::collections::{BTreeSet, HashMap};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use vm2_slot::identity::computer::ComputerTool;
use vm2_slot::identity::source::{FixedPepper, SlotIdentity};
use vm2_slot::machine_spec::SystemRandom;
use vm2_slot::util::FixedClock;
use vm2_slot::vm_file::VmStore;

fn uniq_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "vm2-boot-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn mountinfo_extracts_64_hex_docker_container_id() {
    let sample = "512 480 259:2 /var/lib/docker/containers/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/hostname /etc/hostname rw,relatime - ext4 /dev/nvme0n1p2 rw\n";
    assert_eq!(
        extract_docker_container_id_from_mountinfo(sample).as_deref(),
        Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
    );
    assert_eq!(
        extract_docker_container_id_from_mountinfo("1 2 0:1 / / rw - tmpfs tmpfs rw\n"),
        None
    );
}

#[test]
fn allocate_custom_vsock_cid_leases_a_cid_only_when_vhost_vsock_is_usable() {
    let tmp = uniq_temp_dir("custom-vsock-cid");
    let root_str = tmp.to_string_lossy().to_string();
    let mut host = HostFacts {
        project_root: root_str.clone(),
        cwd: "/".into(),
        host_map: Vec::new(),
        running_as_root: false,
        gid: 1000,
        seccomp_dir: String::new(),
        linux: true,
        apparmor_enabled: false,
        userns_restricted: false,
        vhost_vsock_usable: true,
        vsock_device: true,
        lxcfs_files: false,
        sys_dmi_id: false,
        kernel_bin: false,
        oauth_helper: false,
    };
    let cid = allocate_custom_vsock_cid(&root_str, "vm-custom-1", &host, "kvm").unwrap();
    assert!(cid.is_some_and(|c| c >= 1000));
    assert_eq!(
        allocate_custom_vsock_cid(&root_str, "vm-custom-2", &host, "tcg").unwrap(),
        None
    );
    host.vhost_vsock_usable = false;
    assert_eq!(
        allocate_custom_vsock_cid(&root_str, "vm-custom-3", &host, "kvm").unwrap(),
        None
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

mod docker {
    use super::*;

    mod startup;

    struct UnusedComputerTool;
    impl ComputerTool for UnusedComputerTool {
        fn bin(&self) -> String {
            "/nonexistent/kin-computer".into()
        }
        fn exists(&self) -> bool {
            false
        }
        fn create_flags(&self) -> Option<BTreeSet<String>> {
            None
        }
        fn run(&self, _argv: &[String], _timeout_ms: u64) -> Result<(), String> {
            Err("computer tool should not be invoked when fingerprint dir is seeded".into())
        }
    }

    #[derive(Clone, Debug)]
    struct SyncCall {
        store_dir: PathBuf,
        src_override: Option<PathBuf>,
        create_if_missing: bool,
        allow_previous_claude: bool,
    }

    struct TestBootHost {
        root: PathBuf,
        env: SlotEnv,
        dev_kvm: std::sync::atomic::AtomicBool,
        layout_calls: AtomicUsize,
        sync_calls: StdMutex<Vec<SyncCall>>,
        fail_sync_for: StdMutex<Vec<PathBuf>>,
        fail_all_sync: std::sync::atomic::AtomicBool,
        layout_caps: StdMutex<Option<Value>>,
    }

    impl TestBootHost {
        fn new(root: PathBuf, env: SlotEnv) -> Self {
            Self {
                root,
                env,
                dev_kvm: std::sync::atomic::AtomicBool::new(false),
                layout_calls: AtomicUsize::new(0),
                sync_calls: StdMutex::new(Vec::new()),
                fail_sync_for: StdMutex::new(Vec::new()),
                fail_all_sync: std::sync::atomic::AtomicBool::new(false),
                layout_caps: StdMutex::new(None),
            }
        }
    }

    fn seed_fake_store_claude(store_dir: &Path) {
        let ver_dir = store_dir.join("claude").join("versions").join("2.1.321");
        std::fs::create_dir_all(&ver_dir).unwrap();
        let bin = ver_dir.join("claude");
        if bin.exists() {
            let _ = std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644));
            let _ = std::fs::remove_file(&bin);
        }
        std::fs::write(&bin, "#!/bin/sh\necho \"2.1.321 (Claude Code)\"\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o555)).unwrap();
        let link = store_dir.join("claude").join("current");
        let _ = std::fs::remove_file(&link);
        symlink("versions/2.1.321/claude", &link).unwrap();
    }

    impl BootHost for TestBootHost {
        fn routing(&self) -> Value {
            json!({
                "inference": {
                    "dataplane": "crag",
                    "crag_kernel_version": "v2"
                }
            })
        }
        fn check_license(&self, _vm: &Value, _dataplane: &str) -> Value {
            json!({ "ok": true, "license": { "scope": "slot" } })
        }
        fn project_universal(&self, _vm: &Value) {}
        fn installed_crag_entry(&self, vm: &Value) -> Value {
            let id = s(vm, "id");
            let wrapper = self
                .root
                .join("vms")
                .join(&id)
                .join("cli-home")
                .join(".kin")
                .join("kin-kernel");
            if wrapper.is_file() {
                json!({ "ok": true, "wrapper": true })
            } else {
                json!({ "ok": false, "code": "crag_v2_package_missing", "error": "missing" })
            }
        }
        fn kvm_probe<'a>(&'a self, _routing: &'a Value) -> vm2_hostports::BoxFut<'a, Value> {
            Box::pin(async { json!({ "ok": false }) })
        }
        fn layout(
            &self,
            vm: &Value,
            _dataplane: &str,
            _uid: Option<u32>,
            _gid: Option<u32>,
        ) -> Value {
            self.layout_calls.fetch_add(1, Ordering::SeqCst);
            let id = s(vm, "id");
            let kin_dir = self
                .root
                .join("vms")
                .join(&id)
                .join("cli-home")
                .join(".kin");
            let crag_dir = kin_dir.join("crag-v2");
            std::fs::create_dir_all(&crag_dir).unwrap();
            let wrapper = kin_dir.join("kin-kernel");
            std::fs::write(
                &wrapper,
                vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
            )
            .unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
            let caps =
                self.layout_caps.lock().unwrap().clone().unwrap_or_else(|| {
                    json!(["headless_claude_bridge_v1", "native_multisession_v1"])
                });
            std::fs::write(
                crag_dir.join("manifest.json"),
                serde_json::to_vec(&json!({
                    "family": "crag",
                    "version": "v2",
                    "arch": "amd64",
                    "cragVersion": "5.1.0",
                    "capabilities": caps,
                    "officialClaude": {
                        "version": "2.1.321",
                        "bundled": true,
                        "path": "claude-code-2.1.321/claude"
                    }
                }))
                .unwrap(),
            )
            .unwrap();
            json!({ "ok": true, "changed": true, "kernel_changed": true })
        }
        fn sync_shared_store(
            &self,
            _vm: &Value,
            store_dir: &Path,
            src_override: Option<&Path>,
            create_if_missing: bool,
            allow_previous_claude: bool,
        ) -> Result<(), (String, String)> {
            self.sync_calls.lock().unwrap().push(SyncCall {
                store_dir: store_dir.to_path_buf(),
                src_override: src_override.map(Path::to_path_buf),
                create_if_missing,
                allow_previous_claude,
            });
            if self.fail_all_sync.load(Ordering::SeqCst)
                || src_override.is_some_and(|p| {
                    self.fail_sync_for
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|bad| bad == p)
                })
            {
                return Err((
                    "crag_v2_store_claude_sync_failed".into(),
                    "injected store sync failure".into(),
                ));
            }
            if create_if_missing || store_dir.exists() {
                seed_fake_store_claude(store_dir);
            }
            Ok(())
        }
        fn claude_ownership(&self, _home: &Path, _uid: u32, _gid: u32) -> Result<(), String> {
            Ok(())
        }
        fn host_facts(&self) -> HostFacts {
            crate::cp_wire::slotexec::host_facts(&self.root, &self.env)
        }
        fn dev_kvm(&self) -> bool {
            self.dev_kvm.load(Ordering::SeqCst)
        }
        fn model_policy_models(&self) -> Option<Value> {
            None
        }
        fn process_arch(&self) -> &'static str {
            "x64"
        }
    }

    struct MockBootDocker {
        task: tokio::task::JoinHandle<()>,
        socket: PathBuf,
        pulls: Arc<StdMutex<Vec<String>>>,
        created_bodies: Arc<StdMutex<Vec<Value>>>,
        removed_ids: Arc<StdMutex<Vec<String>>>,
        started_ids: Arc<StdMutex<Vec<String>>>,
        inspect_fail_counts: Arc<StdMutex<HashMap<String, usize>>>,
    }

    impl Drop for MockBootDocker {
        fn drop(&mut self) {
            self.task.abort();
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    async fn read_http(stream: &mut tokio::net::UnixStream) -> Option<(String, String, Vec<u8>)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let head_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let first = lines.next()?;
        let mut parts = first.split_whitespace();
        let method = parts.next()?.to_owned();
        let path = parts.next()?.to_owned();
        let mut content_len = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let body_start = head_end + 4;
        while buf.len() < body_start + content_len {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = buf[body_start..(body_start + content_len).min(buf.len())].to_vec();
        Some((method, path, body))
    }

    fn http_resp(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn create_mounts_to_inspect_mounts(parsed: &Value) -> Value {
        let items = parsed
            .pointer("/HostConfig/Mounts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Value::Array(
            items
                .into_iter()
                .map(|m| {
                    let ro = m.get("ReadOnly").and_then(Value::as_bool).unwrap_or(false);
                    json!({
                        "Type": m.get("Type").cloned().unwrap_or_else(|| json!("bind")),
                        "Source": m.get("Source").cloned().unwrap_or_else(|| json!("")),
                        "Destination": m.get("Target").cloned().unwrap_or_else(|| json!("")),
                        "RW": !ro,
                    })
                })
                .collect(),
        )
    }

    fn start_mock_boot_docker(
        socket: &Path,
        initial_containers: HashMap<String, Value>,
    ) -> MockBootDocker {
        start_mock_boot_docker_with_failures(socket, initial_containers, HashMap::new())
    }

    fn start_mock_boot_docker_with_failures(
        socket: &Path,
        initial_containers: HashMap<String, Value>,
        initial_inspect_failures: HashMap<String, usize>,
    ) -> MockBootDocker {
        let _ = std::fs::remove_file(socket);
        let listener = UnixListener::bind(socket).unwrap();
        let containers = Arc::new(StdMutex::new(initial_containers));
        let pulls = Arc::new(StdMutex::new(Vec::new()));
        let created_bodies = Arc::new(StdMutex::new(Vec::new()));
        let removed_ids = Arc::new(StdMutex::new(Vec::new()));
        let started_ids = Arc::new(StdMutex::new(Vec::new()));
        let inspect_fail_counts = Arc::new(StdMutex::new(initial_inspect_failures));
        let seq = Arc::new(AtomicUsize::new(1));

        let c_bg = containers.clone();
        let pulls_bg = pulls.clone();
        let cb_bg = created_bodies.clone();
        let rm_bg = removed_ids.clone();
        let st_bg = started_ids.clone();
        let fl_bg = inspect_fail_counts.clone();
        let seq_bg = seq.clone();

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let containers = c_bg.clone();
                let pulls = pulls_bg.clone();
                let created_bodies = cb_bg.clone();
                let removed_ids = rm_bg.clone();
                let started_ids = st_bg.clone();
                let inspect_fail_counts = fl_bg.clone();
                let seq = seq_bg.clone();
                tokio::spawn(async move {
                    let Some((method, path, body)) = read_http(&mut stream).await else {
                        return;
                    };
                    let path_only = path.split('?').next().unwrap_or(&path);
                    let resp = if method == "GET" && path_only.starts_with("/networks/") {
                        let name = path_only.trim_start_matches("/networks/");
                        http_resp(
                            "200 OK",
                            &json!({ "Id": "net-1", "Name": name, "Driver": "bridge" }).to_string(),
                        )
                    } else if method == "POST" && path_only == "/images/create" {
                        pulls.lock().unwrap().push(path.clone());
                        if path.contains("denied-registry") {
                            http_resp("200 OK", "{\"error\":\"registry access denied\"}\n")
                        } else {
                            http_resp("200 OK", "{\"status\":\"Downloaded\"}\n")
                        }
                    } else if method == "GET"
                        && (path_only.starts_with("/images/denied-registry")
                            || (path_only.starts_with("/images/cold-registry")
                                && pulls.lock().unwrap().is_empty()))
                    {
                        http_resp("404 Not Found", r#"{"message":"No such image"}"#)
                    } else if method == "GET"
                        && path_only.starts_with("/images/")
                        && path_only.ends_with("/json")
                    {
                        http_resp(
                            "200 OK",
                            &json!({
                                "Id": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                                "Os": "linux",
                                "Architecture": if path_only.contains("wrong-arch") { "arm64" } else { "amd64" },
                                "Config": {
                                    "Labels": {
                                        "org.vm2api.regular-etc-targets": "1"
                                    }
                                }
                            })
                            .to_string(),
                        )
                    } else if method == "GET"
                        && path_only.starts_with("/containers/")
                        && path_only.ends_with("/json")
                    {
                        let name = path_only
                            .trim_start_matches("/containers/")
                            .trim_end_matches("/json");
                        let should_fail = {
                            let mut map = inspect_fail_counts.lock().unwrap();
                            if let Some(rem) = map.get_mut(name) {
                                if *rem > 0 {
                                    *rem -= 1;
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        };
                        if should_fail {
                            http_resp(
                                "500 Internal Server Error",
                                r#"{"message":"transient docker daemon error"}"#,
                            )
                        } else if let Some(doc) = containers.lock().unwrap().get(name).cloned() {
                            http_resp("200 OK", &doc.to_string())
                        } else {
                            http_resp(
                                "404 Not Found",
                                &json!({ "message": format!("No such container: {name}") })
                                    .to_string(),
                            )
                        }
                    } else if method == "POST" && path_only == "/containers/create" {
                        let parsed: Value =
                            serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
                        let cname = path
                            .split("name=")
                            .nth(1)
                            .unwrap_or("")
                            .split('&')
                            .next()
                            .unwrap_or("")
                            .to_owned();
                        let cid = format!("{:064x}", seq.fetch_add(1, Ordering::SeqCst));
                        created_bodies.lock().unwrap().push(parsed.clone());
                        if !cname.is_empty() {
                            let mounts = create_mounts_to_inspect_mounts(&parsed);
                            let hc = parsed
                                .get("HostConfig")
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            containers.lock().unwrap().insert(
                                cname.clone(),
                                json!({
                                    "Id": cid,
                                    "Name": format!("/{cname}"),
                                    "Image": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                                    "Config": {
                                        "Image": parsed.get("Image").cloned().unwrap_or(Value::Null),
                                        "Hostname": parsed.get("Hostname").cloned().unwrap_or(Value::Null),
                                        "Labels": parsed.get("Labels").cloned().unwrap_or_else(|| json!({})),
                                        "Env": parsed.get("Env").cloned().unwrap_or_else(|| json!([]))
                                    },
                                    "State": { "Running": true, "Restarting": false, "Pid": 4242, "StartedAt": "2026-04-01T00:00:00Z" },
                                    "HostConfig": {
                                        "NetworkMode": hc.get("NetworkMode").cloned().unwrap_or_else(|| json!("kin-eg-px1")),
                                        "RestartPolicy": hc.get("RestartPolicy").cloned().unwrap_or_else(|| json!({ "Name": "no" })),
                                        "SecurityOpt": hc.get("SecurityOpt").cloned().unwrap_or_else(|| json!([])),
                                        "Init": hc.get("Init").cloned().unwrap_or(Value::Bool(false)),
                                        "CapAdd": hc.get("CapAdd").cloned().unwrap_or_else(|| json!([])),
                                        "CapDrop": hc.get("CapDrop").cloned().unwrap_or_else(|| json!([])),
                                        "Privileged": hc.get("Privileged").cloned().unwrap_or(Value::Bool(false)),
                                        "Tmpfs": hc.get("Tmpfs").cloned().unwrap_or_else(|| json!({}))
                                    },
                                    "Mounts": mounts
                                }),
                            );
                        }
                        http_resp("201 Created", &json!({ "Id": cid }).to_string())
                    } else if method == "POST"
                        && path_only.starts_with("/containers/")
                        && path_only.ends_with("/start")
                    {
                        let id = path_only
                            .trim_start_matches("/containers/")
                            .trim_end_matches("/start")
                            .to_owned();
                        started_ids.lock().unwrap().push(id);
                        b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_vec()
                    } else if method == "DELETE" && path_only.starts_with("/containers/") {
                        let id = path_only.trim_start_matches("/containers/").to_owned();
                        removed_ids.lock().unwrap().push(id.clone());
                        containers.lock().unwrap().retain(|_, v| {
                            v.get("Id").and_then(Value::as_str) != Some(id.as_str())
                        });
                        b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_vec()
                    } else {
                        http_resp("404 Not Found", r#"{"message":"not found"}"#)
                    };
                    let _ = stream.write_all(&resp).await;
                });
            }
        });
        MockBootDocker {
            task,
            socket: socket.to_path_buf(),
            pulls,
            created_bodies,
            removed_ids,
            started_ids,
            inspect_fail_counts,
        }
    }

    fn seed_container_computer(root: &Path, vm_id: &str, hostname: &str) {
        let fp = root.join("vms").join(vm_id).join("kvm").join("fingerprint");
        let etc = fp.join("system").join("etc");
        let hw = fp.join("system").join("hardware");
        let dmi = fp.join("system").join("dmi").join("id");
        let managed = etc.join("claude-code").join("managed-settings.d");
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::create_dir_all(&hw).unwrap();
        std::fs::create_dir_all(&dmi).unwrap();
        std::fs::write(etc.join("hostname"), format!("{hostname}\n")).unwrap();
        std::fs::write(etc.join("machine-id"), "0123456789abcdef0123456789abcdef\n").unwrap();
        std::fs::write(hw.join("mac"), "02:42:ac:11:00:42\n").unwrap();
    }

    fn crag_debian13_docker_vm(vm_id: &str) -> Value {
        json!({
            "id": vm_id,
            "kernel": "crag-debian13",
            "runtime_type": "docker",
            "dataplane": "crag",
            "crag_kernel_version": "v2",
            "proxy_required": false,
            "proxy": { "id": "px1", "host": "127.0.0.1", "port": 1080 },
            "fingerprint": {
                "username": "fthomas10",
                "hostname": "21cf003wus-945ea0",
                "guest_uid": 1000,
                "guest_gid": 1000
            }
        })
    }

    fn build_local_slots(
        root: &Path,
        env: SlotEnv,
        socket: &Path,
    ) -> (LocalSlots, Arc<TestBootHost>) {
        let engine = Arc::new(Engine::unix(socket, "127.0.0.1"));
        let identity = Arc::new(SlotIdentity::new(
            root.to_string_lossy().to_string(),
            Arc::new(UnusedComputerTool),
            Arc::new(SystemRandom),
            env.clone(),
            Arc::new(FixedPepper("test-pepper".into())),
            Arc::new(FixedClock(1_700_000_000_000)),
        ));
        let host = Arc::new(TestBootHost::new(root.to_path_buf(), env.clone()));
        let slots = LocalSlots {
            project_root: root.to_path_buf(),
            env,
            engine: engine.clone(),
            identity,
            vm_store: Arc::new(VmStore::new(
                root.to_string_lossy().to_string(),
                Arc::new(FixedClock(1_700_000_000_000)),
            )),
            host: host.clone(),
            egress: Arc::new(crate::cp_wire::egress::EgressHost::check_only(engine)),
            clock: Arc::new(FixedClock(1_700_000_000_000)),
            self_mounts: tokio::sync::OnceCell::new(),
        };
        (slots, host)
    }

    fn find_mount<'a>(create_body: &'a Value, target: &str) -> Option<&'a Value> {
        create_body
            .pointer("/HostConfig/Mounts")
            .and_then(Value::as_array)?
            .iter()
            .find(|m| m.get("Target").and_then(Value::as_str) == Some(target))
    }

    #[tokio::test]
    async fn docker_compose_self_mounts_translate_store_source_without_host_root_env() {
        let root = uniq_temp_dir("selfmnt");
        let vm_id = "slot-compose";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let sock = root.join("d.sock");
        let mut initial = HashMap::new();
        initial.insert(
            "vm2api-self".to_owned(),
            json!({
                "Id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "Name": "/vm2api-self",
                "Config": { "Labels": {}, "Env": [] },
                "State": { "Running": true, "Restarting": false, "Pid": 1 },
                "HostConfig": { "NetworkMode": "host", "RestartPolicy": { "Name": "unless-stopped" } },
                "Mounts": [
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/store",
                        "Destination": root.join("store").to_string_lossy()
                    },
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/vms",
                        "Destination": root.join("vms").to_string_lossy()
                    }
                ]
            }),
        );
        let mock = start_mock_boot_docker(&sock, initial);
        let env = SlotEnv::empty().with("VM2API_CONTAINER_NAME", "vm2api-self");
        let (slots, _host) = build_local_slots(&root, env, &sock);

        let mut vm = crag_debian13_docker_vm(vm_id);
        let res = slots.start(&mut vm, false).await;
        assert_eq!(res["ok"], true, "boot failed: {res}");
        let bodies = mock.created_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        let store_mount = find_mount(&bodies[0], "/opt/kin/store")
            .expect("crag-debian13 Docker slot must mount /opt/kin/store");
        assert_eq!(
            store_mount["Source"], "/host-srv/vm2api/store",
            "self-mount discovery must translate container store path to host path"
        );
        assert_eq!(store_mount["ReadOnly"], true);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn transient_docker_inspect_failure_fails_closed_without_poisoning_self_mounts_cache() {
        let root = uniq_temp_dir("selfmnt-retry");
        let vm_id = "slot-retry";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let sock = root.join("d.sock");
        let mut initial = HashMap::new();
        initial.insert(
            "vm2api-self".to_owned(),
            json!({
                "Id": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
                "Name": "/vm2api-self",
                "Config": { "Labels": {}, "Env": [] },
                "State": { "Running": true, "Restarting": false, "Pid": 1 },
                "HostConfig": { "NetworkMode": "host", "RestartPolicy": { "Name": "unless-stopped" } },
                "Mounts": [
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/store",
                        "Destination": root.join("store").to_string_lossy()
                    },
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/vms",
                        "Destination": root.join("vms").to_string_lossy()
                    }
                ]
            }),
        );
        initial.insert(
            "vm2api".to_owned(),
            json!({
                "Id": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccd",
                "Name": "/vm2api",
                "Config": { "Labels": {}, "Env": [] },
                "State": { "Running": true, "Restarting": false, "Pid": 2 },
                "HostConfig": { "NetworkMode": "host", "RestartPolicy": { "Name": "unless-stopped" } },
                "Mounts": [
                    {
                        "Type": "bind",
                        "Source": "/stale-sibling/vms",
                        "Destination": root.join("vms").to_string_lossy()
                    }
                ]
            }),
        );
        let mut failures = HashMap::new();
        failures.insert("vm2api-self".to_owned(), 1);
        let mock = start_mock_boot_docker_with_failures(&sock, initial, failures);
        let env = SlotEnv::empty().with("VM2API_CONTAINER_NAME", "vm2api-self");
        let (slots, host) = build_local_slots(&root, env, &sock);

        let mut vm = crag_debian13_docker_vm(vm_id);
        let first = slots.start(&mut vm, false).await;
        assert_eq!(
            first["ok"], false,
            "transient self-mount inspect failure must fail closed: {first}"
        );
        assert_eq!(first["code"], "docker_unavailable");
        assert!(
            mock.created_bodies.lock().unwrap().is_empty(),
            "must not create container with unmapped container paths on transient inspect error"
        );
        assert!(
            host.sync_calls.lock().unwrap().is_empty(),
            "must not sync shared store before self-mounts resolve"
        );
        assert_eq!(host.layout_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            *mock
                .inspect_fail_counts
                .lock()
                .unwrap()
                .get("vm2api-self")
                .unwrap(),
            0
        );

        let res = slots.start(&mut vm, false).await;
        assert_eq!(res["ok"], true, "boot failed after retry: {res}");
        let bodies = mock.created_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        let store_mount = find_mount(&bodies[0], "/opt/kin/store")
            .expect("crag-debian13 Docker slot must mount /opt/kin/store");
        assert_eq!(
            store_mount["Source"], "/host-srv/vm2api/store",
            "self-mount discovery must recover after a transient Docker inspect error"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn containerized_control_plane_unmounted_store_fails_closed_for_custom_os() {
        let root = uniq_temp_dir("unmounted-store");
        let vm_id = "slot-unmounted";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let sock = root.join("d.sock");

        let mut initial = HashMap::new();
        initial.insert(
            "vm2api-self".to_owned(),
            json!({
                "Id": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
                "Name": "/vm2api-self",
                "Config": { "Labels": {}, "Env": [] },
                "State": { "Running": true, "Restarting": false, "Pid": 1 },
                "HostConfig": { "NetworkMode": "host", "RestartPolicy": { "Name": "unless-stopped" } },
                "Mounts": [
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/vms",
                        "Destination": root.join("vms").to_string_lossy()
                    },
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/data",
                        "Destination": root.join("data").to_string_lossy()
                    }
                ]
            }),
        );
        let existing_vm_id = "slot-existing";
        seed_container_computer(&root, existing_vm_id, "21cf003wus-945ea1");
        let existing_cname = vm2_slot::naming::container_name(existing_vm_id);
        let existing_cid = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        initial.insert(
            existing_cname.clone(),
            json!({
                "Id": existing_cid,
                "Name": format!("/{existing_cname}"),
                "Image": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                "Config": {
                    "Image": vm2_slot::naming::image_for_kernel("crag-debian13", &SlotEnv::empty()),
                    "Hostname": "21cf003wus-945ea1",
                    "Labels": { "kin.vm.runtime": "docker" },
                    "Env": []
                },
                "State": { "Running": false, "Restarting": false, "Pid": 0 },
                "HostConfig": {
                    "NetworkMode": "kin-eg-px1",
                    "RestartPolicy": { "Name": "no" }
                },
                "Mounts": []
            }),
        );

        let mock = start_mock_boot_docker(&sock, initial);
        let env = SlotEnv::empty().with("VM2API_CONTAINER_NAME", "vm2api-self");
        let (slots, host) = build_local_slots(&root, env, &sock);

        let mut vm = crag_debian13_docker_vm(vm_id);
        let res = slots.start(&mut vm, false).await;
        assert_eq!(
            res["ok"], false,
            "unmounted store must fail closed for crag-debian13: {res}"
        );
        assert_eq!(res["code"], "shared_store_not_mounted");
        let err_msg = res["error"].as_str().unwrap_or("");
        assert!(
            err_msg.contains("./store") && err_msg.contains("VM2API_HOST_ROOT"),
            "error must guide operator to bind-mount ./store or set VM2API_HOST_ROOT: {err_msg}"
        );
        assert!(mock.created_bodies.lock().unwrap().is_empty());
        assert!(host.sync_calls.lock().unwrap().is_empty());
        assert_eq!(host.layout_calls.load(Ordering::SeqCst), 0);
        assert!(
            !root.join("store").exists(),
            "must not write store into ephemeral container overlayfs"
        );

        let mut existing_vm = crag_debian13_docker_vm(existing_vm_id);
        let res_existing = slots.start(&mut existing_vm, false).await;
        assert_eq!(res_existing["ok"], false);
        assert_eq!(res_existing["code"], "shared_store_not_mounted");
        assert!(
            mock.removed_ids.lock().unwrap().is_empty(),
            "existing container must not be removed when shared_store_not_mounted fires"
        );

        let kin_dir = root.join("vms").join(vm_id).join("cli-home").join(".kin");
        std::fs::create_dir_all(kin_dir.join("crag-v2")).unwrap();
        let wrapper = kin_dir.join("kin-kernel");
        std::fs::write(
            &wrapper,
            vm2_hostports::node_boot::crag_v2_kernel_wrapper_script(),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut pres_vm = crag_debian13_docker_vm(vm_id);
        pres_vm["kernel_installation"] = json!({ "kernel": "crag" });
        let res_pres = slots.start_with(&mut pres_vm, false, true).await;
        assert_eq!(res_pres["ok"], false);
        assert_eq!(res_pres["code"], "shared_store_not_mounted");
        assert!(host.sync_calls.lock().unwrap().is_empty());

        let kvm_id = "slot-unmounted-kvm";
        seed_container_computer(&root, kvm_id, "21cf003wus-945ea3");
        let mut kvm_vm = crag_debian13_docker_vm(kvm_id);
        kvm_vm["runtime_type"] = json!("kvm");
        kvm_vm["runtime"] = json!({ "type": "kvm", "accel": "kvm" });
        let res_kvm = slots.start(&mut kvm_vm, false).await;
        assert_eq!(res_kvm["ok"], false);
        assert_eq!(res_kvm["code"], "shared_store_not_mounted");
        assert!(mock.created_bodies.lock().unwrap().is_empty());

        let legacy_id = "slot-ubuntu";
        seed_container_computer(&root, legacy_id, "21cf003wus-945ea2");
        let mut legacy_vm = crag_debian13_docker_vm(legacy_id);
        legacy_vm["kernel"] = json!("ubuntu-24.04");
        let res_legacy = slots.start(&mut legacy_vm, false).await;
        assert_eq!(
            res_legacy["ok"], true,
            "legacy non-custom-OS slot must still start without ./store mount: {res_legacy}"
        );
        assert_eq!(mock.created_bodies.lock().unwrap().len(), 1);

        let host_root_partial_env = SlotEnv::empty()
            .with("VM2API_CONTAINER_NAME", "vm2api-self")
            .with("VM2API_HOST_ROOT", "/host-srv/vm2api");
        let (slots_hr_partial, host_hr_partial) =
            build_local_slots(&root, host_root_partial_env, &sock);
        let mut vm_partial = crag_debian13_docker_vm(vm_id);
        let res_partial = slots_hr_partial.start(&mut vm_partial, false).await;
        assert_eq!(
            res_partial["ok"], false,
            "VM2API_HOST_ROOT must NOT bypass unmounted store when self_mounts proves ./store is absent: {res_partial}"
        );
        assert_eq!(res_partial["code"], "shared_store_not_mounted");
        assert!(host_hr_partial.sync_calls.lock().unwrap().is_empty());
        assert_eq!(host_hr_partial.layout_calls.load(Ordering::SeqCst), 0);

        let upg_id = "slot-v3-to-v4";
        seed_container_computer(&root, upg_id, "21cf003wus-945ea4");
        let upg_crag = root
            .join("vms")
            .join(upg_id)
            .join("cli-home")
            .join(".kin")
            .join("crag-v2");
        std::fs::create_dir_all(&upg_crag).unwrap();
        std::fs::write(
            upg_crag.join("manifest.json"),
            serde_json::to_vec(&json!({
                "family": "crag",
                "version": "v2",
                "arch": "amd64",
                "capabilities": ["official_full"],
                "officialClaude": {
                    "version": "2.1.321",
                    "bundled": true,
                    "path": "claude-code-2.1.321/claude"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let pkg_v4_dir = root.join("share/crag/kernels/v2/amd64");
        std::fs::create_dir_all(&pkg_v4_dir).unwrap();
        std::fs::write(
            pkg_v4_dir.join("manifest.json"),
            serde_json::to_vec(&json!({
                "family": "crag",
                "version": "v2",
                "arch": "amd64",
                "capabilities": ["official_full", "headless_claude_bridge_v1"],
                "officialClaude": {
                    "version": "2.1.321",
                    "bundled": true,
                    "path": "claude-code-2.1.321/claude"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let mut upg_vm = crag_debian13_docker_vm(upg_id);
        let res_upg = slots_hr_partial.start(&mut upg_vm, false).await;
        assert_eq!(
            res_upg["ok"], false,
            "V3->V4 upgrade on unmounted store must fail closed before layout(): {res_upg}"
        );
        assert_eq!(res_upg["code"], "shared_store_not_mounted");
        assert_eq!(
            host_hr_partial.layout_calls.load(Ordering::SeqCst),
            0,
            "layout() must not run and pollute overlayfs before shared_store_not_mounted"
        );

        let host_root_fallback_env = SlotEnv::empty()
            .with("VM2API_CONTAINER_NAME", "vm2api-unlisted")
            .with("VM2API_HOST_ROOT", "/host-srv/vm2api");
        let (slots_hr, _) = build_local_slots(&root, host_root_fallback_env, &sock);
        let mut vm_ok = crag_debian13_docker_vm(vm_id);
        let res_ok = slots_hr.start(&mut vm_ok, false).await;
        assert_eq!(
            res_ok["ok"], true,
            "VM2API_HOST_ROOT fallback must cover project store when self_mounts is empty: {res_ok}"
        );
        let bodies = mock.created_bodies.lock().unwrap().clone();
        let store_mount = find_mount(&bodies[1], "/opt/kin/store").expect(
            "crag-debian13 must mount /opt/kin/store when VM2API_HOST_ROOT fallback applies",
        );
        assert_eq!(store_mount["Source"], "/host-srv/vm2api/store");

        let ext_unmounted = uniq_temp_dir("ext-store-unmounted");
        let host_root_ext_unmounted = SlotEnv::empty()
            .with("VM2API_CONTAINER_NAME", "vm2api-unlisted")
            .with("VM2API_HOST_ROOT", "/host-srv/vm2api")
            .with("KIN_SHARED_STORE_DIR", &ext_unmounted.to_string_lossy());
        let (slots_ext_fail, _) = build_local_slots(&root, host_root_ext_unmounted, &sock);
        let mut vm_ext_fail = crag_debian13_docker_vm("slot-ext-fail");
        seed_container_computer(&root, "slot-ext-fail", "21cf003wus-945ea5");
        let res_ext_fail = slots_ext_fail.start(&mut vm_ext_fail, false).await;
        assert_eq!(res_ext_fail["ok"], false);
        assert_eq!(res_ext_fail["code"], "shared_store_not_mounted");
        let _ = std::fs::remove_dir_all(&ext_unmounted);

        let ext_store = uniq_temp_dir("ext-store-mounted");
        let ext_sock = root.join("d-ext.sock");
        let mut ext_initial = HashMap::new();
        ext_initial.insert(
            "vm2api-ext".to_owned(),
            json!({
                "Id": "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                "Name": "/vm2api-ext",
                "Config": { "Labels": {}, "Env": [] },
                "State": { "Running": true, "Restarting": false, "Pid": 1 },
                "HostConfig": { "NetworkMode": "host", "RestartPolicy": { "Name": "unless-stopped" } },
                "Mounts": [
                    {
                        "Type": "bind",
                        "Source": "/host-srv/vm2api/vms",
                        "Destination": root.join("vms").to_string_lossy()
                    },
                    {
                        "Type": "bind",
                        "Source": "/host-ext/shared-store",
                        "Destination": ext_store.to_string_lossy()
                    }
                ]
            }),
        );
        let ext_mock = start_mock_boot_docker(&ext_sock, ext_initial);
        let ext_env = SlotEnv::empty()
            .with("VM2API_CONTAINER_NAME", "vm2api-ext")
            .with("KIN_SHARED_STORE_DIR", &ext_store.to_string_lossy());
        let (slots_ext_ok, _) = build_local_slots(&root, ext_env, &ext_sock);
        let ext_vm_id = "slot-ext-ok";
        seed_container_computer(&root, ext_vm_id, "21cf003wus-945ea6");
        let mut vm_ext_ok = crag_debian13_docker_vm(ext_vm_id);
        let res_ext_ok = slots_ext_ok.start(&mut vm_ext_ok, false).await;
        assert_eq!(
            res_ext_ok["ok"], true,
            "external bind-mounted KIN_SHARED_STORE_DIR must succeed: {res_ext_ok}"
        );
        let ext_bodies = ext_mock.created_bodies.lock().unwrap().clone();
        let ext_store_mount = find_mount(&ext_bodies[0], "/opt/kin/store")
            .expect("external KIN_SHARED_STORE_DIR must mount /opt/kin/store");
        assert_eq!(
            ext_store_mount["Source"], "/host-ext/shared-store",
            "external KIN_SHARED_STORE_DIR must translate to its host bind source"
        );
        let _ = std::fs::remove_dir_all(&ext_store);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn container_slot_on_an_ipv6_exit_starts_and_reloads_only_while_ipv6_is_on() {
        let root = uniq_temp_dir("ipv6-exit");
        let vm_id = "slot-v6";
        seed_container_computer(&root, vm_id, "21cf003wus-945ea0");
        let sock = root.join("d.sock");
        let mock = start_mock_boot_docker(&sock, HashMap::new());
        let (mut slots, _host) = build_local_slots(&root, SlotEnv::empty(), &sock);
        let ipv6 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let switch = ipv6.clone();
        slots.egress = Arc::new(crate::cp_wire::egress::EgressHost {
            engine: slots.engine.clone(),
            exec: None,
            pool_config: Some(Arc::new(move || {
                let on = switch.load(Ordering::SeqCst);
                Box::pin(async move {
                    Some(vm2_slot::jscompat_local::json::JsObject::new().with("ipv6_enabled", on))
                })
            })),
        });
        let mut vm = crag_debian13_docker_vm(vm_id);
        vm["proxy"]["host"] = json!("2001:db8::1");

        let refused = slots.start(&mut vm, false).await;
        assert_eq!(refused["error"], "ipv6_disabled", "{refused}");
        assert!(mock.created_bodies.lock().unwrap().is_empty());

        ipv6.store(true, Ordering::SeqCst);
        let started = slots.start(&mut vm, false).await;
        assert_eq!(started["action"], "created", "{started}");
        let paths = vm2_slot::naming::slot_paths(
            &root.to_string_lossy(),
            vm_id,
            &from_serde(&vm),
            &SlotEnv::empty(),
        );
        std::fs::create_dir_all(Path::new(&paths.kernel_socket).parent().unwrap()).unwrap();
        std::fs::write(&paths.kernel_socket, b"").unwrap();
        let reloaded = slots.reload(&mut vm).await;
        assert_eq!(reloaded["action"], "reloaded", "{reloaded}");

        ipv6.store(false, Ordering::SeqCst);
        let refused = slots.reload(&mut vm).await;
        assert_eq!(refused["error"], "ipv6_disabled", "{refused}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn worker_files_keep_vsock_port_for_local_kvm_start_and_reload() {
        let root = uniq_temp_dir("worker-vsock");
        let (slots, host) = build_local_slots(&root, SlotEnv::empty(), &root.join("d.sock"));
        host.dev_kvm.store(true, Ordering::SeqCst);
        let mut vm = crag_debian13_docker_vm("slot-vsock");
        vm["runtime_type"] = json!("kvm");
        vm["runtime"] = json!({ "type": "kvm", "accel": "kvm" });
        let config = root.join("vms/slot-vsock/run/kernel.json");
        for accel in [Some("kvm"), None] {
            slots
                .worker_files(&vm, &host.routing(), accel, None, true, false)
                .unwrap();
            let kernel: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
            assert_eq!(kernel["listen_vsock_port"], 7070);
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
