//! The slot desktop companion (`src/lib/vm/slot-desktop.mjs` :1-338): vm2-panel's
//! [`DesktopConsole`] plus the P6 status / toggle calls (`slotDesktopStatus`,
//! `setSlotDesktopEnabled`). The companion shares the slot's network namespace
//! (`NetworkMode: container:<slot id>`) — it leaves through exactly the slot's exit and never
//! changes it. RFB goes over `socat STDIO UNIX-CONNECT:<sock>` exec; nothing listens on TCP.

use crate::BoxFut;
use crate::host::{DockerHosts, SlotDocker};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::watch;
use vm2_panel::ws::console::{DesktopConsole, DesktopSlot, Refusal, TtySession};

pub const DESKTOP_SOCKET: &str = "/tmp/kin-desktop/vnc.sock";
const DESKTOP_PIDS: i64 = 1024;
const OWNERSHIP_GRACE_MS: f64 = 15.0 * 60_000.0;

/// The process-level desktop settings (`KIN_DESKTOP_IMAGE` / `_MEMORY` / `_GEOMETRY`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopConfig {
    pub image: String,
    pub memory: i64,
    pub geometry: String,
}

/// `parseBytes(raw, dflt)`.
pub fn parse_bytes(raw: Option<&str>, dflt: i64) -> i64 {
    let s = raw.unwrap_or("").trim();
    let (num, unit) = match s.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => (&s[..i], &s[i..]),
        None => (s, ""),
    };
    if num.is_empty() {
        return dflt;
    }
    let mult: i64 = match unit.to_ascii_lowercase().as_str() {
        "" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => return dflt,
    };
    num.parse::<i64>()
        .ok()
        .and_then(|n| n.checked_mul(mult))
        .unwrap_or(dflt)
}

impl DesktopConfig {
    /// From the environment (`OS_REGISTRY` = vm2-slot's `os_registry`).
    pub fn from_env(env: &vm2_slot::env::SlotEnv, get: impl Fn(&str) -> Option<String>) -> Self {
        let image = get("KIN_DESKTOP_IMAGE")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                format!(
                    "{}/kin-desktop:debian-12",
                    vm2_slot::naming::os_registry(env)
                )
            });
        let memory = parse_bytes(get("KIN_DESKTOP_MEMORY").as_deref(), 1536 << 20);
        let g = get("KIN_DESKTOP_GEOMETRY").unwrap_or_default();
        let geometry = if valid_geometry(&g) {
            g
        } else {
            "1600x900x24".into()
        };
        Self {
            image,
            memory,
            geometry,
        }
    }
}

/// `/^\d{3,4}x\d{3,4}x(16|24)$/`.
fn valid_geometry(g: &str) -> bool {
    let p: Vec<&str> = g.split('x').collect();
    p.len() == 3
        && [p[0], p[1]]
            .iter()
            .all(|d| (3..=4).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit()))
        && (p[2] == "16" || p[2] == "24")
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// `Date.parse(x) || 0` for the ISO strings Docker and the records carry.
fn date_ms(v: &str) -> f64 {
    vm2_gemini_admin::jsv::date_parse(v).unwrap_or(0.0)
}

/// `desktopNames(vm)`.
pub fn desktop_names(vm: &Value) -> (String, String, String) {
    let slot = vm
        .get("runtime")
        .and_then(|r| r.get("container"))
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| vm2_slot::naming::container_name(s(vm, "id")));
    (
        slot.clone(),
        format!("{slot}-desktop"),
        format!("{slot}-desktop-home"),
    )
}

