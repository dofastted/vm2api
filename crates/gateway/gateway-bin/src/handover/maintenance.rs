use super::{InflightCounter, InflightGuard};
use crate::{RouteClass, RouteOwnership, foreign_load::LiveLoad};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, body::Body};
use http_body_util::BodyExt;
use parking_lot::Mutex;
use scheduler_core::SchedulerEngine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use tokio::time::Instant;
use vm2_panel::handlers::release::UpgradeMaintenance;
use vm2_slot::env::SlotEnv;

const DEFAULT_MESSAGE: &str = "系统正在升级，请 10 分钟后重试";
const DRAIN: Duration = Duration::from_secs(120);
const RECOVERY: Duration = Duration::from_secs(1800);

#[derive(Serialize, Deserialize)]
struct Lease {
    owner: String,
    previous: String,
    target: String,
    baseline: String,
    message: String,
    expires: u64,
}

#[derive(Default)]
struct Admission {
    message: String,
    until: Option<Instant>,
    lease_deadline: Option<Instant>,
    owner: Option<String>,
    timeout_slots: Option<Vec<String>>,
}

impl Admission {
    fn lease_expired(&self) -> bool {
        self.lease_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    fn active(&mut self) -> bool {
        if self.until.is_some_and(|end| Instant::now() >= end) {
            self.until = None;
            self.owner = None;
        }
        self.until.is_some() || self.owner.is_some()
    }

    fn message(&self) -> &str {
        if self.message.is_empty() {
            DEFAULT_MESSAGE
        } else {
            &self.message
        }
    }
}

pub struct Maintenance {
    requests: Arc<InflightCounter>,
    admission: Mutex<Admission>,
    commands: tokio::sync::Mutex<()>,
    file: PathBuf,
    engine: Arc<SchedulerEngine>,
    routes: Arc<RouteOwnership>,
    bluegreen: bool,
    recovery: watch::Sender<Option<(Instant, Arc<Lease>)>>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Maintenance {
    pub fn open(
        data: &Path,
        engine: Arc<SchedulerEngine>,
        routes: Arc<RouteOwnership>,
        bluegreen: bool,
    ) -> std::io::Result<Self> {
        let mut gate = Self {
            file: data.join("panel-upgrade.json"),
            engine,
            routes,
            bluegreen,
            requests: Arc::default(),
            admission: Mutex::default(),
            commands: tokio::sync::Mutex::default(),
            recovery: watch::channel(None).0,
        };
        if !bluegreen {
            match std::fs::read(&gate.file) {
                Ok(bytes) => {
                    let state = gate.admission.get_mut();
                    let Ok(lease) = serde_json::from_slice::<Lease>(&bytes) else {
                        tracing::error!(
                            "invalid panel upgrade record; administrator confirmation required to restore model traffic"
                        );
                        state.owner = Some(String::new());
                        state.lease_deadline = Some(Instant::now());
                        return Ok(gate);
                    };
                    let deadline = Instant::now()
                        + Duration::from_secs(lease.expires.saturating_sub(now())).min(RECOVERY);
                    state.message = lease.message.clone();
                    state.owner = Some(lease.owner.clone());
                    state.lease_deadline = Some(deadline);
                    gate.recovery
                        .send_replace(Some((deadline, Arc::new(lease))));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(gate)
    }

    pub fn start_recovery(self: &Arc<Self>, env: SlotEnv) {
        let mut leases = self.recovery.subscribe();
        let gate = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let current = leases.borrow_and_update().clone();
                let verify = async {
                    let Some((deadline, lease)) = current else {
                        return std::future::pending().await;
                    };
                    tokio::time::sleep_until(deadline).await;
                    loop {
                        if crate::cli_ops::upgrade_probe::verify_recovery(
                            &env,
                            &lease.previous,
                            &lease.target,
                            &lease.baseline,
                        )
                        .await
                        .is_ok()
                        {
                            return lease;
                        }
                        tracing::warn!("upgrade recovery not verified; keeping maintenance active");
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    }
                };
                tokio::select! {
                    biased;
                    changed = leases.changed() => if changed.is_err() { break; },
                    lease = verify => {
                        let Some(gate) = gate.upgrade() else { break; };
                        if gate.command("resume", &json!({"owner":lease.owner})).await.is_err() {
                            tracing::warn!("could not release verified upgrade maintenance");
                            tokio::time::sleep(Duration::from_secs(60)).await;
                        }
                    }
                }
            }
        });
    }

    pub fn wrap(self: Arc<Self>, router: Router) -> Router {
        router.layer(axum::middleware::from_fn_with_state(self, ingress))
    }

    pub(crate) fn admit(&self) -> Result<InflightGuard, String> {
        let mut state = self.admission.lock();
        if state.active() {
            return Err(state.message().to_owned());
        }
        Ok(self.requests.track())
    }

    fn model_request(&self, req: &Request) -> bool {
        let path = req.uri().path();
        if req.method() == Method::OPTIONS || vm2_panel::is_panel_path(path) {
            return false;
        }
        if path.starts_with("/v1/")
            || path.starts_with("/v1beta/")
            || path.starts_with("/google-ai-plan/")
            || path.starts_with("/models/")
            || path.starts_with("/responses/")
        {
            return !matches!(
                path,
                "/v1/meta" | "/v1/me/usage" | "/v1/me/quota" | "/v1/usage"
            );
        }
        let manifest = self.routes.manifest();
        if let RouteClass::Registered(i) = manifest.classify(req.method().as_str(), path) {
            return manifest.entries()[i].group == "inference";
        }
        crate::proxy::is_agent_sessions_request(req.method(), req.uri())
    }

    fn busy(&self) -> Vec<String> {
        LiveLoad::from_scheduler_engine(&self.engine)
            .vms
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    async fn drain(&self, owner: &str, input: &Value) -> Result<(), &'static str> {
        if self.bluegreen {
            return Err("蓝绿部署请使用 bg-deploy.sh");
        }
        let tag = |key: &str| {
            input[key]
                .as_str()
                .filter(|s| vm2_panel::handlers::release::is_release_tag(s))
                .map(str::to_owned)
                .ok_or("升级版本无效")
        };
        let previous = tag("previous")?;
        let target = tag("target")?;
        let baseline = input["baseline"]
            .as_str()
            .filter(|s| serde_json::from_str::<Vec<String>>(s).is_ok())
            .ok_or("缺少健康槽位快照")?;
        let deadline = Instant::now() + DRAIN;
        {
            let mut state = self.admission.lock();
            state.until = Some(deadline + Duration::from_secs(5));
            state.owner = Some(owner.to_owned());
            state.timeout_slots = None;
        }
        self.requests.wait(DRAIN).await;
        loop {
            let busy = self.busy();
            if Instant::now() >= deadline {
                let mut state = self.admission.lock();
                state.until = None;
                state.owner = None;
                state.timeout_slots = Some(busy);
                return Err("排空超时，已取消升级并恢复放行");
            }
            if busy.is_empty() && self.requests.count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let lease = Lease {
            owner: owner.to_owned(),
            previous,
            target,
            baseline: baseline.to_owned(),
            message: self.admission.lock().message.clone(),
            expires: now() + RECOVERY.as_secs(),
        };
        let tmp = self
            .file
            .with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let result = async {
            let mut file = tokio::fs::File::create_new(&tmp).await?;
            file.write_all(&serde_json::to_vec(&lease)?).await?;
            file.sync_all().await?;
            tokio::fs::rename(&tmp, &self.file).await
        }
        .await;
        if result.is_err()
            && let Err(e) = tokio::fs::remove_file(tmp).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("could not remove incomplete maintenance state");
        }
        let mut state = self.admission.lock();
        if result.is_err() {
            state.owner = None;
            state.until = None;
            return Err("无法保存维护状态，升级已取消");
        }
        let deadline = Instant::now() + RECOVERY;
        state.until = None;
        state.lease_deadline = Some(deadline);
        self.recovery
            .send_replace(Some((deadline, Arc::new(lease))));
        Ok(())
    }
}

#[async_trait::async_trait]
impl UpgradeMaintenance for Maintenance {
    fn status(&self) -> Value {
        let busy = self.busy();
        let mut state = self.admission.lock();
        let mode = if !state.active() {
            "off"
        } else if state.owner.is_some() {
            "upgrade"
        } else {
            "manual"
        };
        json!({"mode":mode, "message":state.message(), "in_flight":self.requests.count(),
            "busy_slots":state.timeout_slots.as_ref().unwrap_or(&busy), "timed_out":state.timeout_slots.is_some(),
            "bluegreen":self.bluegreen, "lease_expired":state.lease_expired()})
    }

