//! Keeps the host's maintenance bundle and runtime scripts at this control plane's release.
//!
//! The host action `sync_host` takes a version and nothing else. The version always comes from
//! here, never from a browser. A host without the action does not report `host_sync` in its
//! status; nothing is sent to it and the panel asks for one last manual sync.

use super::error::GeminiError;
use super::maintenance::{
    HOST_BUNDLE_OUTDATED, LATEST_HOST_BUNDLE_CHANGE, MIN_HOST_BUNDLE_VERSION, MaintenanceOp,
    PanelAnswer, compare_release_version, error_answer, host_bundle_verdict,
    normalize_release_version, ok, snapshot_view, valid_job_request,
};
use crate::panel::{Clock, MaintenanceApi};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Duration;

const SYNC_ACTION: &str = "sync_host";
const UPDATE_ACTION: &str = "update_native";
const BUSY: &str = "gemini_maintenance_busy";
/// Automatic attempts per release. The host counts the runs, so a restarted control plane does
/// not start over; a click in the panel is not limited.
const MAX_ATTEMPTS: u64 = 4;
const BACKOFF_SECONDS: [i64; 3] = [5 * 60, 30 * 60, 2 * 60 * 60];
const FOLLOW_EVERY: Duration = Duration::from_secs(2);
/// Longer than the host lets one sync run.
const FOLLOW_LIMIT_MS: i64 = 25 * 60 * 1000;
/// How long an unreachable daemon is taken for one that a running sync is restarting.
const RESTART_GRACE_MS: i64 = 120 * 1000;

#[derive(Default)]
struct Local {
    /// Requests the host refused or never answered; it keeps no record of those.
    refusals: u64,
    refused_at: i64,
    refusal_code: Option<String>,
    /// The CRAGGemini update that waits for a sync.
    queued: bool,
    queue_error: Option<String>,
    syncing_seen_at: Option<i64>,
}

pub struct HostSync {
    api: Arc<dyn MaintenanceApi>,
    /// The official release this process is, the only version it may ask for on its own.
    release: Option<String>,
    control_plane_version: Option<String>,
    minimum: &'static str,
    latest: &'static str,
    follow_every: Duration,
    clock: Clock,
    local: Mutex<Local>,
}

struct Assessment {
    state: &'static str,
    reason: Option<String>,
    target: Option<String>,
    /// Failed runs of this very step and seconds since the last one.
    failed: Option<(u64, i64)>,
}

fn backoff_seconds(failures: u64) -> i64 {
    let index = usize::try_from(failures.saturating_sub(1)).unwrap_or(usize::MAX);
    BACKOFF_SECONDS[index.min(BACKOFF_SECONDS.len() - 1)]
}

fn sync_running(status: &Value) -> bool {
    status["host_sync"]["last"]["status"] == "running"
}

impl HostSync {
    pub fn new(
        api: Arc<dyn MaintenanceApi>,
        release: Option<String>,
        control_plane_version: Option<String>,
        clock: Clock,
    ) -> Self {
        Self {
            api,
            release,
            control_plane_version,
            minimum: MIN_HOST_BUNDLE_VERSION,
            latest: LATEST_HOST_BUNDLE_CHANGE,
            follow_every: FOLLOW_EVERY,
            clock,
            local: Mutex::default(),
        }
    }

    /// What a host status (raw or as shown to the panel) calls for.
    fn assess(&self, status: &Value) -> Assessment {
        let plain = |state| Assessment {
            state,
            reason: None,
            target: None,
            failed: None,
        };
        let manual = |reason: &str| Assessment {
            reason: Some(reason.to_owned()),
            ..plain("manual")
        };
        let behind =
            host_bundle_verdict(status.get("host_bundle_version"), self.minimum, self.latest)
                .is_some();
        let sync = &status["host_sync"];
        if !sync.is_object() {
            return if behind {
                manual("gemini_host_sync_unsupported")
            } else {
                plain("current")
            };
        }
        if sync_running(status) {
            return plain("syncing");
        }
        if !behind && sync["runtime"] != "pending" {
            return plain("current");
        }
        if let Some(code) = sync["blocked"].as_str() {
            return manual(code);
        }
        let Some(own) = &self.release else {
            return manual("gemini_host_sync_unofficial_build");
        };
        // A host newer than this control plane keeps its bundle; only its runtime scripts may
        // still wait, and those come from that bundle.
        let target = match normalize_release_version(status.get("host_bundle_version")) {
            Some(host) if compare_release_version(&host, own) == Some(Ordering::Greater) => host,
            _ => own.clone(),
        };
        let last = &sync["last"];
        let mut out = plain(if behind { "pending" } else { "waiting_idle" });
        if last["status"] == "failed" && last["version"] == target.as_str() {
            out.state = "failed";
            out.reason = last["error_code"].as_str().map(str::to_owned);
            out.failed = Some((
                last["attempts"].as_u64().unwrap_or(MAX_ATTEMPTS),
                last["age_seconds"].as_i64().unwrap_or(0),
            ));
        }
        out.target = Some(target);
        out
    }

