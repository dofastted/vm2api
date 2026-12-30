//! Shared fixtures and stubs for `unified::tests`.

use super::super::*;
use gateway_proto::wire::openai_chat::OpenAiChatStreamEncoder;

pub(super) struct TailOutput {
    pub(super) restorer: SseRedactionRestorer,
    pub(super) encoder: OpenAiChatStreamEncoder,
    pub(super) usage: FlatUsage,
    pub(super) collector: Option<FlatResultCollector>,
    pub(super) saw_error_event: bool,
    pub(super) saw_refusal: bool,
    pub(super) id_map: AttemptIdMap,
}

impl TailOutput {
    pub(super) fn new() -> Self {
        Self {
            restorer: SseRedactionRestorer::new(),
            encoder: OpenAiChatStreamEncoder::new(),
            usage: FlatUsage::default(),
            collector: Some(FlatResultCollector::new()),
            saw_error_event: false,
            saw_refusal: false,
            id_map: AttemptIdMap::default(),
        }
    }

    pub(super) async fn flush(
        &mut self,
        tx: &mpsc::Sender<Bytes>,
        events: Vec<FlatStreamEvent>,
        truncated: bool,
    ) -> Result<(), mpsc::error::SendError<Bytes>> {
        let mut no_limiter = None;
        let mut observed_stop_reason = None;
        let mut noop_mask = GenericStreamMaskState::default();
        flush_stream_tail(
            tx,
            events,
            None,
            &mut self.restorer,
            &mut no_limiter,
            &mut self.encoder,
            &mut self.usage,
            &mut self.collector,
            &mut self.saw_error_event,
            &mut self.saw_refusal,
            &mut observed_stop_reason,
            &self.id_map,
            truncated,
            None,
            &mut noop_mask,
            None,
        )
        .await
    }
}

/// #4434: a text tail held for virtual-path matching must leave the encoder inside its own
/// text block, before the `tool_use` block opens — on both the streaming encode entry and the
/// aggregate collect entry, which share `SseRedactionRestorer::restore_stream_event`.
pub(super) fn sse_tail_before_tool_use_events() -> Vec<FlatStreamEvent> {
    vec![
        FlatStreamEvent::MessageStart {
            message_id: "msg_4434".into(),
            model: "claude-opus-5-5".into(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::TextDelta {
            index: 0,
            text: "Now the API files in /home/slot/workspace.".into(),
            phase: None,
        },
        FlatStreamEvent::ToolCallStart {
            index: 1,
            call_id: "toolu_4434".into(),
            name: "Bash".into(),
            signature: None,
            is_custom: false,
            namespace: None,
        },
        FlatStreamEvent::ToolCallArgsDelta {
            index: 1,
            call_id: Some("toolu_4434".into()),
            partial_json: r#"{"command":"ls"}"#.into(),
        },
        FlatStreamEvent::ToolCallEnd {
            index: 1,
            call_id: Some("toolu_4434".into()),
        },
        FlatStreamEvent::Stop {
            reason: FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: None,
        },
    ]
}

pub(super) fn completed_tail() -> Vec<FlatStreamEvent> {
    vec![
        FlatStreamEvent::MessageStart {
            message_id: "chatcmpl-eof".into(),
            model: "gpt-5.4".into(),
            role: FlatRole::Assistant,
        },
        FlatStreamEvent::TextDelta {
            index: 0,
            text: "EOF text".into(),
            phase: None,
        },
        FlatStreamEvent::Usage(FlatUsage {
            input_tokens: Some(3),
            output_tokens: Some(2),
            ..FlatUsage::default()
        }),
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
    ]
}

pub(super) struct StubFleetStore {
    pub(super) vms: Vec<Arc<gateway_store::VmRuntimeRecord>>,
}

impl FleetSnapshotStore for StubFleetStore {
    fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
        self.vms.clone()
    }

    fn get_vm(&self, vm_id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
        self.vms.iter().find(|v| v.vm_id == vm_id).cloned()
    }

    fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
        Vec::new()
    }

    fn get_api_endpoint(&self, _endpoint_id: &str) -> Option<Arc<ApiEndpointRecord>> {
        None
    }

    fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
        Arc::new(gateway_store::RoutingSnapshot::default())
    }

    fn read_token_cached(
        &self,
        _path: &std::path::Path,
    ) -> Result<Arc<str>, gateway_store::StoreError> {
        Err(gateway_store::StoreError::Database(
            "unused in unit stub".to_owned(),
        ))
    }
}

pub(super) struct CaptureLogSink {
    pub(super) stream_marks: std::sync::atomic::AtomicUsize,
    pub(super) usage_rows: std::sync::Mutex<Vec<UsageLogRow>>,
    pub(super) attempt_rows: std::sync::Mutex<Vec<RequestAttemptRow>>,
}

