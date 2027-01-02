use super::*;
use gateway_store::{
    ConcurrencyPermit, ImageHoldError, UsageLogRow, reserve_image_with, settle_image,
};
use gateway_upstream::{
    ImageAmount, ImageBillingQuote, ImageTokens, format_utc_rfc3339_ms, group_id_for_log,
};
use std::time::Duration;
use tokio::sync::{Semaphore, oneshot};

static SETTLEMENT_SLOTS: Semaphore = Semaphore::const_new(512);
/// How long a hold without evidence outlives its request. Recovery releases it
/// uncharged after that, so a database outage up to this long loses no charge.
const EVIDENCE_GRACE: Duration = Duration::from_secs(600);
/// Longest wait for one settlement attempt. A hold gets as long past its request.
const ATTEMPT_MAX: Duration = Duration::from_secs(8);
const RETRY_MAX: Duration = Duration::from_secs(5);

impl ImageTarget {
    // One hold covers the whole request. Only the dispatch that can deliver an image
    // owns its usage, including the tenant and the daily image counter on reload.
    pub(super) fn record_attempt(
        &self,
        dp: &GatewayDataPlane,
        row: &mut UsageLogRow,
        google: bool,
        attempt: i32,
    ) {
        let vm_id = if google {
            gateway_store::canonical_gemini_vm_id(&self.vm_id)
        } else {
            self.vm_id.clone()
        };
        row.vm_owner_user_id = dp.engine.resolve_vm_owner_user_id(Some(&vm_id));
        row.vm_id = Some(vm_id);
        row.account_id = Some(self.account_id.clone());
        row.final_account_id.clone_from(&row.account_id);
        row.usage_account_id = Some(if google {
            gateway_store::canonical_gemini_usage_account_id(&self.vm_id, &self.account_id)
        } else {
            gateway_store::canonical_openai_usage_account_id(&self.vm_id, &self.account_id)
        })
        .filter(|id| !id.is_empty());
        row.attempt_count = Some(attempt);
        row.upstream_status = None;
    }
}

pub(super) struct Settlement {
    pub quote: ImageBillingQuote,
    pub row: UsageLogRow,
    pub usage: Option<ImageTokens>,
    reserved: Option<i64>,
    terminal: Option<oneshot::Sender<UsageLogRow>>,
    /// "cancelled" whenever the request may be dropped while it waits.
    pub outcome: &'static str,
    started: Instant,
    deadline: Instant,
    /// When the request was dropped.
    dropped: Option<Instant>,
}