    /// Adds the verdict and this process's own state to the panel's maintenance answer.
    pub fn annotate(&self, body: &mut Value) {
        let now = (self.clock)();
        let Some(data) = body.get("data").filter(|d| d.is_object()) else {
            return;
        };
        let mut local = self.local.lock();
        if data["available"] != true {
            if local
                .syncing_seen_at
                .is_some_and(|at| now - at < RESTART_GRACE_MS)
            {
                body["data"]["host_syncing"] = Value::Bool(true);
            }
            return;
        }
        let verdict = self.assess(data);
        local.syncing_seen_at = (verdict.state == "syncing").then_some(now);
        let refused = local.refusals > 0 && verdict.target.is_some();
        let failures =
            verdict
                .failed
                .map_or(0, |(n, _)| n)
                .max(if refused { local.refusals } else { 0 });
        let (state, reason) = if refused && verdict.failed.is_none() {
            ("failed", local.refusal_code.clone())
        } else {
            (verdict.state, verdict.reason)
        };
        let sync = &data["host_sync"];
        let view = json!({
            "state": state,
            "reason": reason,
            "runtime": sync["runtime"],
            "stage": sync["last"]["stage"],
            "phase": sync["last"]["phase"],
            "gave_up": failures >= MAX_ATTEMPTS,
            "queued_update": local.queued,
            "queue_error": local.queue_error,
        });
        body["data"]["host_sync"] = view;
    }

    async fn status(&self) -> Result<Value, GeminiError> {
        self.api
            .call(MaintenanceOp::Status, Value::Object(Map::new()))
            .await
    }

    async fn submit(&self, target: &str) -> Result<Value, GeminiError> {
        let body = json!({"action": SYNC_ACTION, "version": target});
        let result = self.api.call(MaintenanceOp::Jobs, body).await;
        let mut local = self.local.lock();
        match &result {
            Ok(_) => local.refusals = 0,
            Err(error) if error.code == BUSY => {}
            Err(error) => {
                local.refusals += 1;
                local.refused_at = (self.clock)();
                local.refusal_code = Some(error.code.clone());
            }
        }
        result
    }

    /// The leader's periodic check. Sends one request when the host needs it, then waits for
    /// the outcome; failures back off and stop.
    pub async fn tick(&self) {
        if self.release.is_none() {
            return;
        }
        let Ok(status) = self.status().await else {
            return;
        };
        let verdict = self.assess(&status);
        let Some(target) = verdict.target else {
            return;
        };
        {
            let local = self.local.lock();
            let refused_for = ((self.clock)() - local.refused_at) / 1000;
            let failed = verdict.failed.unwrap_or((0, i64::MAX));
            let waiting = [failed, (local.refusals, refused_for)]
                .into_iter()
                .any(|(n, age)| n >= MAX_ATTEMPTS || (n > 0 && age < backoff_seconds(n)));
            if waiting || local.queued {
                return;
            }
        }
        match self.submit(&target).await {
            Ok(_) => tracing::info!(version = %target, "[gemini] host component sync requested"),
            Err(error) if error.code == BUSY => {}
            Err(error) => {
                tracing::warn!(version = %target, code = %error.code, "[gemini] host component sync refused");
            }
        }
    }