/// `desktopContainerBody(vm, { slotId, image })`.
pub fn desktop_container_body(vm: &Value, slot_id: &str, cfg: &DesktopConfig) -> Value {
    let (_, _, volume) = desktop_names(vm);
    let tz = vm2_core::routing::tz::valid_timezone_str(s(vm, "timezone"));
    let tz = if tz.is_empty() { "UTC".to_owned() } else { tz };
    let locale = vm
        .get("locale")
        .filter(|v| vm2_gemini_admin::jsv::truthy(v))
        .map(vm2_gemini_admin::jsv::to_js_string)
        .unwrap_or_else(|| "en_US.UTF-8".into());
    json!({
        "Image": cfg.image,
        "Env": [
            format!("TZ={tz}"),
            format!("LANG={locale}"),
            format!("KIN_DESKTOP_GEOMETRY={}", cfg.geometry),
            format!("KIN_DESKTOP_SOCKET={DESKTOP_SOCKET}"),
        ],
        "Labels": { "kin.companion": "desktop", "kin.companion.vm": vm2_gemini_admin::jsv::to_js_string(vm.get("id").unwrap_or(&Value::Null)) },
        "HostConfig": {
            "NetworkMode": format!("container:{slot_id}"),
            "ReadonlyRootfs": true,
            "Tmpfs": { "/tmp": "rw,nosuid,nodev,size=512m" },
            "Mounts": [{ "Type": "volume", "Source": volume, "Target": "/home/desktop" }],
            "CapDrop": ["ALL"],
            "SecurityOpt": ["no-new-privileges"],
            "Memory": cfg.memory,
            "MemorySwap": cfg.memory,
            "PidsLimit": DESKTOP_PIDS,
            "ShmSize": 256 << 20,
            "RestartPolicy": { "Name": "no" },
        },
    })
}

/// `volumeOwnership(vm, volume)`.
pub fn volume_ownership(vm: &Value, volume: Option<&Value>) -> &'static str {
    let Some(volume) = volume else {
        return "fresh";
    };
    let label = |k: &str| {
        volume
            .get("Labels")
            .and_then(|l| l.get(k))
            .map(vm2_gemini_admin::jsv::to_js_string)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let owner = label("kin.companion.vm");
    let vm_id = vm2_gemini_admin::jsv::to_js_string(vm.get("id").unwrap_or(&Value::Null));
    if !owner.is_empty() && owner != vm_id {
        return "inherited";
    }
    let owner_created = label("kin.companion.vm.created_at");
    let slot_created_at = vm
        .get("created_at")
        .map(vm2_gemini_admin::jsv::to_js_string)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !owner.is_empty() && !owner_created.is_empty() && !slot_created_at.is_empty() {
        return if owner_created == slot_created_at {
            "own"
        } else {
            "inherited"
        };
    }
    let slot_created = date_ms(&slot_created_at);
    let volume_created = date_ms(s(volume, "CreatedAt"));
    if slot_created == 0.0 || volume_created == 0.0 {
        return "own";
    }
    if volume_created < slot_created - OWNERSHIP_GRACE_MS {
        "inherited"
    } else {
        "own"
    }
}

/// `desktopAction(slot, companion, image, imageId)`.
pub fn desktop_action(
    slot: &Value,
    companion: Option<&Value>,
    image: &str,
    image_id: Option<&str>,
) -> &'static str {
    let Some(c) = companion else { return "create" };
    let net = c
        .get("HostConfig")
        .and_then(|h| h.get("NetworkMode"))
        .and_then(Value::as_str);
    let cfg_image = c
        .get("Config")
        .and_then(|h| h.get("Image"))
        .and_then(Value::as_str);
    if net != Some(&format!("container:{}", s(slot, "Id")))
        || cfg_image != Some(image)
        || image_id
            .is_some_and(|id| !id.is_empty() && c.get("Image").and_then(Value::as_str) != Some(id))
    {
        return "recreate";
    }
    let running = c
        .get("State")
        .and_then(|st| st.get("Running"))
        .is_some_and(vm2_gemini_admin::jsv::truthy);
    if !running {
        return "start";
    }
    let started = |v: &Value| {
        date_ms(
            v.get("State")
                .and_then(|st| st.get("StartedAt"))
                .and_then(Value::as_str)
                .unwrap_or(""),
        )
    };
    if started(c) < started(slot) {
        "restart"
    } else {
        "ok"
    }
}

/// `desktopUnsupported(vm)` → the refusal, `None` = supported.
pub fn desktop_unsupported(vm: Option<&Value>, native: bool) -> Option<Refusal> {
    let Some(vm) = vm else {
        return DesktopSlot::Missing.unsupported();
    };
    let js = vm2_slot::json_bridge::from_serde(vm);
    if vm2_slot::kind::is_codex_vm(&js) {
        return DesktopSlot::NoContainer.unsupported();
    }
    if vm2_slot::kind::is_kvm_runtime(&js) {
        return DesktopSlot::Kvm.unsupported();
    }
    if native {
        return DesktopSlot::NativeNode.unsupported();
    }
    None
}

/// `ensureSlotDesktop` result (`{ ok, status?, code?, message?, action?, container?, volume? }`).
pub type Ensured = Result<Value, Refusal>;

