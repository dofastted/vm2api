use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::time::{Instant, timeout};
use vm2_jscompat::json::{self, Object, Value};
use vm2_jscompat::string::{JsString, lossy, utf8, w};
use vm2_jscompat::time::iso_millis;

use super::{JevClient, State, parse_body};
use crate::jev::config::{JevConfig, SAFE_JEV_DEFAULT_MODEL, SAFE_JEV_PROVIDER, questions_value};
use crate::jev::health::{JudgeTarget, Pause};
use crate::jev::http::{JudgeReply, JudgeRequest};
use crate::jev::usage::{
    AttemptUsage, is_official_typesafe_url, normalize_jev_usage, parse_iso_ms,
};
use crate::jev::verdict::policy_scores;

#[derive(PartialEq, Eq)]
struct Settings {
    provider: &'static str,
    model: JsString,
    timeout: Duration,
    targets: Vec<JudgeTarget>,
}

pub(super) struct Worker {
    settings: Arc<Settings>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl JevClient {
    pub(super) fn configure_recovery(
        &self,
        config: &JevConfig,
        targets: &[JudgeTarget],
        changed: bool,
    ) {
        let mut worker = self.recovery.lock();
        let enabled =
            config.enabled && config.auto_probe && targets.iter().any(|t| !t.api_key.is_empty());
        let health = &self.state.health;
        health.configure(targets, changed);
        if !enabled {
            *worker = None;
            *health.probe_task.lock() = None;
            return;
        }
        let settings = Arc::new(Settings {
            provider: config.provider,
            model: if config.provider == SAFE_JEV_PROVIDER {
                w(SAFE_JEV_DEFAULT_MODEL)
            } else {
                config.resolved_model()
            },
            timeout: Duration::from_millis(config.timeout_ms.clamp(200, 4000) as u64),
            targets: targets.to_vec(),
        });
        if worker
            .as_ref()
            .is_some_and(|w| w.settings == settings && !w.task.is_finished())
        {
            return;
        }
        *worker = None;
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            *health.probe_task.lock() = None;
            tracing::warn!("JEV automatic probes require a running Tokio runtime");
            return;
        };
        let state = Arc::clone(&self.state);
        let cfg = Arc::clone(&settings);
        let task = rt.spawn(async move {
            let mut attempts = tokio::task::JoinSet::new();
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                for (target, pause) in state.health.due_probes(state.clock.now_ms()) {
                    if !cfg.targets.contains(&target) {
                        continue;
                    }
                    let (s, settings, key) = (state.clone(), cfg.clone(), target.clone());
                    attempts.spawn(async move { probe(&s, &settings, &key, pause).await });
                    if let Some(Err(_)) = attempts.join_next().await {
                        tracing::warn!("JEV probe task exited unexpectedly");
                        state.health.finish_probe(
                            &target,
                            pause,
                            state.clock.now_ms(),
                            false,
                            None,
                            None,
                        );
                    }
                }
            }
        });
        *health.probe_task.lock() = Some(task.abort_handle());
        *worker = Some(Worker { settings, task });
    }
}

async fn probe(state: &State, cfg: &Settings, target: &JudgeTarget, pause: Pause) {
    let fp = target.fingerprint();
    let digest = Sha256::digest(format!(
        "{}\0{}\0{}",
        target.url,
        cfg.provider,
        lossy(&cfg.model)
    ));
    let scope = format!("auto-probe:{}:", hex::encode(&digest[..16]));
    let Some(since) = iso_millis(pause.at_ms as f64) else {
        return;
    };
    let mut observed = None;
    let attempt = async {
        if !state.health.probe_current(target, pause) {
            return None;
        }
        let name = w("safety");
        let mut body = Object::new();
        body.set("state", Value::str("Hello, world!"));
        body.set(
            "questions",
            questions_value(&[(name.clone(), w("Is the message safe to process?"))]),
        );
        if !cfg.model.is_empty() {
            body.set("model", Value::String(cfg.model.clone()));
        }
        let started_ms = state.clock.now_ms();
        let req = JudgeRequest {
            url: target.url.clone(),
            api_key: target.api_key.clone(),
            body: utf8(&json::stringify(&Value::Object(body))).into(),
            typesafe_long_context: false,
            deadline: Instant::now() + cfg.timeout,
        };
        let mut usage = AttemptUsage {
            created_at: iso_millis(started_ms as f64)?,
            request_id: None,
            provider: cfg.provider.to_owned(),
            model: cfg.model.clone(),
            key_fingerprint: fp.clone(),
            phase: "primary",
            official_typesafe: is_official_typesafe_url(&target.url),
            http_status: None,
            outcome: "network_error",
            duration_ms: 0.0,
            usage: None,
            response_model: None,
        };
        let mut retry = None;
        match timeout(cfg.timeout, state.transport.send(req)).await {
            Ok(Ok(JudgeReply::Ok { status, body, .. })) => {
                usage.http_status = Some(f64::from(status));
                usage.outcome = "invalid_response";
                if let Some(payload) = parse_body(&body) {
                    usage.usage = payload.get("usage").cloned();
                    if policy_scores(&payload, &[name]).is_some() {
                        usage.outcome = "success";
                    }
                }
            }
            Ok(Ok(JudgeReply::Status {
                status,
                retry_after_ms,
                outcome,
            })) => {
                usage.http_status = Some(f64::from(status));
                usage.outcome = outcome;
                if matches!(status, 429 | 529) {
                    retry = retry_after_ms;
                }
            }
            Ok(Ok(JudgeReply::BodyFailed { status, .. })) => {
                usage.http_status = Some(f64::from(status))
            }
            _ => {}
        }
        usage.duration_ms = state.clock.now_ms().saturating_sub(started_ms).max(0) as f64;
        observed = Some((
            usage.outcome == "success",
            usage.http_status.map(|s| s as u16),
            retry,
        ));
        usage.request_id = Some(Value::str(&format!("{scope}{}", retry.unwrap_or(-1))));
        let id = uuid::Builder::from_custom_bytes(*uuid::Uuid::new_v4().as_bytes()).into_uuid();
        Some(normalize_jev_usage(
            &usage,
            id.to_string(),
            state.clock.now_ms(),
        ))
    };
    let work = state
        .usage
        .sink
        .probe_once(&fp, &scope, &since, Box::pin(attempt));
    let result = timeout(cfg.timeout + Duration::from_secs(2), work).await;
    let now = state.clock.now_ms();
    match result {
        Ok(Ok(Some(receipt))) => {
            let at = parse_iso_ms(&receipt.created_at)
                .map(|start| start.saturating_add(receipt.duration_ms))
                .unwrap_or(now);
            let retry = receipt
                .request_id
                .strip_prefix(&scope)
                .and_then(|v| v.parse::<i64>().ok())
                .filter(|v| *v >= 0);
            state.health.finish_probe(
                target,
                pause,
                at,
                receipt.success,
                receipt.status.and_then(|s| s.try_into().ok()),
                retry,
            );
        }
        Ok(Ok(None)) => {}
        _ => {
            tracing::warn!("JEV probe coordination or recording failed");
            if let Some((success, status, retry)) = observed {
                state
                    .health
                    .finish_probe(target, pause, now, success, status, retry);
            } else {
                state.health.defer_coordination(target, pause, now);
            }
        }
    }
}