    /// Answers the panel requests that need a sync first; `None` = an ordinary job.
    pub async fn intercept(self: &Arc<Self>, body: &Value) -> Option<PanelAnswer> {
        let result = if *body == json!({"action": SYNC_ACTION}) {
            self.sync_now().await
        } else if body["action"] == UPDATE_ACTION && valid_job_request(body) {
            self.sync_before_update(body).await.transpose()?
        } else {
            return None;
        };
        Some(match result {
            Ok(raw) => match snapshot_view(&raw, self.control_plane_version.as_deref()) {
                Ok(view) => ok(view),
                Err(error) => error_answer(&error),
            },
            Err(error) => error_answer(&error),
        })
    }

    async fn sync_now(&self) -> Result<Value, GeminiError> {
        let status = self.status().await?;
        let verdict = self.assess(&status);
        match verdict.target {
            Some(target) => self.submit(&target).await,
            None if verdict.state == "manual" => Err(GeminiError::coded(
                verdict.reason.as_deref().unwrap_or(HOST_BUNDLE_OUTDATED),
                409,
            )),
            None => Ok(status),
        }
    }

    fn outdated(&self, status: &Value) -> bool {
        host_bundle_verdict(status.get("host_bundle_version"), self.minimum, self.latest)
            == Some(HOST_BUNDLE_OUTDATED)
    }

    /// A bundle below the minimum cannot swap the kernel. Sync it first and update after that;
    /// one that cannot sync is refused. `None` = no sync needed.
    async fn sync_before_update(
        self: &Arc<Self>,
        body: &Value,
    ) -> Result<Option<Value>, GeminiError> {
        let status = self.status().await?;
        if !self.outdated(&status) {
            self.local.lock().queue_error = None;
            return Ok(None);
        }
        let verdict = self.assess(&status);
        if verdict.state != "syncing" && verdict.target.is_none() {
            return Err(GeminiError::coded(HOST_BUNDLE_OUTDATED, 409));
        }
        {
            let mut local = self.local.lock();
            if local.queued {
                return Err(GeminiError::coded(BUSY, 409));
            }
            local.queued = true;
            local.queue_error = None;
        }
        let started = match verdict.target {
            Some(target) => self.submit(&target).await,
            None => Ok(status),
        };
        match started {
            Ok(raw) => {
                let (me, body) = (Arc::clone(self), body.clone());
                tokio::spawn(async move { me.follow(body).await });
                Ok(Some(raw))
            }
            Err(error) => {
                self.local.lock().queued = false;
                Err(error)
            }
        }
    }

    /// Submits the queued update once the sync has succeeded. Anything else drops it: the
    /// installed kernel stays as it is.
    async fn follow(&self, body: Value) {
        let deadline = (self.clock)() + FOLLOW_LIMIT_MS;
        let outcome = loop {
            tokio::time::sleep(self.follow_every).await;
            if (self.clock)() >= deadline {
                break Err("gemini_maintenance_sync_interrupted".to_owned());
            }
            // The daemon is away while it is being replaced.
            let Ok(status) = self.status().await else {
                continue;
            };
            if sync_running(&status) {
                continue;
            }
            if self.outdated(&status) {
                break Err(status["host_sync"]["last"]["error_code"]
                    .as_str()
                    .unwrap_or("gemini_maintenance_sync_interrupted")
                    .to_owned());
            }
            break self
                .api
                .call(MaintenanceOp::Jobs, body)
                .await
                .map(drop)
                .map_err(|e| e.code);
        };
        let mut local = self.local.lock();
        local.queued = false;
        local.queue_error = outcome.err();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering::SeqCst};

    /// A host daemon: its status, and the jobs it was sent.
    struct Host {
        status: Mutex<Value>,
        jobs: Mutex<Vec<Value>>,
        refuse: Mutex<Option<GeminiError>>,
    }

    #[async_trait::async_trait]
    impl MaintenanceApi for Host {
        async fn call(&self, op: MaintenanceOp, body: Value) -> Result<Value, GeminiError> {
            if op == MaintenanceOp::Jobs {
                self.jobs.lock().push(body.clone());
                if let Some(error) = self.refuse.lock().clone() {
                    return Err(error);
                }
                if body["action"] == SYNC_ACTION {
                    let attempts = {
                        let last = &self.status.lock()["host_sync"]["last"];
                        last["attempts"].as_u64().unwrap_or(0) + 1
                    };
                    self.last(json!({
                        "version": body["version"], "stage": "maintenance", "status": "running",
                        "error_code": null, "phase": "fetching", "attempts": attempts,
                        "age_seconds": 0,
                    }));
                }
            }
            Ok(self.status.lock().clone())
        }
    }