    async fn command(&self, action: &str, input: &Value) -> Result<(), &'static str> {
        let _command = self
            .commands
            .try_lock()
            .map_err(|_| "正在排空，请等待完成")?;
        let owner = input["owner"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128);
        {
            let mut state = self.admission.lock();
            if state.active()
                && state.owner.is_some()
                && !matches!(action, "resume" | "force_resume")
            {
                return Err("升级仍在验证，不能更改维护状态");
            }
            match action {
                "prepare" | "enable" => {
                    if self.bluegreen && action == "prepare" {
                        return Err("蓝绿部署请使用 bg-deploy.sh");
                    }
                    if let Some(message) = input["message"].as_str() {
                        if message.chars().count() > 200 {
                            return Err("提示最多 200 个字符");
                        }
                        state.message = message.trim().to_owned();
                    }
                    if action == "enable" {
                        state.until = Some(Instant::now() + Duration::from_secs(600));
                    }
                    state.timeout_slots = None;
                    return Ok(());
                }
                "disable" => {
                    state.until = None;
                    return Ok(());
                }
                "resume" if owner.is_some() && state.owner.as_deref() == owner => {}
                "force_resume" if state.owner.is_some() && input["force_confirm"] == true => {
                    match input["helper_state"].as_str() {
                        Some("running") => return Err("升级助手仍在运行，不能强制恢复"),
                        Some("failed" | "succeeded") => {}
                        _ if state.lease_expired() => {}
                        _ => return Err("升级助手状态未知，维护租约尚未到期"),
                    }
                }
                "drain" if owner.is_some() => {}
                _ => return Err("无效的维护操作或升级任务已失效"),
            }
        }
        if action == "drain" {
            return self.drain(owner.ok_or("缺少任务标识")?, input).await;
        }
        if let Err(error) = tokio::fs::remove_file(&self.file).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err("无法清除升级维护状态");
        }
        if action == "force_resume" {
            tracing::warn!(
                "administrator forced model traffic to resume without automatic upgrade verification"
            );
        }
        let mut state = self.admission.lock();
        state.owner = None;
        state.until = None;
        state.lease_deadline = None;
        self.recovery.send_replace(None);
        Ok(())
    }
}

async fn ingress(State(gate): State<Arc<Maintenance>>, mut req: Request, next: Next) -> Response {
    if matches!(req.uri().path(), "/api/panel/version" | "/api/panel/update") {
        req.extensions_mut()
            .insert(gate as Arc<dyn UpgradeMaintenance>);
        return next.run(req).await;
    }
    if !gate.model_request(&req) {
        return next.run(req).await;
    }
    let guard = match gate.admit() {
        Ok(guard) => guard,
        Err(message) => return (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                (header::RETRY_AFTER, "600"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            Json(
                json!({"error":{"type":"overloaded_error","code":"maintenance","message":message}}),
            ),
        )
            .into_response(),
    };
    if req.method() == Method::GET && req.headers().contains_key(header::UPGRADE) {
        req.extensions_mut().insert(gate);
        req.extensions_mut().insert(Arc::new(guard));
        return next.run(req).await;
    }
    next.run(req).await.map(|body| {
        Body::new(body.map_frame(move |frame| {
            let _hold = &guard;
            frame
        }))
    })
}