/// Slot record reads / writes the desktop needs.
pub trait DesktopRecords: Send + Sync {
    /// `getVm(projectRoot, id)`.
    fn get(&self, id: &str) -> Option<Value>;
    /// `patchVmRecord(projectRoot, id, { desktop })` → the written record.
    fn patch_desktop<'a>(&'a self, id: &'a str, desktop: Value) -> BoxFut<'a, Option<Value>>;
    /// `slotHost(vm).native` (macOS native nodes; never in vm2d).
    fn native(&self, _vm: &Value) -> bool {
        false
    }
}

/// The production desktop backend.
pub struct SlotDesktop {
    pub records: Arc<dyn DesktopRecords>,
    pub docker: Arc<dyn DockerHosts>,
    pub config: DesktopConfig,
    /// `singleFlight` per companion.
    inflight: Mutex<HashMap<String, watch::Receiver<Option<Ensured>>>>,
}

impl SlotDesktop {
    pub fn new(
        records: Arc<dyn DesktopRecords>,
        docker: Arc<dyn DockerHosts>,
        config: DesktopConfig,
    ) -> Self {
        Self {
            records,
            docker,
            config,
            inflight: Mutex::new(HashMap::new()),
        }
    }

    fn refusal(status: u16, code: &str, message: &str) -> Refusal {
        Refusal::new(status, code, message)
    }

    /// `ensureSlotDesktop(vm)`: concurrent calls per companion share one run.
    pub async fn ensure_vm(&self, vm: &Value) -> Ensured {
        if let Some(r) = desktop_unsupported(Some(vm), self.records.native(vm)) {
            return Err(r);
        }
        let node = crate::host::node_id(vm).unwrap_or_else(|| "local".into());
        let key = format!("{node}:{}", desktop_names(vm).1);
        let (mut rx, leader) = {
            let mut m = self.inflight.lock();
            match m.get(&key) {
                Some(rx) => (rx.clone(), None),
                None => {
                    let (tx, rx) = watch::channel(None);
                    m.insert(key.clone(), rx.clone());
                    (rx, Some(tx))
                }
            }
        };
        if let Some(tx) = leader {
            let out = self.ensure_once(vm).await;
            self.inflight.lock().remove(&key);
            let _ = tx.send(Some(out.clone()));
            return out;
        }
        loop {
            if let Some(v) = rx.borrow().clone() {
                return v;
            }
            if rx.changed().await.is_err() {
                return rx.borrow().clone().unwrap_or_else(|| {
                    Err(Self::refusal(
                        502,
                        "desktop_start_failed",
                        "desktop run aborted",
                    ))
                });
            }
        }
    }

    async fn ensure_once(&self, vm: &Value) -> Ensured {
        let c = self
            .docker
            .docker_for(vm)
            .await
            .map_err(|m| Self::refusal(502, "desktop_start_failed", &m))?;
        let thrown = |e: vm2_slot::docker_engine::EngineError| {
            Self::refusal(502, "desktop_start_failed", &e.message)
        };
        let (slot_name, container, volume) = desktop_names(vm);
        let slot = c.inspect_container(&slot_name).await.map_err(thrown)?;
        let running = slot
            .as_ref()
            .and_then(|s| s.get("State"))
            .and_then(|st| st.get("Running"))
            .is_some_and(vm2_gemini_admin::jsv::truthy);
        let Some(slot) = slot.filter(|_| running) else {
            return Err(Self::refusal(
                409,
                "slot_not_running",
                "槽位容器未运行，先启动槽位",
            ));
        };
        let companion = c.inspect_container(&container).await.map_err(thrown)?;
        let image_id = match &companion {
            Some(_) => c
                .image_id_or_null(&self.config.image)
                .await
                .map_err(thrown)?,
            None => None,
        };
        let action = desktop_action(
            &slot,
            companion.as_ref(),
            &self.config.image,
            image_id.as_deref(),
        );
        if action == "recreate" {
            c.remove_container(&container).await.map_err(thrown)?;
        }
        if action == "create" || action == "recreate" {
            let dropped = drop_inherited_volume(&c, vm, &volume).await;
            let mut labels = Map::new();
            labels.insert("kin.companion".into(), json!("desktop"));
            labels.insert(
                "kin.companion.vm".into(),
                json!(vm2_gemini_admin::jsv::to_js_string(
                    vm.get("id").unwrap_or(&Value::Null)
                )),
            );
            if let Some(ca) = vm
                .get("created_at")
                .filter(|v| vm2_gemini_admin::jsv::truthy(v))
            {
                labels.insert(
                    "kin.companion.vm.created_at".into(),
                    json!(vm2_gemini_admin::jsv::to_js_string(ca)),
                );
            }
            let _ = c.ensure_volume(&volume, &Value::Object(labels)).await;
            ensure_image(&c, &self.config.image).await.map_err(thrown)?;
            let body = desktop_container_body(vm, s(&slot, "Id"), &self.config);
            c.create_container(&container, &body)
                .await
                .map_err(thrown)?;
            c.container_action(&container, "start", None)
                .await
                .map_err(thrown)?;
            return Ok(json!({
                "ok": true, "action": action, "container": container,
                "volume": if dropped { "inherited_removed" } else { "fresh" },
            }));
        } else if action == "start" {
            c.container_action(&container, "start", None)
                .await
                .map_err(thrown)?;
        } else if action == "restart" {
            c.container_action(&container, "restart", Some(5))
                .await
                .map_err(thrown)?;
        }
        Ok(json!({ "ok": true, "action": action, "container": container }))
    }