    impl Host {
        fn last(&self, value: Value) {
            self.status.lock()["host_sync"]["last"] = value;
        }
        fn fail(&self, code: &str, age_seconds: i64) {
            let mut status = self.status.lock();
            let last = &mut status["host_sync"]["last"];
            last["status"] = json!("failed");
            last["error_code"] = json!(code);
            last["age_seconds"] = json!(age_seconds);
        }
        fn synced(&self, version: &str) {
            let mut status = self.status.lock();
            status["host_bundle_version"] = json!(version);
            status["host_sync"]["last"]["status"] = json!("completed");
        }
        fn sent(&self) -> Vec<Value> {
            std::mem::take(&mut *self.jobs.lock())
        }
    }

    struct Rig {
        host: Arc<Host>,
        sync: Arc<HostSync>,
        now: Arc<AtomicI64>,
    }

    /// A host on `version` under control plane 2.0.280, which needs 2.0.275 and prefers 2.0.279.
    fn rig(version: &str, release: Option<&str>) -> Rig {
        let host = Arc::new(Host {
            status: Mutex::new(json!({
                "available": true,
                "service": {"installed": true, "active": true},
                "payload": {"state": "installed"},
                "releases": [], "checks": [],
                "rollback": {"available": false},
                "host_bundle_version": version,
                "host_sync": {"blocked": null, "runtime": "current", "last": null},
            })),
            jobs: Mutex::default(),
            refuse: Mutex::default(),
        });
        let now = Arc::new(AtomicI64::new(1_000_000));
        let clock = Arc::clone(&now);
        let mut sync = HostSync::new(
            Arc::clone(&host) as Arc<dyn MaintenanceApi>,
            release.map(str::to_owned),
            Some("2.0.280".to_owned()),
            Arc::new(move || clock.load(SeqCst)),
        );
        sync.minimum = "2.0.275";
        sync.latest = "2.0.279";
        sync.follow_every = Duration::from_millis(1);
        Rig {
            host,
            sync: Arc::new(sync),
            now,
        }
    }

