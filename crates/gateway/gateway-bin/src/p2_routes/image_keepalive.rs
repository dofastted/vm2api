//! Keepalive of streaming image requests, on the plan and the settings of text streams.
//! A request without `stream: true` gets none: its first byte would commit a 200 and hide
//! the status of a later failure.

use crate::proxy::{
    PreCommitRace, PreCommitTail, canonical_from_rendered, localized_error_response,
    race_pre_commit_keepalive,
};
use axum::body::Body;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::{StreamExt, future::BoxFuture, stream};
use gateway_ir::WireProtocol;
use gateway_proto::wire::RenderedClientResponse;
use gateway_upstream::{InboundEndpointKind, PreCommitKeepalivePlan};
use serde_json::json;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at};

const MAX_ERROR_BODY_BYTES: usize = 65_536;

/// The Images endpoints' error event.
pub(super) fn error_event(code: &str, message: &str) -> Bytes {
    let data = json!({"type": "error", "code": code, "message": message});
    format!("event: error\ndata: {data}\n\n").into()
}

/// Answers with the response of `run`. If that takes longer than the plan's delay, a 200 event
/// stream starts, and the response follows its heartbeats. `bridge` is the endpoint of a Chat
/// or Responses turn, `None` for the Images endpoints. A client which leaves ends `run`.
pub(crate) async fn respond(
    plan: Option<PreCommitKeepalivePlan>,
    bridge: Option<InboundEndpointKind>,
    user_agent: String,
    run: BoxFuture<'static, Response>,
) -> Response {
    let Some(plan) = plan else {
        return run.await;
    };
    // The body keeps its own chunks: delivery is confirmed by their addresses.
    let (done, response) = oneshot::channel();
    let race = race_pre_commit_keepalive(tokio::spawn(run), plan, move |result| {
        let _ = done.send(result);
        PreCommitTail::Bytes(Bytes::new())
    })
    .await;
    match race {
        PreCommitRace::Early(Ok(response)) => response,
        PreCommitRace::Early(Err(error)) => {
            tracing::warn!(%error, "image request task failed");
            task_failed()
        }
        PreCommitRace::Committed(beats) => {
            let beats = stream::unfold(beats, |mut beats| async move {
                beats.recv().await.map(|beat| (Ok(beat), beats))
            });
            let tail = stream::once(async move {
                let response = match response.await {
                    Ok(Ok(response)) => response,
                    _ => {
                        tracing::warn!("image request task failed after keepalive commit");
                        task_failed()
                    }
                };
                committed_tail(response, bridge, &user_agent)
                    .await
                    .into_data_stream()
            });
            (
                [
                    (header::CONTENT_TYPE, "text/event-stream; charset=utf-8"),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                Body::from_stream(beats.chain(tail.flatten())),
            )
                .into_response()
        }
    }
}

fn task_failed() -> Response {
    localized_error_response(
        WireProtocol::OpenAiResponses,
        502,
        "upstream_error",
        "Image request could not be completed",
    )
}

/// The rest of a stream whose 200 is already sent.
async fn committed_tail(
    response: Response,
    bridge: Option<InboundEndpointKind>,
    user_agent: &str,
) -> Body {
    if response.status().is_success() {
        return response.into_body();
    }
    let (parts, body) = response.into_parts();
    let rendered = RenderedClientResponse {
        status: parts.status,
        headers: parts.headers,
        body: axum::body::to_bytes(body, MAX_ERROR_BODY_BYTES)
            .await
            .unwrap_or_default(),
    };
    let error = canonical_from_rendered(WireProtocol::OpenAiResponses, &rendered);
    Body::from(match bridge {
        Some(kind) => gateway_upstream::encode_pre_commit_stream_error(&kind, user_agent, error),
        None => error_event(&error.code, &error.message),
    })
}

/// Heartbeats between the batches of a stream which has already started.
pub(super) struct Heartbeat(Option<(Interval, Bytes)>);

impl Heartbeat {
    pub(super) fn new(plan: Option<&PreCommitKeepalivePlan>) -> Self {
        Self(plan.map(|plan| {
            let period = plan.interval.max(Duration::from_millis(1));
            let mut ticker = interval_at(Instant::now() + period, period);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            (ticker, plan.frame.clone())
        }))
    }

    /// Output was sent, so the next heartbeat is a whole interval away.
    pub(super) fn reset(&mut self) {
        if let Some((ticker, _)) = &mut self.0 {
            ticker.reset();
        }
    }

    /// Waits for `read` without restarting it, so its idle timeout still counts. Heartbeats go
    /// only `between_frames`, never queue up, and never report that the client left.
    pub(super) async fn during<T>(
        &mut self,
        read: impl Future<Output = T>,
        tx: &mpsc::Sender<Result<Bytes, std::io::Error>>,
        between_frames: bool,
    ) -> T {
        let Some((ticker, frame)) = self.0.as_mut().filter(|_| between_frames) else {
            return read.await;
        };
        tokio::pin!(read);
        loop {
            tokio::select! {
                biased;
                out = &mut read => return out,
                _ = ticker.tick() => {
                    if tx.capacity() == tx.max_capacity() {
                        let _ = tx.try_send(Ok(frame.clone()));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use http_body_util::BodyExt;

    const IMAGE: &str = "event: image_generation.completed\ndata: {\"b64_json\":\"x\"}\n\n";
    const BEAT: &str = ": keepalive\n\n";

    fn plan(bridge: Option<&InboundEndpointKind>) -> Option<PreCommitKeepalivePlan> {
        let routing = json!({"failover": {
            "queue_keepalive_delay_ms": 50_000, "stream_keepalive_ms": 15_000
        }});
        gateway_upstream::plan_image_keepalive(bridge, &HeaderMap::new(), &routing)
    }

    fn after(secs: u64, response: Response) -> BoxFuture<'static, Response> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            response
        })
    }

    async fn text(response: Response) -> String {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn a_zero_interval_turns_image_keepalive_off() {
        let off = json!({"failover": {"stream_keepalive_ms": 0}});
        assert!(gateway_upstream::plan_image_keepalive(None, &HeaderMap::new(), &off).is_none());
        assert_eq!(plan(None).unwrap().frame, BEAT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_image_follows_heartbeats_and_a_quick_failure_keeps_its_status() {
        let failed = || localized_error_response(WireProtocol::OpenAiResponses, 429, "busy", "no");
        let quick = respond(plan(None), None, String::new(), after(40, failed())).await;
        assert_eq!(quick.status(), 429);

        let start = Instant::now();
        let slow = after(280, IMAGE.into_response());
        let slow = respond(plan(None), None, String::new(), slow).await;
        assert_eq!(start.elapsed().as_secs(), 50);
        assert_eq!(slow.status(), 200);
        // 50 s, then every 15 s until 275 s.
        assert_eq!(text(slow).await, format!("{}{IMAGE}", BEAT.repeat(16)));
        assert_eq!(start.elapsed().as_secs(), 280);

        let late = respond(plan(None), None, String::new(), after(60, failed())).await;
        assert_eq!(late.status(), 200);
        let late = text(late).await;
        let event = late.strip_prefix(BEAT).unwrap();
        assert!(event.starts_with("event: error\ndata: {"), "{event}");
        assert!(event.contains(r#""code":"busy""#), "{event}");

        let chat = InboundEndpointKind::OpenAiChatCompletions;
        let run = after(60, failed());
        let late = respond(plan(Some(&chat)), Some(chat), String::new(), run).await;
        let late = text(late).await;
        assert!(
            late.contains("\"error\"") && !late.contains("event: error"),
            "{late}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeats_between_batches_wait_for_a_frame_boundary_and_leave_a_free_slot() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut beat = Heartbeat::new(plan(None).as_ref());
        let wait = || tokio::time::sleep(Duration::from_secs(100));
        beat.during(wait(), &tx, false).await;
        assert!(rx.try_recv().is_err());
        beat.reset();
        beat.during(wait(), &tx, true).await;
        assert_eq!(rx.try_recv().unwrap().unwrap(), BEAT);
        assert!(rx.try_recv().is_err());
        drop(rx);
        beat.during(wait(), &tx, true).await;
    }
}