    /// `stopSlotDesktop(vm)`: the companion goes, the profile volume stays.
    pub async fn stop_vm(&self, vm: &Value) -> Result<Value, String> {
        if desktop_unsupported(Some(vm), self.records.native(vm)).is_some() {
            return Ok(json!({ "ok": true, "skipped": true }));
        }
        let c = self.docker.docker_for(vm).await?;
        let (_, container, _) = desktop_names(vm);
        if c.inspect_container(&container)
            .await
            .map_err(|e| e.message)?
            .is_some()
        {
            c.remove_container(&container)
                .await
                .map_err(|e| e.message)?;
        }
        Ok(json!({ "ok": true }))
    }

    /// `destroySlotDesktop(vm)` (slot reset / delete): companion and browser profile.
    pub async fn destroy_vm(&self, vm: &Value) -> Result<Value, String> {
        if desktop_unsupported(Some(vm), self.records.native(vm)).is_some() {
            return Ok(json!({ "ok": true, "skipped": true }));
        }
        self.stop_vm(vm).await?;
        let c = self.docker.docker_for(vm).await?;
        let (_, _, volume) = desktop_names(vm);
        c.remove_volume(&volume).await.map_err(|e| e.message)?;
        Ok(json!({ "ok": true }))
    }

    /// `slotDesktopStatus(vm)` → `Err(message)` when it threw.
    pub async fn status(&self, vm: &Value) -> Result<Value, String> {
        let unsupported = desktop_unsupported(Some(vm), self.records.native(vm));
        let enabled = vm.get("desktop").and_then(|d| d.get("enabled")) == Some(&Value::Bool(true));
        let mut base = json!({
            "enabled": enabled,
            "supported": unsupported.is_none(),
            "image": self.config.image,
        });
        if let Some(u) = unsupported {
            base["state"] = json!("unsupported");
            base["reason"] = json!(u.code);
            return Ok(base);
        }
        let c = self.docker.docker_for(vm).await?;
        let (slot_name, container, _) = desktop_names(vm);
        let (slot, companion) = tokio::join!(
            c.inspect_container(&slot_name),
            c.inspect_container(&container)
        );
        let slot = slot.map_err(|e| e.message)?;
        let companion = companion.map_err(|e| e.message)?;
        let mut state = "absent";
        if let Some(comp) = &companion {
            let running = slot
                .as_ref()
                .and_then(|s| s.get("State"))
                .and_then(|st| st.get("Running"))
                .is_some_and(vm2_gemini_admin::jsv::truthy);
            state = if running
                && desktop_action(slot.as_ref().unwrap(), Some(comp), &self.config.image, None)
                    == "ok"
            {
                "running"
            } else {
                "stale"
            };
        }
        base["state"] = json!(state);
        base["container"] = json!(container);
        Ok(base)
    }