    impl Rig {
        fn official(version: &str) -> Self {
            rig(version, Some("2.0.280"))
        }
        fn view(&self) -> Value {
            let raw = self.host.status.lock().clone();
            let mut body = ok(snapshot_view(&raw, Some("2.0.280")).unwrap()).body;
            self.sync.annotate(&mut body);
            body["data"]["host_sync"].clone()
        }
        async fn settle(&self) {
            for _ in 0..1000 {
                if !self.sync.local.lock().queued {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            panic!("the queued update never settled");
        }
    }

    fn sync_job(version: &str) -> Value {
        json!({"action": "sync_host", "version": version})
    }

    #[tokio::test]
    async fn an_outdated_host_is_asked_once_and_a_current_one_never() {
        let r = Rig::official("2.0.276");
        assert_eq!(r.view()["state"], "pending");
        for _ in 0..3 {
            r.sync.tick().await;
        }
        assert_eq!(r.host.sent(), vec![sync_job("2.0.280")]);
        assert_eq!(r.view()["state"], "syncing");
        r.host.synced("2.0.280");
        r.sync.tick().await;
        assert_eq!(r.view()["state"], "current");

        // The runtime scripts follow; a busy host is asked again but nothing counts as failed.
        r.host.status.lock()["host_sync"]["runtime"] = json!("pending");
        *r.host.refuse.lock() = Some(GeminiError::coded(BUSY, 409));
        for _ in 0..10 {
            r.sync.tick().await;
        }
        assert_eq!(r.host.sent(), vec![sync_job("2.0.280"); 10]);
        assert_eq!(r.view()["state"], "waiting_idle");
        // After a rollback the newer host keeps its own release.
        r.host.synced("2.0.281");
        r.sync.tick().await;
        assert_eq!(r.host.sent(), vec![sync_job("2.0.281")]);

        let current = Rig::official("2.0.279");
        current.sync.tick().await;
        assert!(current.host.sent().is_empty());
    }

    #[tokio::test]
    async fn failures_back_off_and_stop() {
        let r = Rig::official("2.0.276");
        r.sync.tick().await;
        for age in BACKOFF_SECONDS {
            r.host.sent();
            r.host
                .fail("gemini_maintenance_sync_download_failed", age - 1);
            r.sync.tick().await;
            assert!(r.host.sent().is_empty(), "retried before {age}s");
            r.host.fail("gemini_maintenance_sync_download_failed", age);
            r.sync.tick().await;
            assert_eq!(r.host.sent().len(), 1);
        }
        r.host
            .fail("gemini_maintenance_sync_download_failed", i64::MAX);
        r.sync.tick().await;
        assert!(r.host.sent().is_empty());
        let view = r.view();
        assert_eq!(view["state"], "failed");
        assert_eq!(view["reason"], "gemini_maintenance_sync_download_failed");
        assert_eq!(view["gave_up"], true);
        // A person may still ask.
        let answer = r.sync.intercept(&json!({"action": "sync_host"})).await;
        assert_eq!(answer.unwrap().status, 200);
        assert_eq!(r.host.sent(), vec![sync_job("2.0.280")]);

        // The host keeps no record of a request it refused.
        let r = Rig::official("2.0.276");
        *r.host.refuse.lock() = Some(GeminiError::coded(
            "gemini_maintenance_sync_version_unknown",
            409,
        ));
        for _ in 0..100 {
            r.sync.tick().await;
            r.now.fetch_add(60 * 60 * 1000, SeqCst);
        }
        assert_eq!(r.host.sent().len() as u64, MAX_ATTEMPTS);
        assert_eq!(
            r.view()["reason"],
            "gemini_maintenance_sync_version_unknown"
        );
    }

    #[tokio::test]
    async fn hosts_that_must_stay_manual_get_no_request() {
        let old = Rig::official("2.0.276");
        old.host
            .status
            .lock()
            .as_object_mut()
            .unwrap()
            .remove("host_sync");
        let source = Rig::official("2.0.276");
        source.host.status.lock()["host_sync"]["blocked"] =
            json!("gemini_maintenance_sync_source_install");
        let unofficial = rig("2.0.276", None);
        for (r, reason) in [
            (old, "gemini_host_sync_unsupported"),
            (source, "gemini_maintenance_sync_source_install"),
            (unofficial, "gemini_host_sync_unofficial_build"),
        ] {
            r.sync.tick().await;
            let answer = r.sync.intercept(&json!({"action": "sync_host"})).await;
            assert_eq!(answer.unwrap().status, 409);
            assert!(r.host.sent().is_empty(), "{reason}");
            let view = r.view();
            assert_eq!(
                (&view["state"], &view["reason"]),
                (&json!("manual"), &json!(reason))
            );
        }
    }

    #[tokio::test]
    async fn an_update_waits_for_the_sync_and_is_dropped_when_it_fails() {
        let update = json!({"action": "update_native", "release_id": "r1"});
        let r = Rig::official("2.0.274");
        assert_eq!(r.sync.intercept(&update).await.unwrap().status, 200);
        assert_eq!(r.view()["queued_update"], true);
        assert_eq!(r.sync.intercept(&update).await.unwrap().status, 409);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(r.host.sent(), vec![sync_job("2.0.280")]);
        r.host.synced("2.0.280");
        r.settle().await;
        assert_eq!(r.host.sent(), vec![update.clone()]);

        let r = Rig::official("2.0.274");
        assert_eq!(r.sync.intercept(&update).await.unwrap().status, 200);
        r.host.fail("gemini_maintenance_sync_apply_failed", 0);
        r.settle().await;
        assert_eq!(r.host.sent(), vec![sync_job("2.0.280")]);
        assert_eq!(
            r.view()["queue_error"],
            "gemini_maintenance_sync_apply_failed"
        );

        // A bundle that can swap the kernel needs no sync first.
        assert!(
            Rig::official("2.0.276")
                .sync
                .intercept(&update)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_browser_cannot_name_a_version_or_force_a_sync() {
        let r = Rig::official("2.0.276");
        for body in [
            json!({"action": "sync_host", "version": "2.0.280"}),
            json!({"action": "sync_host", "force": true}),
            json!({"action": "sync_host", "release_id": "v2.0.280"}),
        ] {
            assert!(r.sync.intercept(&body).await.is_none(), "{body}");
            assert!(!valid_job_request(&body), "{body}");
        }
        assert!(r.host.sent().is_empty());
    }
}