impl Settlement {
    #[allow(clippy::too_many_arguments)]
    pub async fn reserve(
        dp: &GatewayDataPlane,
        key: &ApiKeyAuthRecord,
        req: &ImageRequest,
        parts: &Parts,
        target: &ImageTarget,
        id: &str,
        quote: ImageBillingQuote,
        permit: ConcurrencyPermit,
        inflight: (
            InflightGuard,
            Option<gateway_risk::PreflightConcurrencyGuard>,
        ),
        deadline: Instant,
    ) -> Result<Self, Response> {
        let unavailable = || error(503, "image_billing_unavailable");
        let slot = SETTLEMENT_SLOTS.try_acquire().map_err(|_| unavailable())?;
        let pool = dp
            .auth_store
            .image_billing_pool()
            .ok_or_else(unavailable)?
            .clone();
        let max = if quote.rates.is_some() {
            None
        } else {
            Some(
                quote
                    .settle(req.n, None, false)
                    .ok_or_else(unavailable)?
                    .actual,
            )
        };
        let started = Instant::now();
        let ttl = (deadline.saturating_duration_since(started) + EVIDENCE_GRACE).as_millis() as i64;
        let mut snapshot = json!(quote);
        let references = req.body["images"].as_array().map_or(0, Vec::len);
        snapshot["v"] = json!(1);
        snapshot["locked"] = json!(true);
        snapshot["key_mode"] = json!("image_only");
        snapshot["operation"] = json!(req.kind);
        snapshot["quality"] = req.body["quality"].clone();
        snapshot["size"] = req.body["size"].clone();
        snapshot["reference_count"] = json!(references);
        let google = req.model.provider == ImageProvider::Google;
        let model = Some(req.model.id.to_owned());
        let protocol = match parts.uri.path() {
            "/v1/responses" => "openai.responses",
            "/v1/chat/completions" => "openai.chat",
            _ => "openai.images",
        };
        let mut row = UsageLogRow {
            id: id.into(),
            request_id: id.into(),
            created_at: format_utc_rfc3339_ms(current_time_ms()),
            method: Some("POST".into()),
            path: Some(parts.uri.path().into()),
            protocol: Some(protocol.into()),
            model: model.clone(),
            requested_model: model.clone(),
            upstream_model: model.clone(),
            image_model: model.clone(),
            pricing_model: model,
            stream: Some(i32::from(req.stream)),
            api_key_id: Some(key.id.to_string()),
            api_key_kind: Some("api_key".into()),
            user_id: key.owner_id.as_deref().map(str::to_owned),
            group_id: group_id_for_log(key),
            via: Some(
                if google {
                    "gemini-images"
                } else {
                    "codex-images"
                }
                .into(),
            ),
            price_source: Some(quote.price_source.clone()),
            price_version: quote.price_version.clone(),
            rate_multiplier: Some(quote.rate_multiplier),
            image_billing_snapshot: Some(snapshot.clone()),
            ..Default::default()
        };
        target.record_attempt(dp, &mut row, google, 1);
        let (terminal, rx) = oneshot::channel::<UsageLogRow>();
        let log_sink = dp.log_sink.clone();
        let observability = dp.observability.clone();
        let mut bill = Self {
            quote,
            row,
            usage: None,
            reserved: None,
            terminal: Some(terminal),
            outcome: "failed",
            started,
            deadline,
            dropped: None,
        };
        let key = key.clone();
        let id = id.to_owned();
        let (mut reply, held) = oneshot::channel::<Result<Self, ImageHoldError>>();
        // The hold can commit after its request is gone, so one task owns both the
        // hold and its settlement.
        tokio::spawn(async move {
            let guards = (slot, permit, inflight);
            // A dead connection never answers. The limit is later than the request's
            // own, which reports the timeout to the client.
            let limit = deadline + ATTEMPT_MAX;
            // Nothing is sent before there is a connection, so nothing is left behind.
            let client = tokio::select! {
                biased;
                () = reply.closed() => return,
                client = tokio::time::timeout_at(limit, pool.get()) => client,
            };
            let mut dropped = None;
            let hold = async {
                let client = client.map_err(|_| ImageHoldError::Unavailable)??;
                reserve_image_with(client, &key, &id, &snapshot, max, ttl).await
            };
            let reserved = {
                let mut hold = std::pin::pin!(tokio::time::timeout_at(limit, hold));
                loop {
                    tokio::select! {
                        held = &mut hold => break held.unwrap_or(Err(ImageHoldError::Unavailable)),
                        () = reply.closed(), if dropped.is_none() => dropped = Some(Instant::now()),
                    }
                }
            };
            match reserved {
                Ok(reserved) => {
                    bill.reserved = reserved;
                    bill.dropped = dropped;
                    // Without a request to take it, the bill drops and settles at zero.
                    bill.outcome = "cancelled";
                    let _ = reply.send(Ok(bill));
                }
                Err(e) => {
                    drop(guards);
                    let _ = reply.send(Err(e));
                    return;
                }
            }
            // `Drop` always reports, so this cannot outlive the request.
            let Ok(row) = rx.await else {
                tracing::error!("image terminal evidence unavailable");
                return;
            };
            // A delivered image must be paid for. Only the database can end
            // this, and the guards keep a graceful exit waiting meanwhile.
            let mut delay = Duration::from_millis(250);
            loop {
                match tokio::time::timeout(ATTEMPT_MAX, settle_image(&pool, &row)).await {
                    Ok(Ok(inserted)) => {
                        if inserted {
                            let at = current_time_ms();
                            log_sink.record_live_recent(&row, at);
                            if let Some(obs) = observability.as_ref() {
                                gateway_upstream::emit_sideband_observability(obs, &row, at, None);
                            }
                        }
                        return;
                    }
                    Ok(Err(e @ (ImageHoldError::Database(_) | ImageHoldError::Pool(_)))) => {
                        tracing::warn!(request_id=row.request_id,error=?e,"image settlement failed, retrying")
                    }
                    Ok(Err(e)) => {
                        // The hold is gone or disagrees. Repeating cannot help.
                        tracing::error!(request_id=row.request_id, api_key_id=?row.api_key_id,
                            actual_cost=?row.actual_cost, error=?e, "image settlement needs review");
                        return;
                    }
                    Err(_) => {
                        tracing::warn!(
                            request_id = row.request_id,
                            "image settlement timed out, retrying"
                        )
                    }
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(RETRY_MAX);
            }
        });
        held.await
            .unwrap_or(Err(ImageHoldError::Unavailable))
            .map(|mut bill| {
                bill.outcome = "failed";
                bill
            })
            .map_err(|e| match e {
                ImageHoldError::Budget => error(429, "quota_exhausted"),
                ImageHoldError::Requests => error(429, "api_key_quota_exhausted"),
                ImageHoldError::Window => error(429, "rate_limit_exceeded"),
                ImageHoldError::Changed => error(403, "image_key_policy_changed"),
                _ => unavailable(),
            })
    }

    pub fn check_budget(&mut self, count: u32) -> Result<(), Response> {
        let Some(amount) = self.quote.settle(count, self.usage, false) else {
            self.outcome = "usage_incomplete";
            return Err(error(502, "image_usage_incomplete"));
        };
        if self.reserved.is_some_and(|max| amount.actual > max) {
            self.outcome = "image_budget_exceeded";
            return Err(error(429, self.outcome));
        }
        Ok(())
    }

    pub fn track(
        mut self,
        connection: &GatewayConnection,
        data: Vec<u8>,
        boundaries: Vec<usize>,
        deadline: Instant,
    ) -> bytes::Bytes {
        let length = data.len();
        let start = data.as_ptr() as usize;
        let connection = connection.clone();
        let (bytes, mut receipt) = connection.track(data, deadline);
        tokio::spawn(async move {
            let written = match tokio::time::timeout_at(deadline, &mut receipt).await {
                Ok(count) => count.unwrap_or(0),
                Err(_) => {
                    let pending = connection.written(start);
                    receipt.try_recv().ok().or(pending).unwrap_or(0)
                }
            };
            let delivered = boundaries.partition_point(|end| *end <= written) as u32;
            self.outcome = if written == length {
                "success"
            } else {
                "cancelled"
            };
            self.finish(delivered);
        });
        bytes
    }

    pub fn finish(&mut self, delivered: u32) {
        let Some(tx) = self.terminal.take() else {
            return;
        };
        // A request is dropped when its client leaves, or with a 504 at its deadline.
        let late = self.dropped.unwrap_or_else(Instant::now) >= self.deadline;
        if self.outcome == "cancelled" && late && self.dropped.is_some() {
            self.outcome = "failed";
        }
        let cancelled = self.outcome == "cancelled";
        let mut amount = ImageAmount::default();
        // A fixed price is owed for every confirmed image, even if the stream
        // failed after it.
        let partial = self.outcome == "failed" && delivered > 0 && self.quote.rates.is_none();
        if self.outcome == "success" || cancelled || partial {
            if let Some(value) = self.quote.settle(delivered, self.usage, cancelled) {
                if self.reserved.is_some_and(|max| value.actual > max) {
                    self.outcome = "image_budget_exceeded";
                } else {
                    amount = value;
                }
            } else {
                self.outcome = "usage_incomplete";
            }
        }
        let row = &mut self.row;
        let known = self.outcome != "usage_incomplete";
        row.total_cost = known.then_some(amount.base as f64 / 1e8);
        row.image_cost = row.total_cost;
        row.actual_cost = known.then_some(amount.actual as f64 / 1e8);
        row.final_state = Some(self.outcome.into());
        row.duration_ms = Some(self.started.elapsed().as_millis() as i64);
        row.status = Some(match self.outcome {
            "success" => 200,
            "cancelled" => 499,
            "image_budget_exceeded" => 429,
            _ => row.upstream_status.filter(|s| *s >= 400).unwrap_or(502),
        });
        if self.outcome == "cancelled" && !late {
            // The code of the other routes, which no statistic counts as a fault.
            row.error_code = Some("client_cancelled".into());
        } else if self.outcome != "success" {
            row.error_code = Some(self.outcome.into());
        }
        if let Some(u) = self.usage {
            row.image_usage = Some(json!(u).to_string());
            row.image_input_tokens = u.input as i64;
            row.image_output_tokens = u.image_output as i64;
            row.input_tokens = (u.input - u.cached) as i64;
            row.output_tokens = u.output as i64;
            row.cache_read_tokens = u.cached as i64;
        }
        if let Some(snapshot) = row.image_billing_snapshot.as_mut() {
            snapshot["delivered_images"] = json!(delivered);
            snapshot["charged_requests"] = json!(amount.requests);
            snapshot["billed_units"] = json!(amount.units);
            snapshot["usage_present"] = json!(self.usage.is_some());
            snapshot["delivery"] = json!(if delivered == 0 {
                "none"
            } else if row.stream == Some(1) {
                "sse_completed"
            } else {
                "json_complete"
            });
            snapshot["outcome"] = json!(self.outcome);
            snapshot["base_usd"] = json!(row.total_cost);
            snapshot["actual_usd"] = json!(row.actual_cost);
        }
        let _ = tx.send(std::mem::take(row));
    }
}

impl Drop for Settlement {
    fn drop(&mut self) {
        self.dropped.get_or_insert_with(Instant::now);
        self.finish(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_transport::GatewayListener;
    use axum::serve::Listener;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn actual_image_drop_distinguishes_client_cancel_from_deadline() {
        let catalog = gateway_upstream::PriceCatalog::new();
        let model = gateway_ir::resolve_image_model("gpt-image-2.6-flare").unwrap();
        let key = ApiKeyAuthRecord {
            image_billing: Some(serde_json::from_value(json!({"mode":"actual"})).unwrap()),
            rate_multiplier: 1.0,
            ..Default::default()
        };
        let started = Instant::now();
        let deadline = started + Duration::from_secs(1);
        for (dropped, state, cost) in [(started, "cancelled", 0.00305), (deadline, "failed", 0.0)] {
            let (tx, mut rx) = oneshot::channel();
            drop(Settlement {
                quote: catalog.image_quote(&key, model, 1, 0).unwrap(),
                row: UsageLogRow {
                    stream: Some(1),
                    image_billing_snapshot: Some(json!({})),
                    ..Default::default()
                },
                usage: Some(ImageTokens {
                    input: 10,
                    image_input: Some(0),
                    output: 100,
                    image_output: 100,
                    cached_image: Some(0),
                    ..Default::default()
                }),
                reserved: None,
                terminal: Some(tx),
                outcome: "cancelled",
                started,
                deadline,
                dropped: Some(dropped),
            });
            let row = rx.try_recv().unwrap();
            let snapshot = row.image_billing_snapshot.unwrap();
            eprintln!("{snapshot}");
            assert_eq!(row.final_state.as_deref(), Some(state));
            assert_eq!(snapshot["delivered_images"], 0);
            assert_eq!(snapshot["charged_requests"], 0);
            assert_eq!(row.actual_cost, Some(cost));
            assert_eq!(row.total_cost, Some(cost));
        }
    }

    #[tokio::test]
    async fn deadline_charges_only_complete_images_even_with_a_pending_receipt() {
        let mut listener = GatewayListener(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let _peer = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut socket, _) = listener.accept().await;
        let catalog = gateway_upstream::PriceCatalog::new();
        let model = gateway_ir::resolve_image_model("gpt-image-2.6-flare").unwrap();
        for (mode, written, delivered, cost) in [
            ("per_image", 8, 2, 0.08),
            ("per_request", 8, 2, 0.04),
            ("per_image", 3, 0, 0.0),
            ("per_image", 4, 1, 0.04),
            ("per_request", 5, 1, 0.04),
            ("actual", 4, 1, 0.00305),
            ("actual", 8, 2, 0.00305),
        ] {
            let mut policy = json!({"mode":mode});
            if mode != "actual" {
                policy["unit_price_usd"] = json!(0.04);
            }
            let key = ApiKeyAuthRecord {
                image_billing: Some(serde_json::from_value(policy).unwrap()),
                rate_multiplier: 1.0,
                ..Default::default()
            };
            let (tx, rx) = oneshot::channel();
            let deadline = Instant::now() + Duration::from_secs(10);
            let bill = Settlement {
                quote: catalog.image_quote(&key, model, 2, 0).unwrap(),
                row: UsageLogRow {
                    image_billing_snapshot: Some(json!({})),
                    ..Default::default()
                },
                usage: (mode == "actual").then_some(ImageTokens {
                    input: 10,
                    image_input: Some(0),
                    output: 100,
                    image_output: 100,
                    cached_image: Some(0),
                    ..Default::default()
                }),
                reserved: None,
                terminal: Some(tx),
                outcome: "cancelled",
                started: Instant::now(),
                deadline,
                dropped: None,
            };
            let bytes = bill.track(socket.connection(), vec![0; 8], vec![4, 8], deadline);
            socket.write_all(&bytes[..written]).await.unwrap();
            let pending = (written != bytes.len()).then(|| bytes.clone());
            drop(bytes);
            tokio::time::pause();
            let row = tokio::time::timeout(Duration::from_secs(11), rx)
                .await
                .unwrap()
                .unwrap();
            tokio::time::resume();
            drop(pending);
            let snapshot = row.image_billing_snapshot.unwrap();
            assert_eq!(row.actual_cost, Some(cost), "{mode} {written} {snapshot}");
            assert_eq!(snapshot["delivered_images"], delivered);
            assert_eq!(snapshot["charged_requests"], delivered.min(1));
        }
    }
}