    /// `setSlotDesktopEnabled(projectRoot, id, enabled)`.
    pub async fn set_enabled(&self, id: &str, enabled: bool) -> Value {
        let vm = self.records.get(id);
        if let Some(r) = desktop_unsupported(
            vm.as_ref(),
            vm.as_ref().is_some_and(|v| self.records.native(v)),
        ) {
            return json!({ "ok": false, "status": r.status, "code": r.code, "message": r.message });
        }
        let mut desktop = match vm.as_ref().and_then(|v| v.get("desktop")) {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        desktop.insert("enabled".into(), json!(enabled));
        let Some(next) = self.records.patch_desktop(id, Value::Object(desktop)).await else {
            return json!({ "ok": false, "status": 404, "code": "vm_not_found", "message": "vm not found" });
        };
        if !enabled {
            return match self.stop_vm(&next).await {
                Ok(_) => json!({ "ok": true, "enabled": false, "state": "absent" }),
                Err(m) => {
                    json!({ "ok": false, "status": 502, "code": "desktop_stop_failed", "message": m })
                }
            };
        }
        match self.ensure_vm(&next).await {
            Ok(_) => json!({ "ok": true, "enabled": true, "state": "running" }),
            Err(r) if r.code == "slot_not_running" => {
                json!({ "ok": true, "enabled": true, "state": "pending_slot_start" })
            }
            Err(r) => {
                json!({ "ok": false, "status": r.status, "code": r.code, "message": r.message })
            }
        }
    }
}

/// `ensureImage(connect, ref)`.
async fn ensure_image(
    c: &SlotDocker,
    image: &str,
) -> Result<(), vm2_slot::docker_engine::EngineError> {
    if c.image_id_or_null(image).await?.is_some() {
        return Ok(());
    }
    c.pull_image(image).await?;
    if c.image_id_or_null(image).await?.is_none() {
        return Err(vm2_slot::docker_engine::EngineError {
            status: 502,
            code: "docker_pull_failed",
            message: format!("节点拉取后仍没有镜像 {image}"),
            http_status: None,
        });
    }
    Ok(())
}

/// `dropInheritedVolume(vm, volume, connect)` → removed.
async fn drop_inherited_volume(c: &SlotDocker, vm: &Value, volume: &str) -> bool {
    let Ok(existing) = c.inspect_volume(volume).await else {
        return false;
    };
    if volume_ownership(vm, existing.as_ref()) != "inherited" {
        return false;
    }
    match c.remove_volume(volume).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(vm = %s(vm, "id"), error = %e.message, "[slot-desktop] inherited volume removal failed");
            false
        }
    }
}

/// `utf16 slice(0, 240)` of a thrown message.
fn cut240(m: &str) -> String {
    let u: Vec<u16> = m.encode_utf16().take(240).collect();
    String::from_utf16_lossy(&u)
}

#[async_trait]
impl DesktopConsole for SlotDesktop {
    fn slot(&self, vm_id: &str) -> DesktopSlot {
        let Some(vm) = self.records.get(vm_id) else {
            return DesktopSlot::Missing;
        };
        let js = vm2_slot::json_bridge::from_serde(&vm);
        if vm2_slot::kind::is_codex_vm(&js) {
            return DesktopSlot::NoContainer;
        }
        if vm2_slot::kind::is_kvm_runtime(&js) {
            return DesktopSlot::Kvm;
        }
        if self.records.native(&vm) {
            return DesktopSlot::NativeNode;
        }
        DesktopSlot::Ok {
            enabled: vm.get("desktop").and_then(|d| d.get("enabled")) == Some(&Value::Bool(true)),
        }
    }

    async fn ensure(&self, vm_id: &str) -> Result<(), Refusal> {
        let Some(vm) = self.records.get(vm_id) else {
            return Err(Refusal::new(404, "vm_not_found", "vm not found"));
        };
        match self.ensure_vm(&vm).await {
            Ok(_) => Ok(()),
            Err(r) if r.code == "desktop_start_failed" => Err(Refusal::new(
                502,
                "desktop_start_failed",
                cut240(&r.message),
            )),
            Err(r) => Err(r),
        }
    }

    async fn open_rfb(&self, vm_id: &str) -> Result<TtySession, String> {
        let vm = self
            .records
            .get(vm_id)
            .ok_or_else(|| "vm not found".to_owned())?;
        let c = self.docker.docker_for(&vm).await?;
        let (_, container, _) = desktop_names(&vm);
        let cmd = vec![
            "socat".to_owned(),
            "STDIO".into(),
            format!("UNIX-CONNECT:{DESKTOP_SOCKET}"),
        ];
        let pipe = c
            .open_stream(&container, &cmd, &[], "")
            .await
            .map_err(|e| e.message)?;
        Ok(TtySession {
            exec_id: pipe.exec_id,
            output: pipe.output,
            input: pipe.input,
        })
    }
}