impl CaptureLogSink {
    pub(super) fn new() -> Self {
        Self {
            stream_marks: Default::default(),
            usage_rows: std::sync::Mutex::new(Vec::new()),
            attempt_rows: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub(super) fn take_usage_rows(&self) -> Vec<UsageLogRow> {
        std::mem::take(&mut *self.usage_rows.lock().unwrap())
    }

    pub(super) fn take_attempt_rows(&self) -> Vec<RequestAttemptRow> {
        std::mem::take(&mut *self.attempt_rows.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl gateway_store::LogSink for CaptureLogSink {
    fn enqueue_usage(&self, row: UsageLogRow) {
        self.usage_rows.lock().unwrap().push(row);
    }

    fn enqueue_attempt(&self, row: gateway_store::RequestAttemptRow) {
        self.attempt_rows.lock().unwrap().push(row);
    }
    fn enqueue_debug(&self, _row: gateway_store::RequestDebugRow) {}
    fn mark_inflight(&self, _request_id: &str, meta: &gateway_store::InflightMeta) {
        if meta.phase == "streaming" {
            self.stream_marks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn clear_inflight(&self, _request_id: &str) {}
    async fn drain(
        &self,
        _timeout: std::time::Duration,
    ) -> Result<gateway_store::DrainStats, gateway_store::StoreError> {
        Ok(gateway_store::DrainStats::default())
    }
}

pub(super) struct NoopAuthStore;

#[async_trait::async_trait]
impl gateway_store::AuthStore for NoopAuthStore {
    async fn authenticate_api_key(
        &self,
        _raw_key: &str,
    ) -> Result<Option<gateway_store::ApiKeyAuthRecord>, gateway_store::StoreError> {
        Ok(None)
    }

    async fn acquire_concurrency(
        &self,
        _key_id: &str,
        _max: u32,
    ) -> Result<gateway_store::ConcurrencyPermit, gateway_store::StoreError> {
        Ok(gateway_store::ConcurrencyPermit::new("test", "slot", None))
    }

    async fn record_billing_delta(
        &self,
        _delta: BillingDelta,
    ) -> Result<(), gateway_store::StoreError> {
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct QaTestFleetStore {
    pub(super) routing: Value,
    pub(super) endpoints: Vec<ApiEndpointRecord>,
}

impl FleetSnapshotStore for QaTestFleetStore {
    fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
        Arc::new(gateway_store::RoutingSnapshot {
            raw: self.routing.clone(),
            ..Default::default()
        })
    }
    fn get_vm(&self, _: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
        None
    }
    fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
        Vec::new()
    }
    fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>> {
        self.endpoints
            .iter()
            .find(|ep| ep.id.as_str() == id)
            .cloned()
            .map(Arc::new)
    }
    fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
        self.endpoints.iter().cloned().map(Arc::new).collect()
    }
    fn read_token_cached(
        &self,
        path: &std::path::Path,
    ) -> Result<Arc<str>, gateway_store::StoreError> {
        Err(gateway_store::StoreError::NotFound(
            path.display().to_string(),
        ))
    }
}

#[derive(Default)]
pub(super) struct QaTestAuthStore;

#[async_trait::async_trait]
impl gateway_store::AuthStore for QaTestAuthStore {
    async fn authenticate_api_key(
        &self,
        _: &str,
    ) -> Result<Option<ApiKeyAuthRecord>, gateway_store::StoreError> {
        Ok(None)
    }
    async fn acquire_concurrency(
        &self,
        key_id: &str,
        _: u32,
    ) -> Result<gateway_store::ConcurrencyPermit, gateway_store::StoreError> {
        Ok(gateway_store::ConcurrencyPermit::new(
            key_id, "slot-1", None,
        ))
    }
    async fn record_billing_delta(
        &self,
        _: gateway_store::BillingDelta,
    ) -> Result<(), gateway_store::StoreError> {
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct QaTestLogSink;

#[async_trait::async_trait]
impl gateway_store::LogSink for QaTestLogSink {
    fn enqueue_usage(&self, _: UsageLogRow) {}
    fn enqueue_attempt(&self, _: gateway_store::RequestAttemptRow) {}
    fn enqueue_debug(&self, _: gateway_store::RequestDebugRow) {}
    fn mark_inflight(&self, _: &str, _: &gateway_store::InflightMeta) {}
    fn clear_inflight(&self, _: &str) {}
    async fn drain(
        &self,
        _: Duration,
    ) -> Result<gateway_store::DrainStats, gateway_store::StoreError> {
        Ok(gateway_store::DrainStats::default())
    }
}

pub(super) struct QaAllowAllGate;

#[async_trait::async_trait]
impl gateway_risk::PreDispatchGate for QaAllowAllGate {
    async fn evaluate(
        &self,
        _: &gateway_risk::PreDispatchInput<'_>,
    ) -> Result<PreDispatchDecision, gateway_risk::RiskError> {
        Ok(PreDispatchDecision::Allow)
    }
}

pub(super) fn make_qa_endpoint(
    id: &str,
    base_url: &str,
    protocol: &str,
    enabled: bool,
) -> ApiEndpointRecord {
    ApiEndpointRecord {
        id: CompactString::from(id),
        node_key: NodeKey::from(format!("api_endpoint:{id}")),
        base_url: base_url.to_owned(),
        api_key: format!("sk-{id}"),
        protocol: CompactString::from(protocol),
        enabled,
        ..Default::default()
    }
}

pub(super) async fn spawn_qa_mock_server<F, Fut, B>(
    handler: F,
) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(http::Request<hyper::body::Incoming>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = http::Response<B>> + Send + 'static,
    B: hyper::body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    use hyper::server::conn::http1 as hyper_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let svc = service_fn(move |req| {
                    let h = Arc::clone(&handler);
                    async move { Ok::<_, std::convert::Infallible>(h(req).await) }
                });
                let _ = hyper_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    (format!("http://{addr}"), handle)
}
