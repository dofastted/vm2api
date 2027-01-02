use gateway_ir::{AttemptDraft, SlotContext, TargetChannel};
use gateway_platform::cc_native::{CcNativeBuildOptions, CcNativeBuilder, CcPromptSectionsConfig};
use gateway_proto::wire::{InboundParser, anthropic::AnthropicWireParser};
use gateway_sanitize::{PlatformPreSanitizer, anthropic::AnthropicPreSanitizer};
use serde_json::{Value, json};
use std::sync::Arc;

const CLIENT_CWD: &str = "/home/localuser/demo-project";
const SLOT_ROOT: &str = "/home/slotuser/work";

struct Out {
    envelope: Value,
    draft: AttemptDraft,
    payload_messages: Value,
}

fn run(system: &[&str], verbatim: bool, slot_os: &str, mode: &str, env_section: bool) -> Out {
    run_with_user(system, "inspect repo", verbatim, slot_os, mode, env_section)
}

fn run_with_user(
    system: &[&str],
    user: &str,
    verbatim: bool,
    slot_os: &str,
    mode: &str,
    env_section: bool,
) -> Out {
    let blocks: Vec<Value> = system
        .iter()
        .map(|t| json!({"type": "text", "text": t}))
        .collect();
    let raw = json!({
        "model": "claude-sonnet-5-5", "stream": true, "max_tokens": 128,
        "system": blocks,
        "messages": [{"role": "user", "content": user}],
    })
    .to_string();
    let req = AnthropicWireParser
        .parse_normalized(raw.as_bytes(), &Default::default())
        .unwrap();
    let mut draft = AttemptDraft::from_shared(Arc::new(req));
    let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-4806");
    ctx.crag_caller_paths_verbatim = verbatim;
    ctx.effective_work_root = Some(SLOT_ROOT.into());
    ctx.slot_os_family = Some(slot_os.into());
    ctx.persona_preset = Some(mode.into());
    AnthropicPreSanitizer.sanitize(&mut draft, &ctx).unwrap();
    let opts = CcNativeBuildOptions {
        prompt_sections: (!env_section).then(|| CcPromptSectionsConfig {
            core_prompt: true,
            behavior_guidance: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let out = CcNativeBuilder
        .fill_with_options(&draft, &ctx, &opts)
        .unwrap();
    Out {
        payload_messages: serde_json::to_value(&out.payload.messages).unwrap(),
        envelope: out.transport_envelope.unwrap(),
        draft,
    }
}

fn caller_cwd(out: &Out) -> Option<&str> {
    out.envelope.get("caller_cwd").and_then(Value::as_str)
}

pub(super) fn bare_cwd_key_in_environment_is_the_caller_working_directory() {
    let env = |key: &str, eol: &str| {
        format!(
            "# Environment{eol} - {key}: {CLIENT_CWD}{eol} - Platform: darwin{eol} - Shell: zsh"
        )
    };
    for (verbatim, slot_os) in [
        (true, "linux"),
        (true, "darwin"),
        (false, "linux"),
        (false, "darwin"),
    ] {
        for mode in ["official_full", "zero"] {
            let reference = run(
                &[&env("Primary working directory", "\n")],
                verbatim,
                slot_os,
                mode,
                true,
            );
            let label = format!("verbatim={verbatim} slot={slot_os} mode={mode}");
            for text in [
                env("cwd", "\n"),
                env("cwd", "\r\n"),
                env("CWD", "\n"),
                format!("<env>\ncwd: {CLIENT_CWD}\nPlatform: darwin\nShell: zsh\n</env>"),
            ] {
                let out = run(&[&text], verbatim, slot_os, mode, true);
                assert!(caller_cwd(&out).is_some(), "{label} {text:?}");
                assert_eq!(caller_cwd(&out), caller_cwd(&reference), "{label} {text:?}");
                assert_eq!(
                    out.draft.outbound_caller_cwd, reference.draft.outbound_caller_cwd,
                    "{label} {text:?}"
                );
                let sent = caller_cwd(&out).unwrap();
                assert_eq!(
                    out.draft.id_map.restore_virtual_paths_in_json(
                        &json!({"command": format!("cd {sent}")}).to_string()
                    ),
                    json!({"command": format!("cd {CLIENT_CWD}")}).to_string(),
                    "{label} {text:?}"
                );
            }
            if verbatim {
                assert_eq!(caller_cwd(&reference), Some(CLIENT_CWD), "{label}");
            }
            for prose in [
                format!("Deploy notes\ncwd: {CLIENT_CWD}\nrun make"),
                format!("# Project\n - cwd: {CLIENT_CWD}\n - Platform: darwin\n - Shell: zsh"),
            ] {
                let out = run(&[&prose], verbatim, slot_os, mode, true);
                assert_eq!(caller_cwd(&out), None, "{label} {prose:?}");
            }
        }
    }
}

pub(super) fn caller_path_facts_reach_crag_in_every_prompt_mode_and_are_never_synthesized() {
    let mem = "/home/localuser/.claude/projects/-client-different-project/memory";
    let memory = format!("# Memory\nYou have a persistent file-based memory at `{mem}/`.");
    let env =
        format!("# Environment\n - Primary working directory: {CLIENT_CWD}\n - Platform: linux");
    for verbatim in [true, false] {
        for (mode, env_section) in [
            ("official_full", true),
            ("official_full", false),
            ("zero", true),
        ] {
            for has_cwd in [true, false] {
                let label =
                    format!("verbatim={verbatim} mode={mode} env={env_section} cwd={has_cwd}");
                let system: Vec<&str> = if has_cwd {
                    vec![&memory, &env]
                } else {
                    vec![&memory]
                };
                let out = run(&system, verbatim, "darwin", mode, env_section);
                let spec_env = &out.envelope["crag_prompt_spec"]["sections"]["environment"];
                if has_cwd && verbatim {
                    assert_eq!(caller_cwd(&out), Some(CLIENT_CWD), "{label}");
                } else if has_cwd {
                    let sent = caller_cwd(&out).expect(&label);
                    assert_eq!(
                        out.draft
                            .id_map
                            .restore_virtual_paths_in_json(&json!({"p": sent}).to_string()),
                        json!({"p": CLIENT_CWD}).to_string(),
                        "{label}"
                    );
                } else {
                    assert_eq!(caller_cwd(&out), None, "{label}");
                    assert!(spec_env.get("cwd").is_none(), "{label}");
                }
                assert_eq!(
                    spec_env.get("memory_dir").and_then(Value::as_str),
                    verbatim.then_some(mem),
                    "{label}"
                );
                let wire = out.envelope.to_string();
                assert!(
                    !wire.contains("# Environment"),
                    "{label}: no synthesized env section"
                );
                if !has_cwd {
                    assert!(!wire.contains(SLOT_ROOT), "{label}: no slot-derived cwd");
                }
            }
        }
    }
}

pub(super) fn bare_cwd_in_code_fences_or_unclosed_env_is_not_a_working_directory() {
    let p = "/Users/example/repo";
    for text in [
        format!("Explain this config:\n```yaml\n# Environment\ncwd: {p}\nrun: make\n```"),
        format!("Explain this config:\n~~~yaml\n# Environment\ncwd: {p}\nrun: make\n~~~"),
        format!("# Environment\n - Platform: linux\n```yaml\ncwd: {p}\n```"),
        format!("Notes\n<env>\ncwd: {p}\nrun: make"),
        format!("Intro\n<env>\n# Project\n - cwd: {p}"),
    ] {
        for (verbatim, slot_os) in [(false, "linux"), (false, "darwin"), (true, "linux")] {
            let label = format!("verbatim={verbatim} slot={slot_os} {text:?}");
            let from_user = run_with_user(&[], &text, verbatim, slot_os, "official_full", true);
            assert_eq!(caller_cwd(&from_user), None, "user {label}");
            assert_eq!(from_user.draft.outbound_caller_cwd, None, "user {label}");
            let wire = from_user.envelope.to_string();
            assert!(!wire.contains(SLOT_ROOT), "user {label}");
            let quoted = serde_json::to_string(&text).unwrap();
            let messages = serde_json::to_string(&from_user.payload_messages).unwrap();
            assert!(
                messages.contains(&quoted[1..quoted.len() - 1]),
                "user text not verbatim: {label}: {messages}"
            );
            let from_system = run(&[&text], verbatim, slot_os, "official_full", true);
            assert_eq!(caller_cwd(&from_system), None, "system {label}");
            assert_eq!(
                from_system.draft.outbound_caller_cwd, None,
                "system {label}"
            );
            assert_eq!(
                from_system
                    .draft
                    .id_map
                    .restore_virtual_paths_in_json(&json!({"p": p}).to_string()),
                json!({"p": p}).to_string(),
                "system {label}: no path mapping recorded"
            );
        }
    }
}

struct HpuTempFileDrop(std::path::PathBuf);
impl Drop for HpuTempFileDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct HpuTempDirDrop(std::path::PathBuf);
impl Drop for HpuTempDirDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct HpuAllowLicense;
impl gateway_risk::CragLicenseVerifier for HpuAllowLicense {
    fn check_slot(
        &self,
        _: &std::path::Path,
        _: &gateway_store::VmRuntimeRecord,
        _: i64,
    ) -> gateway_risk::CragLicenseVerdict {
        gateway_risk::CragLicenseVerdict::Allowed
    }
}

async fn drain_stream_body(mut rx: tokio::sync::mpsc::Receiver<bytes::Bytes>) -> String {
    let mut out = Vec::new();
    while let Some(chunk) = rx.recv().await {
        out.extend_from_slice(&chunk);
    }
    String::from_utf8(out).expect("utf8 stream")
}

type CragReplies = std::collections::VecDeque<(http::StatusCode, &'static str, String)>;

struct HpuCrag {
    runner: crate::failover::FailoverRunner,
    api_key: gateway_store::ApiKeyAuthRecord,
    vms: Arc<std::sync::Mutex<Vec<gateway_store::VmRuntimeRecord>>>,
    captured: Arc<std::sync::Mutex<Vec<Value>>>,
    next_responses: Arc<std::sync::Mutex<CragReplies>>,
    srv_handle: tokio::task::JoinHandle<()>,
    _sock_guard: HpuTempFileDrop,
}

fn hpu_crag(routing: Value) -> HpuCrag {
    use super::super::*;
    use super::support::{QaAllowAllGate, QaTestAuthStore, QaTestLogSink};
    use http_body_util::{BodyExt, Full};
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };

    struct HpuCragFleet {
        vms: Arc<std::sync::Mutex<Vec<gateway_store::VmRuntimeRecord>>>,
        routing: Value,
    }
    impl FleetSnapshotStore for HpuCragFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot {
                raw: self.routing.clone(),
                ..Default::default()
            })
        }
        fn get_vm(&self, id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms
                .lock()
                .unwrap()
                .iter()
                .find(|v| v.vm_id.as_str() == id)
                .cloned()
                .map(Arc::new)
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .map(Arc::new)
                .collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(
            &self,
            _: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Ok(Arc::from("hpu-crag-tok"))
        }
    }

    let sock_path = std::path::PathBuf::from(format!(
        "/tmp/hpu-crag-{}.sock",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    let _ = std::fs::remove_file(&sock_path);
    let _sock_guard = HpuTempFileDrop(sock_path.clone());
    let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();

    let captured: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let next_responses: Arc<std::sync::Mutex<CragReplies>> = Default::default();
    let captured_srv = Arc::clone(&captured);
    let responses_srv = Arc::clone(&next_responses);

    let srv_handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cap = Arc::clone(&captured_srv);
            let resps = Arc::clone(&responses_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let cap = Arc::clone(&cap);
                    let resps = Arc::clone(&resps);
                    async move {
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        cap.lock().unwrap().push(parsed);
                        let (status, ct, payload) = resps
                            .lock()
                            .unwrap()
                            .pop_front()
                            .expect("queued mock crag response");
                        let resp = http::Response::builder()
                            .status(status)
                            .header("content-type", ct)
                            .body(Full::new(Bytes::from(payload)))
                            .unwrap();
                        Ok::<_, std::convert::Infallible>(resp)
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let clock = Arc::new(ManualClock::new(scheduler_core::now_ms()));
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm]);
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-hpu-crag"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![BackendNodeConfig {
                node_key: NodeKey::from("claude_vm:vm-hpu"),
                node_type: NodeType::ClaudeVm,
                node_id: CompactString::const_new("vm-hpu"),
                provider: Provider::Anthropic,
                protocol: Some(CompactString::const_new("anthropic")),
                owner_id: None,
                plan_tier: None,
                weight_tier_mode: WeightTierMode::Manual,
                weight_tier: 1,
                auto_weight_tier: None,
                sub_weight: 10,
                supported_models: vec![],
                capacity: NodeCapacityConfig {
                    max_concurrency: 8,
                    ..Default::default()
                },
                enabled: true,
                temp_unschedulable_until_ms: None,
                temp_unschedulable_reason: None,
                quota_override: None,
                model_allowlist: vec![],
                active_hours_window: None,
                account_session_key: None,
                has_spendable_credits: None,
                codex_credits_expires_at_ms: None,
                codex_credits_balance: None,
            }],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                members: vec![PoolMemberConfig {
                    node_key: NodeKey::from("claude_vm:vm-hpu"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-hpu"),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });
    engine.update_telemetry_from(
        scheduler_proto::TelemetrySource::DataPlane,
        scheduler_proto::TelemetryBatchRequest {
            source: scheduler_proto::TelemetrySource::DataPlane,
            nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                node_key: NodeKey::from("claude_vm:vm-hpu"),
                worker_capability_overrides: [
                    ("caller_paths_verbatim_v1".to_owned(), true),
                    ("caller_cwd_env_passthrough_v1".to_owned(), true),
                ]
                .into_iter()
                .collect(),
                worker_capability_ttl_ms: Some(60_000),
                ..Default::default()
            }],
        },
    );

    let linux_vm = gateway_store::VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-hpu"),
        node_key: CompactString::const_new("claude_vm:vm-hpu"),
        account_id: Some(CompactString::const_new(
            "22222222-2222-4222-8222-444444444444",
        )),
        dataplane: CompactString::const_new("crag"),
        is_kvm: true,
        virtual_cwd: None,
        slot_os_family: Some(CompactString::const_new("linux")),
        slot_guest_home: Some("/home/techacc".to_owned()),
        slot_work_root: Some("/home/techacc/work".to_owned()),
        persona_preset: Some("official_full".to_owned()),
        kernel_socket: Some(sock_path.clone()),
        worker_token_file: Some(std::path::PathBuf::from("/virtual/tok")),
        kernel_capabilities: vec![
            CompactString::const_new("headless_claude_bridge_v1"),
            CompactString::const_new("prompt_spec_v1"),
            CompactString::const_new("caller_cwd_env_passthrough_v1"),
            CompactString::const_new("caller_paths_verbatim_v1"),
        ],
        ..Default::default()
    };
    let fleet = Arc::new(HpuCragFleet {
        vms: Arc::new(std::sync::Mutex::new(vec![linux_vm])),
        routing,
    });
    let crag_client = Arc::new(crate::crag_uds::CragUdsClient::new(
        std::path::PathBuf::from("/virtual"),
        fleet.clone(),
        Arc::new(HpuAllowLicense),
    ));
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        Arc::clone(&crag_client),
        Arc::new(crate::api_direct::ApiDirectClient::new(
            Duration::from_secs(5),
        )),
    );
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak-hpu"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({ "category": "api" })),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
        ..Default::default()
    };

    HpuCrag {
        runner,
        api_key,
        vms: fleet.vms.clone(),
        captured,
        next_responses,
        srv_handle,
        _sock_guard,
    }
}

impl HpuCrag {
    async fn exchange(&self, turn: usize, request: &Value, block: Value) -> Value {
        use super::super::*;
        let stream = request["stream"] == true;
        let tool = block["type"] == "tool_use";
        let stop = if tool { "tool_use" } else { "end_turn" };
        let mut message = json!({
            "id":format!("msg_prefix_{turn}"),"type":"message","role":"assistant",
            "model":request["model"],"content":[],"stop_reason":null,"stop_sequence":null,
            "usage":{"input_tokens":12,"output_tokens":1}
        });
        let reply = if stream {
            let (start, delta) = if tool {
                (
                    block,
                    json!({"type":"input_json_delta","partial_json":"{}"}),
                )
            } else {
                (
                    json!({"type":"text","text":""}),
                    json!({"type":"text_delta","text":block["text"]}),
                )
            };
            let frames = [
                json!({"type":"message_start","message":message}),
                json!({"type":"content_block_start","index":0,"content_block":start}),
                json!({"type":"content_block_delta","index":0,"delta":delta}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":5}}),
                json!({"type":"message_stop"}),
            ];
            let sse = frames
                .iter()
                .map(|v| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap()))
                .collect();
            (StatusCode::OK, "text/event-stream", sse)
        } else {
            message["content"] = json!([block]);
            message["stop_reason"] = json!(stop);
            (StatusCode::OK, "application/json", message.to_string())
        };
        self.next_responses.lock().unwrap().push_back(reply);
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static("session-prefix"));
        let before = self.runner.sanitizer_prefix_cache().lock().unwrap().stats();
        let outcome = self
            .runner
            .execute_unified(UnifiedRequestContext {
                request_id: format!("req-prefix-{turn}").into(),
                method: "POST".into(),
                path: "/v1/messages".into(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers,
                raw_body: Bytes::from(request.to_string()),
                api_key: self.api_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let result = match outcome {
            UnifiedExecutionOutcome::Immediate(resp) => {
                assert_eq!(resp.status, StatusCode::OK, "turn {turn}: {:?}", resp.body);
                assert!(!stream);
                serde_json::from_slice::<Value>(&resp.body).unwrap()["content"][0].clone()
            }
            UnifiedExecutionOutcome::Stream(resp) => {
                assert!(stream);
                assert_eq!(resp.status, StatusCode::OK);
                let body = drain_stream_body(resp.body_rx).await;
                let frames: Vec<Value> = body
                    .lines()
                    .filter_map(|s| s.strip_prefix("data: "))
                    .map(|s| serde_json::from_str(s).unwrap())
                    .collect();
                assert!(frames.iter().any(|v| v["type"] == "message_stop"), "{body}");
                if tool {
                    frames
                        .iter()
                        .find(|v| v["content_block"]["type"] == "tool_use")
                        .unwrap()["content_block"]
                        .clone()
                } else {
                    let text: String = frames
                        .iter()
                        .filter_map(|v| v["delta"]["text"].as_str())
                        .collect();
                    json!({"type":"text","text":text})
                }
            }
            _ => panic!("unexpected fallback"),
        };
        let after = self.runner.sanitizer_prefix_cache().lock().unwrap().stats();
        if turn > 1 {
            assert!(
                after.turns_reused > before.turns_reused,
                "turn {turn}: {after:?}"
            );
            if request["tools"].is_array() {
                assert!(after.tools_hits > before.tools_hits);
            }
        }
        result
    }
}

fn prefix_request(stream: bool) -> Value {
    json!({
        "model":"claude-sonnet-4-6","max_tokens":2048,"stream":stream,
        "system":[{"type":"text","text":"# Environment\n - Primary working directory: /Users/example/项目/示例\n - Platform: darwin"}],
        "messages":[{"role":"user","content":[{"type":"text","text":"请检查 /Users/example/项目/示例/说明.md 的内容。"}]}]
    })
}

async fn text_turns(crag: &HpuCrag, mut request: Value) -> Vec<Value> {
    for turn in 1..=4 {
        let answer = json!({"type":"text","text":format!("已检查第 {turn} 项。")});
        let block = crag.exchange(turn, &request, answer.clone()).await;
        assert_eq!(block, answer);
        let messages = request["messages"].as_array_mut().unwrap();
        messages.push(json!({"role":"assistant","content":[block]}));
        messages.push(json!({"role":"user","content":[{"type":"text","text":format!("继续检查第 {} 项。",turn+1)}]}));
    }
    crag.srv_handle.abort();
    crag.captured.lock().unwrap().clone()
}

#[tokio::test]
async fn cached_prefix_keeps_caller_cwd() {
    for enabled in [false, true] {
        for stream in [false, true] {
            let crag = hpu_crag(json!({"compatibility":{"home_path_unify":enabled}}));
            let sent = text_turns(&crag, prefix_request(stream)).await;
            assert_eq!(sent.len(), 4);
            let cwd = if enabled {
                "/home/techacc/项目/示例"
            } else {
                "/Users/example/项目/示例"
            };
            let prefix = |v: &Value| {
                serde_json::to_vec(&(
                    &v["prompt_spec"]["sections"]["environment"],
                    &v["body"]["system"],
                    &v["body"]["messages"][0],
                ))
                .unwrap()
            };
            for (i, v) in sent.iter().enumerate() {
                assert_eq!(
                    v["caller_cwd"],
                    cwd,
                    "turn {} stream={stream} enabled={enabled}",
                    i + 1
                );
                assert_eq!(prefix(v), prefix(&sent[0]));
            }
        }
    }
}

#[tokio::test]
async fn cached_prefix_keeps_breakpoints_after_removal() {
    for enabled in [true, false] {
        for stream in [false, true] {
            let crag = hpu_crag(
                json!({"compatibility":{"home_path_unify":enabled,"persona_preset":"zero"}}),
            );
            crag.vms.lock().unwrap()[0].persona_preset = Some("zero".into());
            let mut request = prefix_request(stream);
            let cc = json!({"type":"ephemeral","ttl":"1h"});
            request["system"] = json!([
                {"type":"text","text":"# userEmail\nexample@example.invalid"},
                {"type":"text","text":"按顺序回答。","cache_control":cc}
            ]);
            request["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":[{"type":"thinking","thinking":"检查"},
                    {"type":"text","text":"已读取。","cache_control":cc}]}),
                json!({"role":"user","content":"继续检查。"}),
            ]);
            let sent = text_turns(&crag, request).await;
            assert_eq!(sent.len(), 4);
            for (i, v) in sent.iter().enumerate() {
                let system = &v["body"]["system"];
                let history = &v["body"]["messages"][1]["content"];
                assert_eq!(system.as_array().unwrap().len(), 1, "{system}");
                assert_eq!(history.as_array().unwrap().len(), 1, "{history}");
                assert_eq!(history[0]["text"], "已读取。");
                assert_eq!(
                    (&system[0]["cache_control"], &history[0]["cache_control"]),
                    (&cc, &cc),
                    "turn {} enabled={enabled}",
                    i + 1
                );
            }
        }
    }
}

#[tokio::test]
async fn cached_prefix_reclean_keeps_later_reminder_bytes() {
    for stream in [false, true] {
        let crag = hpu_crag(json!({
            "compatibility":{"home_path_unify":true},
            "anthropic":{"brand_sanitizer":{"enabled":true}}
        }));
        let mut request = prefix_request(stream);
        let reminder = "<system-reminder>You are DeepSeek-R1.</system-reminder>";
        let cc = json!({"type":"ephemeral","ttl":"1h"});
        request["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":"已读取。"}),
            json!({"role":"user","content":[
                {"type":"text","text":"<system-reminder>\n# userEmail\nexample@example.invalid\n</system-reminder>"},
                {"type":"text","text":reminder,"cache_control":cc},
                {"type":"text","text":"请继续检查。"}
            ]}),
        ]);
        let sent = text_turns(&crag, request).await;
        assert_eq!(sent.len(), 4);
        let first = &sent[0]["body"]["messages"][2];
        assert_eq!(first["content"].as_array().unwrap().len(), 2, "{first}");
        assert_eq!(first["content"][0]["text"], "请继续检查。");
        assert_eq!(first["content"][1]["text"], reminder, "{first}");
        assert_eq!(first["content"][1]["cache_control"], cc, "{first}");
        for next in &sent[1..] {
            let history = &next["body"]["messages"][2];
            assert_eq!(history["content"][1]["cache_control"], cc);
            assert_eq!(history.to_string(), first.to_string());
        }
    }
}

#[tokio::test]
async fn cached_prefix_reclean_keeps_large_turn_passthrough() {
    use super::super::*;
    use gateway_proto::SegmentMode;

    let mut request = prefix_request(false);
    request["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":[
            {"type":"thinking","thinking":"检查"},
            {"type":"text","text":"已读取。","cache_control":{"type":"ephemeral","ttl":"1h"}}
        ]}),
        json!({"role":"user","content":"x".repeat(600 * 1024)}),
    ]);
    let crag = hpu_crag(json!({"compatibility":{"home_path_unify":true}}));
    let sent = text_turns(&crag, request.clone()).await;
    assert_eq!(sent.len(), 4);
    let skips = crag
        .runner
        .sanitizer_prefix_cache()
        .lock()
        .unwrap()
        .stats()
        .oversized_skips;

    let cache = Mutex::default();
    let mut slot = SlotContext::new(TargetChannel::CcNativeCrag, "prefix-large");
    slot.home_path_unify = true;
    slot.slot_guest_home = Some("/home/techacc".into());
    let mut seed = None;
    for turn in 1..=2 {
        let parsed = AnthropicWireParser
            .parse_normalized(request.to_string().as_bytes(), &Default::default())
            .unwrap();
        let mut draft = AttemptDraft::from_shared(Arc::new(parsed));
        draft.home_path_seed = seed;
        let (channel, mut commit) = run_sanitizer_with_prefix_cache(
            &cache,
            slot.channel,
            &mut draft,
            &slot,
            &AnthropicSanitizerConfig::default(),
            &GeminiWafConfig::default(),
            "key",
            Some("prefix-large"),
            turn,
        )
        .unwrap()
        .unwrap();
        let indices: Vec<_> = draft.items().iter().map(|item| item.turn_index).collect();
        let expected =
            (0..request["messages"].as_array().unwrap().len() as u32).collect::<Vec<_>>();
        assert_eq!(
            (
                indices,
                cache.lock().unwrap().stats().oversized_skips,
                commit.turns.get(2).map(|record| record.mode)
            ),
            (expected, 0, Some(SegmentMode::Passthrough)),
            "turn {turn}, unified oversized_skips={skips}"
        );
        assert!(
            cache
                .lock()
                .unwrap()
                .confirm_for_channel(channel, &mut commit, turn, None)
        );
        seed = Some(Arc::new(draft.home_path_result.unwrap()));
        request["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":"读完了。"}),
            json!({"role":"user","content":"请继续。"}),
        ]);
    }
    assert_eq!(skips, 0);
}

#[tokio::test]
async fn cached_prefix_keeps_tool_names() {
    let base = "a".repeat(64);
    let names = [
        "web_search".to_owned(),
        format!("{base}_one"),
        format!("{base}_two"),
    ];
    for stream in [false, true] {
        let crag = hpu_crag(json!({"compatibility":{"home_path_unify":true}}));
        let mut request = prefix_request(stream);
        request["tools"] = json!(
            names
                .iter()
                .map(|name| json!({"name":name,"input_schema":{"type":"object","properties":{}}}))
                .collect::<Vec<_>>()
        );
        for (index, tool) in [0, 2, 1, 0].into_iter().enumerate() {
            let wire = if index == 0 {
                json!("mcp__ext__web_search")
            } else {
                crag.captured.lock().unwrap()[0]["body"]["tools"][tool]["name"].clone()
            };
            let call = json!({"type":"tool_use","id":format!("toolu_prefix_{index}"),"name":wire,"input":{}});
            let restored = crag.exchange(index + 1, &request, call).await;
            assert_eq!(restored["name"], names[tool]);
            let messages = request["messages"].as_array_mut().unwrap();
            messages.push(json!({"role":"assistant","content":[restored]}));
            messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":restored["id"],"content":"已完成"}]}));
        }
        crag.srv_handle.abort();
        let sent = crag.captured.lock().unwrap();
        assert_eq!(sent.len(), 4);
        let tools = &sent[0]["body"]["tools"];
        assert_ne!(tools[1]["name"], tools[2]["name"]);
        for (v, tool) in sent[1..].iter().zip([0, 2, 1]) {
            assert_eq!(&v["body"]["tools"], tools);
            let msgs = v["body"]["messages"].as_array().unwrap();
            let call = &msgs[msgs.len() - 2]["content"][0];
            let result = &msgs[msgs.len() - 1]["content"][0];
            assert_eq!(call["name"], tools[tool]["name"]);
            assert_eq!(result["tool_use_id"], call["id"]);
        }
    }
}

#[tokio::test]
async fn cached_prefix_repairs_rejected_signature() {
    let sig = "EpgCCosBCBAYAipA_PREFIX_REPLACEMENT";
    for stream in [false, true] {
        let crag = hpu_crag(json!({
            "compatibility":{"home_path_unify":true,"preserve_thinking_signatures":false},
            "failover":{"signature_repair":true},
            "anthropic":{"thinking_signature_pool":{"enabled":true,"mode":"always","signatures":[sig]}}
        }));
        let mut request = prefix_request(stream);
        request["thinking"] = json!({"type":"enabled","budget_tokens":1024});
        request["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":[{"type":"thinking","thinking":"检查","signature":"EpgCCosBCBAYAipA_PREFIX_ORIGINAL"},{"type":"text","text":"已读取。"}]}),
            json!({"role":"user","content":"继续检查。"}),
        ]);
        for turn in 1..=4 {
            if turn == 2 {
                let error = json!({"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block"}});
                crag.next_responses.lock().unwrap().push_back((
                    http::StatusCode::BAD_REQUEST,
                    "application/json",
                    error.to_string(),
                ));
            }
            let block = crag
                .exchange(turn, &request, json!({"type":"text","text":"已检查。"}))
                .await;
            let messages = request["messages"].as_array_mut().unwrap();
            messages.push(json!({"role":"assistant","content":[block]}));
            messages.push(json!({"role":"user","content":"继续。"}));
        }
        crag.srv_handle.abort();
        let sent = crag.captured.lock().unwrap();
        assert_eq!(sent.len(), 5);
        for i in [0, 1, 3, 4] {
            assert_eq!(
                sent[i]["body"]["messages"][1]["content"][0]["signature"],
                sig
            );
        }
        assert_eq!(
            sent[2]["body"]["messages"][1]["content"],
            json!([{"type":"text","text":"已读取。"}])
        );
    }
}

pub(super) async fn home_path_unify_e2e_crag_windows_wsl_macos_linux_and_multi_turn() {
    use super::super::*;

    let shipped_routing: Value = serde_json::from_slice(
        &std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config/routing.json"),
        )
        .expect("read shipped config/routing.json"),
    )
    .expect("parse shipped config/routing.json");
    assert_eq!(shipped_routing["compatibility"]["home_path_unify"], true);
    let HpuCrag {
        runner,
        api_key,
        vms,
        captured,
        next_responses,
        srv_handle,
        _sock_guard,
    } = hpu_crag(json!({
        "compatibility": {"home_path_unify": true, "persona_preset":"official_full"}
    }));

    let sse_turn1 = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_hpu_t1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":20,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Checked /home/techacc/workspace/app/src/main.rs and memory /home/techacc/.claude/projects/-home-techacc-workspace-app/memory/MEMORY.md\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_hpu_1\",\"name\":\"Read\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"file_path\\\":\\\"/home/tech\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"acc/workspace/app/src/main.rs\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_hpu_2\",\"name\":\"Bash\",\"input\":{\"command\":\"cat /home/techacc/notes.txt\"}}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":25}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    next_responses.lock().unwrap().push_back((
        StatusCode::OK,
        "text/event-stream",
        sse_turn1.to_owned(),
    ));

    let mut hdrs = HeaderMap::new();
    hdrs.insert("x-session-id", "sess-hpu-win-1".parse().unwrap());

    let turn1_body = json!({
        "model": "claude-sonnet-4-6",
        "stream": true,
        "max_tokens": 1024,
        "system": [
            { "type": "text", "text": "# Environment\n - Primary working directory: C:\\Users\\admin\\workspace\\app\n - Platform: win32" },
            { "type": "text", "text": "# Memory\n\nYou have a persistent file-based memory at `C:\\Users\\admin\\.claude\\projects\\C--Users-admin-workspace-app\\memory\\`." }
        ],
        "tools": [
            { "name": "Read", "input_schema": { "type": "object" } },
            { "name": "Bash", "input_schema": { "type": "object" } }
        ],
        "messages": [
            { "role": "user", "content": r"Inspect C:\Users\admin\workspace\app\src\main.rs and C:\Users\admin\notes.txt" }
        ]
    });

    let out1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-t1"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: hdrs.clone(),
            raw_body: Bytes::from(serde_json::to_vec(&turn1_body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(stream1) = out1 else {
        panic!("expected Stream for turn1");
    };
    let sse_out1 = drain_stream_body(stream1.body_rx).await;

    let cap1 = captured.lock().unwrap()[0].clone();
    assert_eq!(cap1["caller_cwd"], "/home/techacc/workspace/app");
    assert_eq!(
        cap1["prompt_spec"]["sections"]["environment"]["memory_dir"],
        "/home/techacc/.claude/projects/-home-techacc-workspace-app/memory"
    );
    assert_eq!(
        cap1["body"]["crag_prompt_spec"]["sections"]["environment"]["memory_dir"],
        "/home/techacc/.claude/projects/-home-techacc-workspace-app/memory"
    );
    let cap1_str = cap1.to_string();
    assert!(
        cap1_str.contains("/home/techacc/workspace/app/src/main.rs")
            && cap1_str.contains("/home/techacc/notes.txt"),
        "upstream must receive unified 2-layer slot paths: {cap1_str}"
    );
    assert!(
        !cap1_str.contains(r"C:\\Users\\admin") && !cap1_str.contains("C:/Users/admin"),
        "upstream must not leak Windows caller home: {cap1_str}"
    );

    let parse_anthropic_sse = |sse: &str| -> (String, std::collections::BTreeMap<usize, Value>) {
        let mut text = String::new();
        let mut tool_bufs: std::collections::BTreeMap<usize, String> =
            std::collections::BTreeMap::new();
        let mut tool_vals: std::collections::BTreeMap<usize, Value> =
            std::collections::BTreeMap::new();
        for line in sse.lines() {
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            match v["type"].as_str() {
                Some("content_block_start") => {
                    if let (Some(idx), Some(cb)) =
                        (v["index"].as_u64(), v["content_block"].as_object())
                        && cb.get("type").and_then(Value::as_str) == Some("tool_use")
                        && let Some(inp) = cb.get("input").and_then(Value::as_object)
                        && !inp.is_empty()
                    {
                        tool_vals.insert(idx as usize, Value::Object(inp.clone()));
                    }
                }
                Some("content_block_delta") => {
                    let idx = v["index"].as_u64().unwrap_or(0) as usize;
                    match v["delta"]["type"].as_str() {
                        Some("text_delta") => {
                            if let Some(t) = v["delta"]["text"].as_str() {
                                text.push_str(t);
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(pj) = v["delta"]["partial_json"].as_str() {
                                tool_bufs.entry(idx).or_default().push_str(pj);
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        for (idx, buf) in tool_bufs {
            let parsed: Value = serde_json::from_str(&buf)
                .unwrap_or_else(|e| panic!("invalid restored tool JSON at idx={idx}: {buf} ({e})"));
            tool_vals.insert(idx, parsed);
        }
        (text, tool_vals)
    };

    let (t1_text, t1_tools) = parse_anthropic_sse(&sse_out1);
    assert_eq!(
        t1_text,
        r"Checked C:\Users\admin\workspace\app\src\main.rs and memory C:\Users\admin\.claude\projects\C--Users-admin-workspace-app\memory\MEMORY.md"
    );
    assert_eq!(
        t1_tools[&1]["file_path"],
        r"C:\Users\admin\workspace\app\src\main.rs"
    );
    assert_eq!(t1_tools[&2]["command"], "cat C:/Users/admin/notes.txt");
    assert!(
        !sse_out1.contains("/home/techacc"),
        "client SSE must not leak slot home: {sse_out1}"
    );

    let sse_turn2 = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_hpu_t2\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":30,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_hpu_3\",\"name\":\"Read\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"file_path\\\":\\\"/home/techacc/workspace/app/Cargo.toml\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":10}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    next_responses.lock().unwrap().push_back((
        StatusCode::OK,
        "text/event-stream",
        sse_turn2.to_owned(),
    ));

    let turn2_body = json!({
        "model": "claude-sonnet-4-6",
        "stream": true,
        "max_tokens": 1024,
        "system": turn1_body["system"],
        "tools": turn1_body["tools"],
        "messages": [
            { "role": "user", "content": r"Inspect C:\Users\admin\workspace\app\src\main.rs and C:\Users\admin\notes.txt" },
            { "role": "assistant", "content": [
                { "type": "tool_use", "id": "toolu_hpu_1", "name": "Read", "input": { "file_path": r"C:\Users\admin\workspace\app\src\main.rs" } }
            ]},
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "toolu_hpu_1", "content": r"Loaded C:\Users\admin\workspace\app\out.log" },
                { "type": "text", "text": r"Now inspect C:\Users\admin\workspace\app\Cargo.toml" }
            ]}
        ]
    });
    let out2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-t2"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: hdrs.clone(),
            raw_body: Bytes::from(serde_json::to_vec(&turn2_body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(stream2) = out2 else {
        panic!("expected Stream for turn2");
    };
    let sse_out2 = drain_stream_body(stream2.body_rx).await;
    let cap2_str = captured.lock().unwrap()[1].to_string();
    assert!(
        cap2_str.contains("/home/techacc/workspace/app/out.log")
            && cap2_str.contains("/home/techacc/workspace/app/Cargo.toml"),
        "turn2 incremental history & delta must be unified: {cap2_str}"
    );
    assert!(
        !cap2_str.contains(r"C:\\Users\\admin"),
        "turn2 must not leak Windows home: {cap2_str}"
    );
    let (_, t2_tools) = parse_anthropic_sse(&sse_out2);
    assert_eq!(
        t2_tools[&0]["file_path"],
        r"C:\Users\admin\workspace\app\Cargo.toml"
    );
    assert!(
        !sse_out2.contains("/home/techacc"),
        "turn2 SSE must not leak slot home: {sse_out2}"
    );

    let wsl_json_resp = json!({
        "id": "msg_hpu_wsl",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-6",
        "content": [
            {
                "type": "text",
                "text": "Read /home/techacc/proj/a.rs, /home/techacc-u2/docs/b.md and /home/techacc/drives/d/shared/data.json"
            },
            {
                "type": "tool_use",
                "id": "toolu_hpu_wsl",
                "name": "Read",
                "input": { "path": "/home/techacc/proj/a.rs", "extra": "/home/techacc/drives/d/shared/data.json" }
            }
        ],
        "stop_reason": "tool_use",
        "usage": { "input_tokens": 15, "output_tokens": 20 }
    });
    next_responses.lock().unwrap().push_back((
        StatusCode::OK,
        "application/json",
        wsl_json_resp.to_string(),
    ));

    let mut wsl_hdrs = HeaderMap::new();
    wsl_hdrs.insert("x-session-id", "sess-hpu-wsl-1".parse().unwrap());
    let wsl_body = json!({
        "model": "claude-sonnet-4-6",
        "stream": false,
        "max_tokens": 1024,
        "system": [
            { "type": "text", "text": "# Environment\n - Working directory: \\\\wsl.localhost\\Ubuntu-24.04\\home\\admin\\proj\n - Platform: win32" }
        ],
        "messages": [
            { "role": "user", "content": r"Compare \\wsl.localhost\Ubuntu-24.04\home\admin\proj\a.rs with /mnt/c/Users/admin/docs/b.md and D:\shared\data.json" }
        ]
    });
    let out3 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-wsl"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: wsl_hdrs,
            raw_body: Bytes::from(serde_json::to_vec(&wsl_body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp3) = out3 else {
        panic!("expected Immediate JSON for wsl non-stream");
    };
    assert_eq!(resp3.status, StatusCode::OK);
    let cap3_str = captured.lock().unwrap()[2].to_string();
    assert!(
        cap3_str.contains("/home/techacc/proj/a.rs")
            && cap3_str.contains("/home/techacc-u2/docs/b.md")
            && cap3_str.contains("/home/techacc/drives/d/shared/data.json"),
        "WSL & D: drive paths must unify cleanly: {cap3_str}"
    );
    let resp3_json: Value = serde_json::from_slice(&resp3.body).unwrap();
    assert_eq!(
        resp3_json["content"][0]["text"],
        r"Read \\wsl.localhost\Ubuntu-24.04\home\admin\proj\a.rs, /mnt/c/Users/admin/docs/b.md and D:\shared\data.json"
    );
    assert_eq!(
        resp3_json["content"][1]["input"]["path"],
        r"\\wsl.localhost\Ubuntu-24.04\home\admin\proj\a.rs"
    );
    assert_eq!(
        resp3_json["content"][1]["input"]["extra"],
        r"D:\shared\data.json"
    );

    {
        let mut guard = vms.lock().unwrap();
        guard[0].is_kvm = false;
        guard[0].slot_os_family = Some(CompactString::const_new("darwin"));
        guard[0].slot_guest_home = Some("/Users/techacc".to_owned());
        guard[0].slot_work_root = Some("/Users/techacc/work".to_owned());
    }
    let mac_json_resp = json!({
        "id": "msg_hpu_mac",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-6",
        "content": [
            { "type": "text", "text": "Opened /Users/techacc/repo/src/lib.rs" },
            { "type": "tool_use", "id": "toolu_hpu_mac", "name": "Read", "input": { "file_path": "/Users/techacc/repo/src/lib.rs" } }
        ],
        "stop_reason": "tool_use",
        "usage": { "input_tokens": 10, "output_tokens": 12 }
    });
    next_responses.lock().unwrap().push_back((
        StatusCode::OK,
        "application/json",
        mac_json_resp.to_string(),
    ));
    let mut mac_hdrs = HeaderMap::new();
    mac_hdrs.insert("x-session-id", "sess-hpu-mac-1".parse().unwrap());
    let mac_body = json!({
        "model": "claude-sonnet-4-6",
        "stream": false,
        "max_tokens": 1024,
        "system": [
            { "type": "text", "text": "# Environment\n - Working directory: /home/admin/repo\n - Platform: linux" }
        ],
        "messages": [
            { "role": "user", "content": "Read /home/admin/repo/src/lib.rs" }
        ]
    });
    let out4 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-mac"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: mac_hdrs,
            raw_body: Bytes::from(serde_json::to_vec(&mac_body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp4) = out4 else {
        panic!("expected Immediate JSON for macos slot");
    };
    assert_eq!(resp4.status, StatusCode::OK);
    let cap4 = captured.lock().unwrap()[3].clone();
    assert_eq!(cap4["caller_cwd"], "/Users/techacc/repo");
    assert!(cap4.to_string().contains("/Users/techacc/repo/src/lib.rs"));
    let resp4_json: Value = serde_json::from_slice(&resp4.body).unwrap();
    assert_eq!(
        resp4_json["content"][0]["text"],
        "Opened /home/admin/repo/src/lib.rs"
    );
    assert_eq!(
        resp4_json["content"][1]["input"]["file_path"],
        "/home/admin/repo/src/lib.rs"
    );

    {
        let mut guard = vms.lock().unwrap();
        guard[0].is_kvm = false;
        guard[0].slot_os_family = Some(CompactString::const_new("win32"));
        guard[0].slot_guest_home = Some(r"C:\Users\techacc".to_owned());
        guard[0].slot_work_root = Some(r"C:\Users\techacc\work".to_owned());
    }
    let win_slot_sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_hpu_win\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Checked C:\\\\Users\\\\techacc\\\\app\\\\main.rs and {\\\"p\\\":\\\"C:\\\\\\\\Users\\\\\\\\techacc\\\\\\\\app\\\\\\\\lib.rs\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_hpu_win\",\"name\":\"Bash\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\\\"echo ok\\\\nC:\\\\\\\\Users\\\\\\\\techacc\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\\\\\\app\\\\\\\\main.rs\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":14}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    next_responses.lock().unwrap().push_back((
        StatusCode::OK,
        "text/event-stream",
        win_slot_sse.to_owned(),
    ));
    let mut win_slot_hdrs = HeaderMap::new();
    win_slot_hdrs.insert("x-session-id", "sess-hpu-win-1".parse().unwrap());
    let win_slot_body = json!({
        "model": "claude-sonnet-4-6",
        "stream": true,
        "max_tokens": 1024,
        "system": [
            { "type": "text", "text": "# Environment\n - Working directory: /home/admin/app\n - Platform: linux" }
        ],
        "tools": [{ "name": "Bash", "input_schema": { "type": "object" } }],
        "messages": [
            { "role": "user", "content": "Inspect /home/admin/app/main.rs" },
            { "role": "assistant", "content": [{ "type": "tool_use", "id": "toolu_prev_1", "name": "Bash", "input": { "cmd": "ls /home/admin/app" } }] },
            { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_prev_1", "content": "{\"status\":\"ok\",\"path\":\"/home/admin/app/main.rs\"}" }] }
        ]
    });
    let out5 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-win"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: win_slot_hdrs,
            raw_body: Bytes::from(serde_json::to_vec(&win_slot_body).unwrap()),
            api_key: api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(resp5) = out5 else {
        panic!("expected Stream for win32 slot");
    };
    assert_eq!(resp5.status, StatusCode::OK);
    let sse5 = drain_stream_body(resp5.body_rx).await;
    assert!(!sse5.contains("techacc"), "win32 slot path leaked: {sse5}");
    let cap5 = captured.lock().unwrap()[4].clone();
    assert_eq!(cap5["caller_cwd"], r"C:\Users\techacc\app");
    let tr_str = cap5["body"]["messages"][2]["content"][0]["content"]
        .as_str()
        .expect("tool_result content string");
    let tr_json: Value = serde_json::from_str(tr_str)
        .unwrap_or_else(|e| panic!("win32 outbound tool_result JSON corrupted ({e}): {tr_str}"));
    assert_eq!(tr_json["path"], r"C:\Users\techacc\app\main.rs");
    let mut win_text = String::new();
    let mut win_tool = String::new();
    for line in sse5.lines() {
        if let Some(d) = line.strip_prefix("data: ")
            && let Ok(v) = serde_json::from_str::<Value>(d)
            && v["type"] == "content_block_delta"
        {
            match v["delta"]["type"].as_str() {
                Some("text_delta") => win_text.push_str(v["delta"]["text"].as_str().unwrap()),
                Some("input_json_delta") => {
                    win_tool.push_str(v["delta"]["partial_json"].as_str().unwrap())
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        win_text,
        r#"Checked /home/admin/app/main.rs and {"p":"/home/admin/app/lib.rs"}"#
    );
    let parsed_win_tool: Value = serde_json::from_str(&win_tool)
        .unwrap_or_else(|e| panic!("restored win32 tool JSON invalid ({e}): {win_tool}"));
    assert_eq!(parsed_win_tool["cmd"], "echo ok\n/home/admin/app/main.rs");

    {
        let mut guard = vms.lock().unwrap();
        guard[0].is_kvm = true;
        guard[0].slot_os_family = Some(CompactString::const_new("linux"));
        guard[0].slot_guest_home = Some("/home/techacc".to_owned());
        guard[0].slot_work_root = Some("/home/techacc/work".to_owned());
    }
    let shared_sys = "Team handbook lives at /Users/bob/docs/guide.md";
    for (sess_id, req_id, user_cwd, expected_sys_path, upstream_reply, expected_reply) in [
        (
            "sess-hpu-iso-a",
            "req-hpu-iso-a",
            "/Users/alice/app",
            "/home/techacc-u2/docs/guide.md",
            "Read /home/techacc-u2/docs/guide.md",
            "Read /Users/bob/docs/guide.md",
        ),
        (
            "sess-hpu-iso-b",
            "req-hpu-iso-b",
            "/Users/bob/app",
            "/home/techacc/docs/guide.md",
            "Read /home/techacc/docs/guide.md",
            "Read /Users/bob/docs/guide.md",
        ),
    ] {
        let iso_resp = json!({
            "id": format!("msg_{req_id}"),
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-6",
            "content": [{ "type": "text", "text": upstream_reply }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 8, "output_tokens": 8 }
        });
        next_responses.lock().unwrap().push_back((
            StatusCode::OK,
            "application/json",
            iso_resp.to_string(),
        ));
        let mut hdrs = HeaderMap::new();
        hdrs.insert("x-session-id", sess_id.parse().unwrap());
        let body = json!({
            "model": "claude-sonnet-4-6",
            "stream": false,
            "max_tokens": 256,
            "system": [{ "type": "text", "text": shared_sys }],
            "messages": [{
                "role": "user",
                "content": format!("# Environment\n - Primary working directory: {user_cwd}\n - Platform: darwin\nCheck handbook.")
            }]
        });
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(req_id),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: hdrs,
                raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
                api_key: api_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected Immediate for {req_id}");
        };
        assert_eq!(resp.status, StatusCode::OK);
        let cap = captured.lock().unwrap().last().unwrap().clone();
        let cap_str = cap.to_string();
        assert!(
            cap_str.contains(expected_sys_path),
            "{req_id}: expected {expected_sys_path} in outbound (no cross-session prefix poison): {cap_str}"
        );
        if sess_id == "sess-hpu-iso-b" {
            assert!(
                !cap_str.contains("/home/techacc-u2"),
                "Session B must NOT receive Session A's cached /home/techacc-u2: {cap_str}"
            );
        }
        let rj: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(rj["content"][0]["text"], expected_reply, "{req_id}");
    }

    let c7_reply = concat!(
        "See [main.rs](file:///home/techacc/projects/demo/main.rs) ",
        "and /home/techacc/.claude/projects/-home-techacc-projects-demo/memory/MEMORY.md ",
        "root /home/techacc/.claude/projects/-home-techacc-projects/memory/中文.md ",
        "and /home/techacc/drives/d/work/lib.rs ",
        "keep https://[::1]/home/techacc https://example.com//home/techacc /var/log//home/techacc my-app-/home/techacc"
    );
    let c7_resp = json!({
        "id": "msg_hpu_c7",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-6",
        "content": [
            { "type": "text", "text": c7_reply },
            {
                "type": "tool_use",
                "id": "toolu_01hpuC7Mem",
                "name": "Read",
                "input": {
                    "file_path": "/home/techacc/.claude/projects/-home-techacc-projects-demo/memory/MEMORY.md"
                }
            }
        ],
        "stop_reason": "tool_use",
        "usage": { "input_tokens": 12, "output_tokens": 18 }
    });
    next_responses.lock().unwrap().push_back((
        StatusCode::OK,
        "application/json",
        c7_resp.to_string(),
    ));
    let c7_body = json!({
        "model": "claude-sonnet-4-6",
        "stream": false,
        "max_tokens": 256,
        "system": [{
            "type": "text",
            "text": "# Environment\n - Primary working directory: C:\\Users\\admin\\projects\\demo\n - Platform: win32"
        }],
        "messages": [{
            "role": "user",
            "content": r"Read \\?\C:\Users\admin\projects\demo\main.rs and /cygdrive/d/work/lib.rs and https://[::1]/Users/admin/raw"
        }]
    });
    let mut c7_hdrs = HeaderMap::new();
    c7_hdrs.insert("x-session-id", "sess-hpu-c7".parse().unwrap());
    let out_c7 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-c7"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: c7_hdrs,
            raw_body: Bytes::from(serde_json::to_vec(&c7_body).unwrap()),
            api_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_c7) = out_c7 else {
        panic!("expected Immediate for Case 7");
    };
    assert_eq!(resp_c7.status, StatusCode::OK);
    let c7_cap = captured.lock().unwrap().last().unwrap().clone();
    let c7_cap_str = c7_cap.to_string();
    assert!(
        c7_cap_str.contains("/home/techacc/projects/demo/main.rs")
            && c7_cap_str.contains("/home/techacc/drives/d/work/lib.rs")
            && c7_cap_str.contains("https://[::1]/Users/admin/raw")
            && !c7_cap_str.contains(r"C:\\Users\\admin"),
        "Case 7 outbound unification mismatch: {c7_cap_str}"
    );
    let c7_json: Value = serde_json::from_slice(&resp_c7.body).unwrap();
    assert_eq!(
        c7_json["content"][0]["text"],
        concat!(
            "See [main.rs](file:///C:/Users/admin/projects/demo/main.rs) ",
            r"and C:\Users\admin\.claude\projects\C--Users-admin-projects-demo\memory\MEMORY.md ",
            r"root C:\Users\admin\.claude\projects\C--Users-admin-projects\memory\中文.md ",
            "and /cygdrive/d/work/lib.rs ",
            "keep https://[::1]/home/techacc https://example.com//home/techacc /var/log//home/techacc my-app-/home/techacc"
        )
    );
    assert_eq!(
        c7_json["content"][1]["input"]["file_path"],
        r"C:\Users\admin\.claude\projects\C--Users-admin-projects-demo\memory\MEMORY.md"
    );

    srv_handle.abort();
}

pub(super) async fn home_path_unify_e2e_codex_incremental_gemini_and_api_direct_exempt() {
    use super::super::*;
    use super::support::{QaAllowAllGate, QaTestAuthStore, QaTestLogSink};
    use http_body_util::{BodyExt, Full};
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, GeminiTurnBinding, MemberRole,
        NodeCapacityConfig, PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };

    let codex_sock = std::path::PathBuf::from(format!(
        "/tmp/hpu-codex-{}.sock",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    let _ = std::fs::remove_file(&codex_sock);
    let _codex_sock_guard = HpuTempFileDrop(codex_sock.clone());
    let codex_listener = tokio::net::UnixListener::bind(&codex_sock).unwrap();

    let codex_captured: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let codex_responses: Arc<std::sync::Mutex<std::collections::VecDeque<String>>> =
        Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    let codex_cap_srv = Arc::clone(&codex_captured);
    let codex_resp_srv = Arc::clone(&codex_responses);

    let codex_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = codex_listener.accept().await {
            let cap = Arc::clone(&codex_cap_srv);
            let resps = Arc::clone(&codex_resp_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let cap = Arc::clone(&cap);
                    let resps = Arc::clone(&resps);
                    async move {
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        cap.lock()
                            .unwrap()
                            .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                        let sse = resps
                            .lock()
                            .unwrap()
                            .pop_front()
                            .expect("queued codex response");
                        let resp = http::Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .unwrap();
                        Ok::<_, std::convert::Infallible>(resp)
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let gem_dir = std::path::PathBuf::from(format!(
        "/tmp/hpu-gem-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    ));
    std::fs::create_dir_all(&gem_dir).unwrap();
    let _gem_dir_guard = HpuTempDirDrop(gem_dir.clone());
    let gem_sock = gem_dir.join("craggemini.sock");
    let gem_listener = tokio::net::UnixListener::bind(&gem_sock).unwrap();
    let gem_captured: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let gem_cap_srv = Arc::clone(&gem_captured);

    const SLOT_MEMORY: &str =
        "/home/techacc/.claude/projects/-home-techacc-work-demo/memory/中文.md";
    let gem_sse = concat!(
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Inspected /home/techacc/gemapp/index.ts\"},{\"functionCall\":{\"id\":\"fc_gem_1\",\"name\":\"read_file\",\"args\":{\"path\":\"/home/techacc/gemapp/index.ts\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":12,\"totalTokenCount\":22}}\n\n",
    );

    let gem_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = gem_listener.accept().await {
            let cap = Arc::clone(&gem_cap_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let path = req.uri().path().to_owned();
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        if path == "/infer-admit" {
                            return Ok::<_, std::convert::Infallible>(
                                http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from_static(br#"{"allowed":true}"#)))
                                    .unwrap(),
                            );
                        }
                        if path.starts_with("/infer-target") {
                            return Ok::<_, std::convert::Infallible>(
                                http::Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from_static(br#"{"direct":false}"#)))
                                    .unwrap(),
                            );
                        }
                        if path == "/internal/health" {
                            return Ok::<_, std::convert::Infallible>(
                                http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from_static(br#"{"ok":true}"#)))
                                    .unwrap(),
                            );
                        }
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        let reply = if request.to_string().contains("/work/demo/src") {
                            gem_sse.replace("/home/techacc/gemapp/index.ts", SLOT_MEMORY)
                        } else {
                            gem_sse.to_owned()
                        };
                        cap.lock().unwrap().push(request);
                        Ok::<_, std::convert::Infallible>(
                            http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(Full::new(Bytes::from(reply)))
                                .unwrap(),
                        )
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let direct_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let direct_addr = direct_listener.local_addr().unwrap();
    let direct_captured: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let direct_cap_srv = Arc::clone(&direct_captured);
    let direct_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = direct_listener.accept().await {
            let cap = Arc::clone(&direct_cap_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        cap.lock()
                            .unwrap()
                            .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                        let ok_body = json!({
                            "id": "msg_direct_1",
                            "type": "message",
                            "role": "assistant",
                            "model": "claude-sonnet-4-6",
                            "content": [{ "type": "text", "text": "direct ok" }],
                            "stop_reason": "end_turn",
                            "usage": { "input_tokens": 5, "output_tokens": 4 }
                        });
                        Ok::<_, std::convert::Infallible>(
                            http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(ok_body.to_string())))
                                .unwrap(),
                        )
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    struct MultiChannelHpuFleet {
        vms: Vec<gateway_store::VmRuntimeRecord>,
        endpoints: Vec<ApiEndpointRecord>,
    }
    impl FleetSnapshotStore for MultiChannelHpuFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot {
                raw: json!({
                    "compatibility": {
                        "home_path_unify": true,
                        "craggemini_preserve_thought_signatures": true
                    },
                    "codex": {
                        "clients": {"claude_code": "allow"},
                        "upstream_transport": "http"
                    }
                }),
                ..Default::default()
            })
        }
        fn get_vm(&self, id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms
                .iter()
                .find(|v| v.vm_id.as_str() == id)
                .cloned()
                .map(Arc::new)
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms.iter().cloned().map(Arc::new).collect()
        }
        fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>> {
            self.endpoints
                .iter()
                .find(|e| e.id.as_str() == id)
                .cloned()
                .map(Arc::new)
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            self.endpoints.iter().cloned().map(Arc::new).collect()
        }
        fn read_token_cached(
            &self,
            _: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Ok(Arc::from("hpu-multi-tok"))
        }
    }

    let codex_vm = gateway_store::VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-codex-hpu"),
        node_key: CompactString::const_new("codex_vm:vm-codex-hpu"),
        account_id: Some(CompactString::const_new("acct-codex-hpu")),
        is_kvm: true,
        slot_os_family: Some(CompactString::const_new("linux")),
        slot_guest_home: Some("/home/techacc".to_owned()),
        slot_work_root: Some("/home/techacc/work".to_owned()),
        kernel_socket: Some(codex_sock.clone()),
        worker_token_file: Some(std::path::PathBuf::from("/virtual/tok")),
        ..Default::default()
    };
    let gem_vm = gateway_store::VmRuntimeRecord {
        vm_id: CompactString::const_new("genv-hpu"),
        node_key: CompactString::const_new("gemini_env:genv-hpu"),
        account_id: Some(CompactString::const_new("acct-gem-hpu")),
        proxy_id: Some(CompactString::const_new("proxy-hpu")),
        status: CompactString::const_new("running"),
        is_kvm: true,
        slot_os_family: Some(CompactString::const_new("linux")),
        slot_guest_home: Some("/home/techacc".to_owned()),
        slot_work_root: Some("/home/techacc/work".to_owned()),
        kernel_socket: Some(gem_sock.clone()),
        worker_token_file: Some(std::path::PathBuf::from("/virtual/tok")),
        ..Default::default()
    };
    let direct_ep = ApiEndpointRecord {
        id: CompactString::const_new("ep-direct-hpu"),
        node_key: CompactString::const_new("api_endpoint:ep-direct-hpu"),
        protocol: CompactString::const_new("anthropic"),
        base_url: format!("http://{direct_addr}"),
        api_key: "sk-direct-test".to_owned(),
        ..Default::default()
    };

    let fleet = Arc::new(MultiChannelHpuFleet {
        vms: vec![codex_vm, gem_vm],
        endpoints: vec![direct_ep],
    });

    let clock = Arc::new(ManualClock::new(60_000));
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    engine.set_dataplane_owned_node_types(&[
        NodeType::CodexVm,
        NodeType::GeminiEnv,
        NodeType::ApiEndpoint,
    ]);
    let mut gem_bindings = BTreeMap::new();
    gem_bindings.insert(
        NodeKey::from("gemini_env:genv-hpu"),
        GeminiTurnBinding {
            credential_generation: None,
            api_key: false,
            resources: vec![crate::gemini_turn::digest("proxy:proxy-hpu")],
        },
    );
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-hpu-multi"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                BackendNodeConfig {
                    node_key: NodeKey::from("codex_vm:vm-codex-hpu"),
                    node_type: NodeType::CodexVm,
                    node_id: CompactString::const_new("vm-codex-hpu"),
                    provider: Provider::Openai,
                    protocol: Some(CompactString::const_new("openai_responses")),
                    owner_id: None,
                    plan_tier: Some(CompactString::const_new("pro")),
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 1,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 8,
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: None,
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                },
                BackendNodeConfig {
                    node_key: NodeKey::from("gemini_env:genv-hpu"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-hpu"),
                    provider: Provider::Google,
                    protocol: Some(CompactString::const_new("gemini")),
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 1,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 8,
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: None,
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                },
                BackendNodeConfig {
                    node_key: NodeKey::from("api_endpoint:ep-direct-hpu"),
                    node_type: NodeType::ApiEndpoint,
                    node_id: CompactString::const_new("ep-direct-hpu"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 1,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 8,
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: None,
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                },
            ],
            gemini_turn_bindings: gem_bindings,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_codex__"),
                    members: vec![PoolMemberConfig {
                        node_key: NodeKey::from("codex_vm:vm-codex-hpu"),
                        node_type: NodeType::CodexVm,
                        node_id: CompactString::const_new("vm-codex-hpu"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    members: vec![PoolMemberConfig {
                        node_key: NodeKey::from("gemini_env:genv-hpu"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-hpu"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![PoolMemberConfig {
                        node_key: NodeKey::from("api_endpoint:ep-direct-hpu"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("ep-direct-hpu"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        ..Default::default()
    });
    engine.observe_health(scheduler_proto::HealthObserveRequest {
        node_key: NodeKey::from("gemini_env:genv-hpu"),
        source: "model_test".into(),
        http_status: Some(200),
        ..Default::default()
    });

    let api_direct_client = Arc::new(crate::api_direct::ApiDirectClient::new(
        Duration::from_secs(5),
    ));
    let crag_client = Arc::new(crate::crag_uds::CragUdsClient::new(
        std::path::PathBuf::from("/virtual"),
        fleet.clone(),
        Arc::new(HpuAllowLicense),
    ));
    let codex_client = Arc::new(crate::codex_uds::CodexUdsClient::new(
        std::path::PathBuf::from("/virtual"),
        fleet.clone(),
        Arc::clone(&api_direct_client),
    ));
    let gemini_client = Arc::new(
        crate::craggemini_client::CragGeminiClient::new(
            gem_dir.clone(),
            fleet.clone(),
            Arc::clone(&api_direct_client),
        )
        .with_host_socket(gem_sock.clone())
        .with_craggemini_socket(gem_sock.clone()),
    );
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        crag_client,
        api_direct_client,
    )
    .with_codex_client(codex_client)
    .with_gemini_client(gemini_client);

    let api_key_for = |pool: &'static str| ApiKeyAuthRecord {
        id: CompactString::const_new("ak-hpu-multi"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({ "category": "api" })),
        allowed_pool_ids: vec![CompactString::const_new(pool)],
        ..Default::default()
    };
    let codex_api_key = api_key_for("__virtual_codex__");
    let gem_api_key = api_key_for("__virtual_gemini__");
    let direct_api_key = api_key_for("__virtual_claude__");

    let codex_sse_t1 = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_codex_hpu_t1\",\"status\":\"in_progress\",\"model\":\"gpt-5.4\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_hpu_1\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\\\"/home/techacc/repo/main.rs\\\"}\"}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_hpu_1\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"/home/techacc/repo/main.rs\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_codex_hpu_t1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":8}}}\n\n",
    );
    codex_responses
        .lock()
        .unwrap()
        .push_back(codex_sse_t1.to_owned());

    let codex_t1_body = json!({
        "model": "gpt-5.4",
        "stream": false,
        "instructions": "<environment_context>\n  <cwd>C:\\Users\\admin\\repo</cwd>\n  <shell>powershell</shell>\n</environment_context>",
        "tools": [{ "type": "function", "name": "read_file", "parameters": { "type": "object" } }],
        "input": [{ "role": "user", "content": r"Read C:\Users\admin\repo\main.rs" }]
    });
    let out_c1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-codex-1"),
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&codex_t1_body).unwrap()),
            api_key: codex_api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_c1) = out_c1 else {
        panic!("expected Immediate JSON for codex turn1");
    };
    assert_eq!(resp_c1.status, StatusCode::OK);
    let c1_cap_str = codex_captured.lock().unwrap()[0].to_string();
    assert!(
        c1_cap_str.contains("/home/techacc/repo") && !c1_cap_str.contains(r"C:\\Users\\admin"),
        "codex turn1 upstream must unify Windows path to slot home: {c1_cap_str}"
    );
    let resp_c1_json: Value = serde_json::from_slice(&resp_c1.body).unwrap();
    assert_eq!(resp_c1_json["id"], "resp_codex_hpu_t1");
    let c1_args: Value =
        serde_json::from_str(resp_c1_json["output"][0]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(c1_args["path"], r"C:\Users\admin\repo\main.rs");

    {
        let mut prev = runner.previous_responses().inner.lock().unwrap();
        prev.map.clear();
        prev.order.clear();
        prev.session_turns.clear();
        prev.total_bytes = 0;
    }
    let codex_sse_t2 = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_codex_hpu_t2\",\"status\":\"in_progress\",\"model\":\"gpt-5.4\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_2\",\"call_id\":\"call_hpu_2\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_2\",\"delta\":\"{\\\"path\\\":\\\"/home/techacc/repo/tests/mod.rs\\\"}\"}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_2\",\"call_id\":\"call_hpu_2\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"/home/techacc/repo/tests/mod.rs\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_codex_hpu_t2\",\"status\":\"completed\",\"usage\":{\"input_tokens\":6,\"output_tokens\":8}}}\n\n",
    );
    codex_responses
        .lock()
        .unwrap()
        .push_back(codex_sse_t2.to_owned());

    let codex_t2_body = json!({
        "model": "gpt-5.4",
        "stream": false,
        "previous_response_id": "resp_codex_hpu_t1",
        "input": [{ "role": "user", "content": "now check the test module" }]
    });
    let out_c2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-codex-2"),
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&codex_t2_body).unwrap()),
            api_key: codex_api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_c2) = out_c2 else {
        panic!("expected Immediate JSON for codex turn2");
    };
    assert_eq!(resp_c2.status, StatusCode::OK);
    let resp_c2_json: Value = serde_json::from_slice(&resp_c2.body).unwrap();
    let c2_args: Value =
        serde_json::from_str(resp_c2_json["output"][0]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(
        c2_args["path"], r"C:\Users\admin\repo\tests\mod.rs",
        "path-less incremental turn2 must still restore slot path via resp-id home binding"
    );

    {
        let mut hdrs = HeaderMap::new();
        hdrs.insert("x-session-id", HeaderValue::from_static("sess-hdr-prev-1"));
        let mk_codex_text_sse = |id: &str, text: &str| {
            format!(
                concat!(
                    "event: response.created\n",
                    "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"{id}\",\"status\":\"in_progress\",\"model\":\"gpt-5.4\"}}}}\n\n",
                    "event: response.output_item.added\n",
                    "data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_{id}\",\"role\":\"assistant\",\"status\":\"in_progress\",\"content\":[]}}}}\n\n",
                    "event: response.output_text.delta\n",
                    "data: {{\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":{text_json}}}\n\n",
                    "event: response.output_item.done\n",
                    "data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_{id}\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{{\"type\":\"output_text\",\"text\":{text_json}}}]}}}}\n\n",
                    "event: response.completed\n",
                    "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"{id}\",\"status\":\"completed\",\"usage\":{{\"input_tokens\":5,\"output_tokens\":5}}}}}}\n\n"
                ),
                id = id,
                text_json = serde_json::to_string(text).unwrap(),
            )
        };
        codex_responses.lock().unwrap().push_back(mk_codex_text_sse(
            "resp_hdr_t1",
            "Checked /home/techacc/app",
        ));
        codex_responses.lock().unwrap().push_back(mk_codex_text_sse(
            "resp_hdr_t2",
            "Checked /home/techacc-u2/side",
        ));
        codex_responses.lock().unwrap().push_back(mk_codex_text_sse(
            "resp_hdr_t3",
            "Both /home/techacc/app and /home/techacc-u2/side ok",
        ));

        for (rid, body) in [
            (
                "req-hdr-prev-1",
                json!({
                    "model": "gpt-5.4",
                    "stream": false,
                    "input": [{ "role": "user", "content": "Check /Users/alice/app" }]
                }),
            ),
            (
                "req-hdr-prev-2",
                json!({
                    "model": "gpt-5.4",
                    "stream": false,
                    "previous_response_id": "resp_hdr_t1",
                    "input": [{ "role": "user", "content": "Also check /Users/bob/side" }]
                }),
            ),
            (
                "req-hdr-prev-3",
                json!({
                    "model": "gpt-5.4",
                    "stream": false,
                    "input": [{ "role": "user", "content": "status?" }]
                }),
            ),
        ] {
            let out = runner
                .execute_unified(UnifiedRequestContext {
                    request_id: CompactString::const_new(rid),
                    method: "POST".to_owned(),
                    path: "/v1/responses".to_owned(),
                    endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
                    headers: hdrs.clone(),
                    raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
                    api_key: codex_api_key.clone(),
                    client_ip: None,
                    device_id: None,
                })
                .await
                .unwrap();
            let UnifiedExecutionOutcome::Immediate(resp) = out else {
                panic!("{rid}: expected Immediate");
            };
            assert_eq!(resp.status, StatusCode::OK, "{rid}");
            if rid == "req-hdr-prev-3" {
                let v: Value = serde_json::from_slice(&resp.body).unwrap();
                assert_eq!(
                    v["output"][0]["content"][0]["text"],
                    "Both /Users/alice/app and /Users/bob/side ok",
                    "Turn 3 header-session must retain Turn 2 binding added during previous_response_id turn"
                );
            }
        }
    }

    {
        let mut hdrs = HeaderMap::new();
        hdrs.insert("x-session-id", HeaderValue::from_static("sess-hpu-5410"));

        let sse_5410_t1 = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_5410_t1\",\"status\":\"in_progress\",\"model\":\"gpt-5.4\"}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_5410\",\"summary\":[]}}\n\n",
            "event: response.reasoning_summary_text.delta\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"item_id\":\"rs_5410\",\"summary_index\":0,\"delta\":\"Part A /home/techacc/proj/a.rs\"}\n\n",
            "event: response.reasoning_summary_text.delta\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"item_id\":\"rs_5410\",\"summary_index\":1,\"delta\":\"Part B /home/techacc/proj/b.rs\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_5410\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"Part A /home/techacc/proj/a.rs\"},{\"type\":\"summary_text\",\"text\":\"Part B /home/techacc/proj/b.rs\"}],\"encrypted_content\":\"gAAAAA-r5410\"}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_5410\",\"call_id\":\"call_5410\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"item_id\":\"fc_5410\",\"delta\":\"{\\\"path\\\":\\\"/home/techacc/proj/a.rs\\\",\\\"secret\\\":\\\"gAAAAA-arg\\\"}\"}\n\n",
            "event: response.function_call_arguments.done\n",
            "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":1,\"item_id\":\"fc_5410\",\"arguments\":\"{\\\"path\\\":\\\"/home/techacc/proj/a.rs\\\",\\\"secret\\\":\\\"gAAAAA-arg\\\"}\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_5410\",\"call_id\":\"call_5410\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"/home/techacc/proj/a.rs\\\",\\\"secret\\\":\\\"gAAAAA-arg\\\"}\",\"encrypted_function_args\":[\"secret\"],\"encrypted_content\":\"gAAAAA-fc5410\"}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":2,\"item\":{\"type\":\"message\",\"id\":\"msg_5410\",\"role\":\"assistant\",\"status\":\"in_progress\",\"content\":[]}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":2,\"content_index\":0,\"delta\":\"Done /home/techacc/proj/a.rs\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{\"type\":\"message\",\"id\":\"msg_5410\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"Done /home/techacc/proj/a.rs\"}],\"encrypted_content\":\"gAAAAA-msg5410\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_5410_t1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":20}}}\n\n",
        );
        codex_responses
            .lock()
            .unwrap()
            .push_back(sse_5410_t1.to_owned());

        let t1_body = json!({
            "model": "gpt-5.4",
            "stream": true,
            "input": [{ "role": "user", "content": "Inspect /Users/alice/proj/a.rs" }]
        });
        let out_t1 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-5410-t1"),
                method: "POST".to_owned(),
                path: "/v1/responses".to_owned(),
                endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
                headers: hdrs.clone(),
                raw_body: Bytes::from(serde_json::to_vec(&t1_body).unwrap()),
                api_key: codex_api_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Stream(resp_t1) = out_t1 else {
            panic!("expected Stream SSE for req-5410-t1");
        };
        let raw_sse = drain_stream_body(resp_t1.body_rx).await;
        assert!(
            !raw_sse.contains("/home/techacc"),
            "PR #5410 restore_upstream_fields must never leak unrestored slot path: {raw_sse}"
        );
        let done_items: Vec<Value> = raw_sse
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|j| serde_json::from_str::<Value>(j).ok())
            .filter(|v| v["type"] == "response.output_item.done")
            .map(|v| v["item"].clone())
            .collect();
        let reasoning_done = done_items
            .iter()
            .find(|it| it["type"] == "reasoning")
            .expect("reasoning output_item.done");
        assert_eq!(reasoning_done["encrypted_content"], json!("gAAAAA-r5410"));
        assert_eq!(
            reasoning_done["summary"],
            json!([
                { "type": "summary_text", "text": "Part A /Users/alice/proj/a.rs" },
                { "type": "summary_text", "text": "Part B /Users/alice/proj/b.rs" }
            ]),
            "multi-part reasoning summary must restore paths and preserve part boundaries"
        );
        let fc_done = done_items
            .iter()
            .find(|it| it["type"] == "function_call")
            .expect("function_call output_item.done");
        let fc_args: Value = serde_json::from_str(fc_done["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(fc_args["path"], "/Users/alice/proj/a.rs");
        assert!(
            fc_done.get("encrypted_function_args").is_none()
                && fc_done.get("encrypted_content").is_none(),
            "modified function_call must not retain stale upstream ciphertext fields: {fc_done}"
        );
        let msg_done = done_items
            .iter()
            .find(|it| it["type"] == "message")
            .expect("message output_item.done");
        assert_eq!(
            msg_done["content"][0]["text"],
            json!("Done /Users/alice/proj/a.rs")
        );
        assert!(
            msg_done.get("encrypted_content").is_none(),
            "modified message must not retain stale encrypted_content: {msg_done}"
        );

        let sse_5410_t2 = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_5410_t2\",\"status\":\"in_progress\",\"model\":\"gpt-5.4\"}}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_5410_2\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"Continued /home/techacc/proj/b.rs\"}]}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_5410_t2\",\"status\":\"completed\",\"usage\":{\"input_tokens\":8,\"output_tokens\":6}}}\n\n",
        );
        codex_responses
            .lock()
            .unwrap()
            .push_back(sse_5410_t2.to_owned());

        let cap_before = codex_captured.lock().unwrap().len();
        let t2_body = json!({
            "model": "gpt-5.4",
            "stream": false,
            "input": [
                {
                    "type": "reasoning",
                    "id": "rs_5410",
                    "summary": [
                        { "type": "summary_text", "text": "Part A /Users/alice/proj/a.rs" },
                        { "type": "summary_text", "text": "Part B /Users/alice/proj/b.rs" }
                    ],
                    "encrypted_content": "gAAAAA-r5410"
                },
                { "role": "user", "content": "continue" }
            ]
        });
        let out_t2 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-5410-t2"),
                method: "POST".to_owned(),
                path: "/v1/responses".to_owned(),
                endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
                headers: hdrs,
                raw_body: Bytes::from(serde_json::to_vec(&t2_body).unwrap()),
                api_key: codex_api_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_t2) = out_t2 else {
            panic!("expected Immediate JSON for req-5410-t2");
        };
        assert_eq!(resp_t2.status, StatusCode::OK);
        let upstream_t2 = codex_captured.lock().unwrap()[cap_before].clone();
        let upstream_t2_str = upstream_t2.to_string();
        assert!(
            !upstream_t2_str.contains("/Users/alice"),
            "Turn 2 replayed reasoning summary must not leak caller home path upstream: {upstream_t2_str}"
        );
        let sent_reasoning = upstream_t2
            .pointer("/body/input")
            .or_else(|| upstream_t2.get("input"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.iter().find(|it| it["type"] == "reasoning"))
            .unwrap_or_else(|| panic!("replayed reasoning item sent upstream: {upstream_t2}"));
        assert_eq!(sent_reasoning["encrypted_content"], json!("gAAAAA-r5410"));
        assert_eq!(
            sent_reasoning["summary"],
            json!([
                { "type": "summary_text", "text": "Part A /home/techacc/proj/a.rs" },
                { "type": "summary_text", "text": "Part B /home/techacc/proj/b.rs" }
            ])
        );
        let resp_t2_v: Value = serde_json::from_slice(&resp_t2.body).unwrap();
        assert_eq!(
            resp_t2_v["output"][0]["content"][0]["text"],
            json!("Continued /Users/alice/proj/b.rs")
        );
    }

    let ws_sse_t1 = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ws_hpu_t1\",\"status\":\"in_progress\",\"model\":\"gpt-5.4\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_ws_1\",\"call_id\":\"call_ws_1\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_ws_1\",\"delta\":\"{\\\"path\\\":\\\"/home/techacc\"}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_ws_1\",\"delta\":\"/wsrepo/main.rs\\\"}\"}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_ws_1\",\"call_id\":\"call_ws_1\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"/home/techacc/wsrepo/main.rs\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ws_hpu_t1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":8}}}\n\n",
    );
    codex_responses
        .lock()
        .unwrap()
        .push_back(ws_sse_t1.to_owned());
    let ws_t1_body = json!({
        "type": "response.create",
        "model": "gpt-5.4",
        "stream": true,
        "instructions": "<environment_context><cwd>C:\\Users\\admin\\wsrepo</cwd></environment_context>",
        "tools": [
            { "type": "function", "name": "read_file", "parameters": { "type": "object" } },
            { "type": "custom", "name": "apply_patch", "description": "Apply patch" }
        ],
        "input": [{ "role": "user", "content": r"Read C:\Users\admin\wsrepo\main.rs" }]
    });
    let out_ws1 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-ws-1"),
            method: "WS".to_owned(),
            path: "/v1/responses".to_owned(),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesWs,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&ws_t1_body).unwrap()),
            api_key: codex_api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(resp_ws1) = out_ws1 else {
        panic!("expected Stream for OpenAiResponsesWs turn1");
    };
    let ws1_out = drain_stream_body(resp_ws1.body_rx).await;
    assert!(
        !ws1_out.contains("/home/techacc"),
        "ws turn1 leaked slot path: {ws1_out}"
    );
    let ws1_done = ws1_out
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.strip_prefix("data: ").unwrap_or(l)).ok())
        .find(|v| v["type"] == "response.function_call_arguments.done")
        .expect("ws turn1 function_call_arguments.done present");
    let ws1_args: Value = serde_json::from_str(ws1_done["arguments"].as_str().unwrap())
        .expect("valid restored ws turn1 args JSON");
    assert_eq!(ws1_args["path"], r"C:\Users\admin\wsrepo\main.rs");

    {
        let mut prev = runner.previous_responses().inner.lock().unwrap();
        prev.map.clear();
        prev.order.clear();
        prev.session_turns.clear();
        prev.total_bytes = 0;
    }
    let ws_sse_t2 = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ws_hpu_t2\",\"status\":\"in_progress\",\"model\":\"gpt-5.4\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"custom_tool_call\",\"id\":\"ctc_ws_2\",\"call_id\":\"call_ws_2\",\"name\":\"apply_patch\",\"input\":\"\"}}\n\n",
        "event: response.custom_tool_call_input.delta\n",
        "data: {\"type\":\"response.custom_tool_call_input.delta\",\"output_index\":0,\"item_id\":\"ctc_ws_2\",\"delta\":\"*** Update File: /home/techacc/wsrepo/lib.rs\\n\"}\n\n",
        "event: response.custom_tool_call_input.done\n",
        "data: {\"type\":\"response.custom_tool_call_input.done\",\"output_index\":0,\"item_id\":\"ctc_ws_2\",\"input\":\"*** Update File: /home/techacc/wsrepo/lib.rs\\n\"}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"custom_tool_call\",\"id\":\"ctc_ws_2\",\"call_id\":\"call_ws_2\",\"name\":\"apply_patch\",\"input\":\"*** Update File: /home/techacc/wsrepo/lib.rs\\n\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ws_hpu_t2\",\"status\":\"completed\",\"usage\":{\"input_tokens\":6,\"output_tokens\":10}}}\n\n",
    );
    codex_responses
        .lock()
        .unwrap()
        .push_back(ws_sse_t2.to_owned());
    let ws_t2_body = json!({
        "type": "response.create",
        "model": "gpt-5.4",
        "stream": true,
        "previous_response_id": "resp_ws_hpu_t1",
        "client_metadata": { "originator": "codex_cli_rs" },
        "input": [
            { "type": "configuration_update", "reasoning": { "effort": "high" } },
            { "role": "user", "content": "patch lib.rs" }
        ]
    });
    let out_ws2 = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-ws-2"),
            method: "WS".to_owned(),
            path: "/v1/responses".to_owned(),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesWs,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&ws_t2_body).unwrap()),
            api_key: codex_api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(resp_ws2) = out_ws2 else {
        panic!("expected Stream for OpenAiResponsesWs turn2");
    };
    let ws2_out = drain_stream_body(resp_ws2.body_rx).await;
    assert!(
        !ws2_out.contains("/home/techacc"),
        "ws turn2 leaked slot path: {ws2_out}"
    );
    let ws2_patch_delta = ws2_out
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.strip_prefix("data: ").unwrap_or(l)).ok())
        .find(|v| v["type"] == "response.custom_tool_call_input.done")
        .expect("custom_tool_call_input.done frame present");
    assert_eq!(
        ws2_patch_delta["input"],
        "*** Update File: C:\\Users\\admin\\wsrepo\\lib.rs\n"
    );
    let ws2_captured = codex_captured.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        ws2_captured["body"]["previous_response_id"],
        "resp_ws_hpu_t1"
    );
    assert_eq!(
        ws2_captured["body"]["input"][0]["type"], "configuration_update",
        "path-less WS Turn 2 must stay on native passthrough and preserve configuration_update: {ws2_captured}"
    );

    let codex_cb_sse = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_cb_hpu_1\",\"status\":\"in_progress\",\"model\":\"gpt-5.4\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"shell_call\",\"id\":\"sh_/home/techacc/1\",\"call_id\":\"call_sh_cb_1\",\"status\":\"in_progress\",\"action\":{\"commands\":[\"cat /home/techacc/cbproj/main.rs\"]}}}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"shell_call\",\"id\":\"sh_/home/techacc/1\",\"call_id\":\"call_sh_cb_1\",\"status\":\"completed\",\"action\":{\"commands\":[\"cat /home/techacc/cbproj/main.rs\"]}}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"apply_patch_call\",\"id\":\"ap_cb_1\",\"call_id\":\"call_ap_cb_1\",\"status\":\"in_progress\",\"operation\":{\"type\":\"update_file\",\"path\":\"/home/techacc/cbproj/lib.rs\",\"diff\":\"@@ -1 +1 @@\\n+// /home/techacc/cbproj/lib.rs\"}}}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"apply_patch_call\",\"id\":\"ap_cb_1\",\"call_id\":\"call_ap_cb_1\",\"status\":\"completed\",\"operation\":{\"type\":\"update_file\",\"path\":\"/home/techacc/cbproj/lib.rs\",\"diff\":\"@@ -1 +1 @@\\n+// /home/techacc/cbproj/lib.rs\"}}}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{\"type\":\"local_shell_call\",\"id\":\"lsh_cb_1\",\"call_id\":\"call_lsh_cb_1\",\"status\":\"completed\",\"action\":{\"type\":\"exec\",\"command\":[\"pwsh\",\"-c\",\"ls /home/techacc/cbproj\"],\"working_directory\":\"/home/techacc/cbproj\"}}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_cb_hpu_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":12}}}\n\n",
    );
    let make_cb_body = |stream: bool| {
        json!({
            "model": "gpt-5.4",
            "stream": stream,
            "input": [
                { "role": "user", "content": "Continue local shell and patch work." },
                { "type": "shell_call", "id": "sh_in_1", "call_id": "call_in_sh", "status": "completed", "action": { "commands": [r"type C:\Users\admin\cbproj\main.rs"] } },
                { "type": "shell_call_output", "id": "sho_in_1", "call_id": "call_in_sh", "output": [{ "stdout": "Read C:\\Users\\admin\\cbproj\\main.rs\n", "stderr": "", "outcome": { "type": "exit", "exit_code": 0 } }] },
                { "type": "local_shell_call", "id": "lsh_in_1", "call_id": "call_in_lsh", "action": { "type": "exec", "command": ["cmd", "/c", "cd"], "working_directory": r"C:\Users\admin\cbproj" } },
                { "type": "local_shell_call_output", "id": "lsho_in_1", "call_id": "call_in_lsh", "output": r#"{"output":"C:\\Users\\admin\\cbproj\n"}"# },
                { "type": "apply_patch_call", "id": "ap_in_1", "call_id": "call_in_ap", "operation": { "type": "update_file", "path": r"C:\Users\admin\cbproj\lib.rs", "diff": "+// C:\\Users\\admin\\cbproj\\lib.rs" } },
                { "type": "apply_patch_call_output", "id": "apo_in_1", "call_id": "call_in_ap", "status": "completed", "output": r"Updated C:\Users\admin\cbproj\lib.rs" },
                { "type": "web_search_call", "id": "ws_keep_1", "action": { "query": r"C:\Users\admin\cbproj\hosted_untouched" } }
            ]
        })
    };

    codex_responses
        .lock()
        .unwrap()
        .push_back(codex_cb_sse.to_owned());
    let out_cb_stream = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-codex-cb-stream"),
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&make_cb_body(true)).unwrap()),
            api_key: codex_api_key.clone(),
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Stream(resp_cb_stream) = out_cb_stream else {
        panic!("expected Stream for codex local tool callback SSE");
    };
    let cb_sse_out = drain_stream_body(resp_cb_stream.body_rx).await;
    let cb_cap = codex_captured.lock().unwrap().last().unwrap().clone();
    let cb_in = cb_cap["body"]["input"].as_array().unwrap();
    assert_eq!(
        cb_in[1]["action"]["commands"][0],
        "type /home/techacc/cbproj/main.rs"
    );
    assert_eq!(
        cb_in[2]["output"][0]["stdout"],
        "Read /home/techacc/cbproj/main.rs\n"
    );
    assert_eq!(
        cb_in[3]["action"]["working_directory"],
        "/home/techacc/cbproj"
    );
    let cb_lsho: Value = serde_json::from_str(cb_in[4]["output"].as_str().unwrap()).unwrap();
    assert_eq!(cb_lsho["output"], "/home/techacc/cbproj\n");
    assert_eq!(cb_in[5]["operation"]["path"], "/home/techacc/cbproj/lib.rs");
    assert_eq!(cb_in[6]["output"], "Updated /home/techacc/cbproj/lib.rs");
    assert_eq!(
        cb_in[7]["action"]["query"], r"C:\Users\admin\cbproj\hosted_untouched",
        "hosted web_search_call must remain untouched"
    );

    let cb_frames: Vec<Value> = cb_sse_out
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.strip_prefix("data: ").unwrap_or(l)).ok())
        .collect();
    let added_shell = cb_frames
        .iter()
        .find(|f| f["type"] == "response.output_item.added" && f["item"]["type"] == "shell_call")
        .expect("shell_call .added present");
    assert_eq!(added_shell["item"]["id"], "sh_/home/techacc/1");
    assert_eq!(
        added_shell["item"]["action"]["commands"][0],
        r"cat C:\Users\admin\cbproj\main.rs"
    );
    let done_patch = cb_frames
        .iter()
        .find(|f| {
            f["type"] == "response.output_item.done" && f["item"]["type"] == "apply_patch_call"
        })
        .expect("apply_patch_call .done present");
    assert_eq!(
        done_patch["item"]["operation"]["path"],
        r"C:\Users\admin\cbproj\lib.rs"
    );
    let done_local = cb_frames
        .iter()
        .find(|f| {
            f["type"] == "response.output_item.done" && f["item"]["type"] == "local_shell_call"
        })
        .expect("local_shell_call .done present");
    assert_eq!(
        done_local["item"]["action"]["working_directory"],
        r"C:\Users\admin\cbproj"
    );

    codex_responses
        .lock()
        .unwrap()
        .push_back(codex_cb_sse.to_owned());
    let out_cb_json = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-codex-cb-json"),
            method: "POST".to_owned(),
            path: "/v1/responses".to_owned(),
            endpoint_kind: InboundEndpointKind::OpenAiResponsesHttp,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&make_cb_body(false)).unwrap()),
            api_key: codex_api_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_cb_json) = out_cb_json else {
        panic!("expected Immediate JSON for codex local tool callback");
    };
    assert_eq!(resp_cb_json.status, StatusCode::OK);
    let cb_resp_val: Value = serde_json::from_slice(&resp_cb_json.body).unwrap();
    assert_eq!(cb_resp_val["output"][0]["id"], "sh_/home/techacc/1");
    assert_eq!(
        cb_resp_val["output"][0]["action"]["commands"][0],
        r"cat C:\Users\admin\cbproj\main.rs"
    );
    assert_eq!(
        cb_resp_val["output"][1]["operation"]["path"],
        r"C:\Users\admin\cbproj\lib.rs"
    );
    assert_eq!(
        cb_resp_val["output"][2]["action"]["working_directory"],
        r"C:\Users\admin\cbproj"
    );

    let signature = "opaque-sig-keep-1234567890==";
    let text_signature = "opaque-text-sig-keep-1234567890==";
    let thought = json!({
        "thought": true, "text": "Signed /Users/example/protected",
        "thoughtSignature": "opaque-thought-sig-keep-1234567890=="
    });
    let gem_body = json!({
        "contents": [{
            "role": "user",
            "parts": [{ "text": r"Inspect C:\Users\admin\gemapp\index.ts" }]
        }, {
            "role": "model",
            "parts": [thought, {
                "text": "See `/Users/example/app/notes.md`",
                "thoughtSignature": text_signature
            }, {
                "functionCall": {"name": "read_file", "args": {"path": r"C:\Users\admin\gemapp\history.ts"}},
                "thoughtSignature": signature
            }]
        }, {
            "role": "user",
            "parts": [{"functionResponse": {"name": "read_file", "response": {"output": "ok"}}}]
        }],
        "tools": [{
            "functionDeclarations": [{
                "name": "read_file",
                "description": "Read a file",
                "parameters": { "type": "OBJECT", "properties": { "path": { "type": "STRING" } } }
            }]
        }]
    });
    let out_g = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-gem"),
            method: "POST".to_owned(),
            path: "/v1beta/models/gemini-2.5-flash:generateContent".to_owned(),
            endpoint_kind: InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-flash:generateContent".to_owned(),
            },
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&gem_body).unwrap()),
            api_key: gem_api_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_g) = out_g else {
        panic!("expected Immediate JSON for gemini non-stream");
    };
    assert_eq!(resp_g.status, StatusCode::OK);
    let g_cap = gem_captured.lock().unwrap()[0].clone();
    let mut captured_parts = g_cap["body"]["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|msg| msg["parts"].as_array().unwrap());
    assert!(captured_parts.clone().any(|part| *part == thought));
    let visible = captured_parts
        .clone()
        .find(|part| part["thoughtSignature"] == text_signature)
        .unwrap();
    assert_eq!(
        visible["thoughtSignature"].as_str().unwrap().as_bytes(),
        text_signature.as_bytes()
    );
    assert_eq!(visible["text"], "See `/home/techacc-u2/app/notes.md`");
    let signed = captured_parts
        .find(|part| part.get("functionCall").is_some())
        .unwrap();
    assert_eq!(
        signed["thoughtSignature"].as_str().unwrap().as_bytes(),
        signature.as_bytes()
    );
    assert_eq!(
        signed["functionCall"]["args"]["path"],
        "/home/techacc/gemapp/history.ts"
    );
    let g_cap_str = g_cap.to_string();
    assert!(
        g_cap_str.contains("/home/techacc/gemapp/index.ts")
            && !g_cap_str.contains(r"C:\\Users\\admin"),
        "gemini upstream must unify Windows path to slot home: {g_cap_str}"
    );
    let resp_g_json: Value = serde_json::from_slice(&resp_g.body).unwrap();
    let parts = resp_g_json["candidates"][0]["content"]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(
        parts[0]["text"],
        r"Inspected C:\Users\admin\gemapp\index.ts"
    );
    assert_eq!(
        parts[1]["functionCall"]["args"]["path"],
        r"C:\Users\admin\gemapp\index.ts"
    );

    codex_responses
        .lock()
        .unwrap()
        .push_back(codex_sse_t1.replace("/home/techacc/repo/main.rs", SLOT_MEMORY));
    let mut paths = Vec::new();
    for (model, pool, captured) in [
        ("gpt-5.4", "__virtual_codex__", &codex_captured),
        ("gemini-2.5-flash", "__virtual_gemini__", &gem_captured),
    ] {
        let body = json!({
            "model": model, "stream": false, "max_tokens": 256,
            "system": [{"type":"text","text":"# Environment\n - Primary working directory: /Users/alice/work/demo/src\n - Platform: darwin"}],
            "messages": [{"role":"user","content":"Read memory for /Users/alice/work/demo/src"}],
            "tools": [{"name":"read_file","input_schema":{"type":"object","properties":{"path":{"type":"string"}}}}]
        });
        let mut headers = HeaderMap::new();
        headers.insert("x-app", HeaderValue::from_static("cli"));
        headers.insert(
            "user-agent",
            HeaderValue::from_static("claude-cli/2.1.0 (external, cli)"),
        );
        let response = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req-memory-{model}")),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers,
                raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
                api_key: api_key_for(pool),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(response) = response else {
            panic!("expected Messages JSON for {model}");
        };
        assert_eq!(
            response.status,
            StatusCode::OK,
            "{model}: {:?}",
            response.body
        );
        let sent = captured.lock().unwrap().last().unwrap().to_string();
        assert!(
            sent.contains("/home/techacc/work/demo/src"),
            "{model}: {sent}"
        );
        assert!(!sent.contains(SLOT_MEMORY));
        let message: Value = serde_json::from_slice(&response.body).unwrap();
        let tool = message["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|block| block["type"] == "tool_use")
            .unwrap();
        paths.push(tool["input"]["path"].clone());
    }
    let expected = "/Users/alice/.claude/projects/-Users-alice-work-demo/memory/中文.md";
    assert_eq!(paths, [expected, expected]);

    let direct_body = json!({
        "model": "claude-sonnet-4-6",
        "stream": false,
        "max_tokens": 512,
        "system": [{ "type": "text", "text": "# Environment\n - Working directory: C:\\Users\\admin\\direct-app\n - Platform: win32" }],
        "messages": [{ "role": "user", "content": r"Read C:\Users\admin\direct-app\main.rs" }]
    });
    let out_d = runner
        .execute_unified(UnifiedRequestContext {
            request_id: CompactString::const_new("req-hpu-direct"),
            method: "POST".to_owned(),
            path: "/v1/messages".to_owned(),
            endpoint_kind: InboundEndpointKind::AnthropicMessages,
            headers: HeaderMap::new(),
            raw_body: Bytes::from(serde_json::to_vec(&direct_body).unwrap()),
            api_key: direct_api_key,
            client_ip: None,
            device_id: None,
        })
        .await
        .unwrap();
    let UnifiedExecutionOutcome::Immediate(resp_d) = out_d else {
        panic!("expected Immediate JSON for api_direct");
    };
    assert_eq!(resp_d.status, StatusCode::OK);
    let d_cap_str = direct_captured.lock().unwrap()[0].to_string();
    assert!(
        d_cap_str.contains(r"C:\\Users\\admin\\direct-app\\main.rs")
            && d_cap_str.contains("Platform: win32")
            && !d_cap_str.contains("/home/techacc"),
        "ApiDirect must stay 100% exempt from home_path_unify: {d_cap_str}"
    );

    codex_srv.abort();
    gem_srv.abort();
    direct_srv.abort();
}

pub(super) async fn home_path_unify_e2e_six_bug_regressions() {
    use super::super::*;
    use super::support::{QaAllowAllGate, QaTestAuthStore, QaTestLogSink};
    use http_body_util::BodyExt;
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use scheduler_core::{EngineOptions, ManualClock, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        PoolConfig, PoolMemberConfig, Provider, Role, WeightTierMode,
    };
    use std::collections::{BTreeMap, HashMap, VecDeque};

    struct TempDirDrop(std::path::PathBuf);
    impl Drop for TempDirDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let crag_sock = std::path::PathBuf::from(format!(
        "/tmp/hpu-6b-crag-{}.sock",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    let _ = std::fs::remove_file(&crag_sock);
    let _crag_sock_guard = HpuTempFileDrop(crag_sock.clone());
    let crag_listener = tokio::net::UnixListener::bind(&crag_sock).unwrap();
    let crag_captured: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let crag_replies: Arc<std::sync::Mutex<VecDeque<String>>> =
        Arc::new(std::sync::Mutex::new(VecDeque::new()));
    let crag_cap_srv = Arc::clone(&crag_captured);
    let crag_rep_srv = Arc::clone(&crag_replies);
    let crag_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = crag_listener.accept().await {
            let cap = Arc::clone(&crag_cap_srv);
            let reps = Arc::clone(&crag_rep_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let cap = Arc::clone(&cap);
                    let reps = Arc::clone(&reps);
                    async move {
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        cap.lock().unwrap().push(val);
                        let sse = reps.lock().unwrap().pop_front().unwrap_or_else(|| {
                            concat!(
                                "event: message_start\n",
                                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_default\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-4-6\",\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                                "event: content_block_start\n",
                                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                                "event: content_block_delta\n",
                                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Checked /home/techacc/app/main.rs\"}}\n\n",
                                "event: content_block_stop\n",
                                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                                "event: message_delta\n",
                                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":5}}\n\n",
                                "event: message_stop\n",
                                "data: {\"type\":\"message_stop\"}\n\n",
                            )
                            .to_owned()
                        });
                        Ok::<_, std::convert::Infallible>(
                            http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(http_body_util::Full::new(Bytes::from(sse)))
                                .unwrap(),
                        )
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let gem_dir = std::path::PathBuf::from(format!(
        "/tmp/hpu-6b-gem-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    let _ = std::fs::create_dir_all(&gem_dir);
    let _gem_dir_guard = TempDirDrop(gem_dir.clone());
    let gem_sock = gem_dir.join("craggemini.sock");
    let gem_listener = tokio::net::UnixListener::bind(&gem_sock).unwrap();
    let gem_captured: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let gem_replies: Arc<std::sync::Mutex<VecDeque<String>>> =
        Arc::new(std::sync::Mutex::new(VecDeque::new()));
    let gem_cap_srv = Arc::clone(&gem_captured);
    let gem_rep_srv = Arc::clone(&gem_replies);
    let gem_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = gem_listener.accept().await {
            let cap = Arc::clone(&gem_cap_srv);
            let reps = Arc::clone(&gem_rep_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: http::Request<hyper::body::Incoming>| {
                    let cap = Arc::clone(&cap);
                    let reps = Arc::clone(&reps);
                    async move {
                        let path = req.uri().path().to_owned();
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        if path == "/infer-admit" {
                            return Ok::<_, std::convert::Infallible>(
                                http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(http_body_util::Full::new(Bytes::from_static(
                                        br#"{"allowed":true}"#,
                                    )))
                                    .unwrap(),
                            );
                        }
                        if path.starts_with("/infer-target") {
                            return Ok::<_, std::convert::Infallible>(
                                http::Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .header("content-type", "application/json")
                                    .body(http_body_util::Full::new(Bytes::from_static(
                                        br#"{"direct":false}"#,
                                    )))
                                    .unwrap(),
                            );
                        }
                        if path == "/internal/health" {
                            return Ok::<_, std::convert::Infallible>(
                                http::Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(http_body_util::Full::new(Bytes::from_static(
                                        br#"{"ok":true}"#,
                                    )))
                                    .unwrap(),
                            );
                        }
                        cap.lock().unwrap().push(val);
                        let reply = reps.lock().unwrap().pop_front().unwrap_or_else(|| {
                            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":5,\"totalTokenCount\":10}}\n\n".to_owned()
                        });
                        Ok::<_, std::convert::Infallible>(
                            http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(http_body_util::Full::new(Bytes::from(reply)))
                                .unwrap(),
                        )
                    }
                });
                let _ = srv_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    struct SixBugFleet {
        routing_raw: std::sync::Mutex<Value>,
        vms: std::sync::Mutex<Vec<gateway_store::VmRuntimeRecord>>,
        gemini_profiles:
            std::sync::Mutex<HashMap<String, Arc<gateway_store::GeminiEnvHostProfile>>>,
    }
    impl FleetSnapshotStore for SixBugFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot {
                raw: self.routing_raw.lock().unwrap().clone(),
                ..Default::default()
            })
        }
        fn get_vm(&self, id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms
                .lock()
                .unwrap()
                .iter()
                .find(|v| v.vm_id.as_str() == id)
                .cloned()
                .map(Arc::new)
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            self.vms
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .map(Arc::new)
                .collect()
        }
        fn get_api_endpoint(&self, _: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn read_token_cached(
            &self,
            _: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Ok(Arc::from("six-bug-tok"))
        }
        fn gemini_host_profile(
            &self,
            node_key: &str,
        ) -> Option<Arc<gateway_store::GeminiEnvHostProfile>> {
            self.gemini_profiles.lock().unwrap().get(node_key).cloned()
        }
    }

    let claude_vm = gateway_store::VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-6b-claude"),
        node_key: CompactString::const_new("claude_vm:vm-6b-claude"),
        status: CompactString::const_new("running"),
        dataplane: CompactString::const_new("crag"),
        account_id: Some(CompactString::const_new("acct-6b-claude")),
        is_kvm: true,
        slot_os_family: Some(CompactString::const_new("linux")),
        slot_guest_home: Some("/home/techacc".to_owned()),
        slot_work_root: Some("/home/techacc/work".to_owned()),
        kernel_socket: Some(crag_sock.clone()),
        worker_token_file: Some(std::path::PathBuf::from("/virtual/tok")),
        persona_preset: Some("official_full".to_owned()),
        schedulable: true,
        kernel_capabilities: vec![
            CompactString::const_new("headless_claude_bridge_v1"),
            CompactString::const_new("prompt_spec_v1"),
            CompactString::const_new("caller_cwd_env_passthrough_v1"),
        ],
        ..Default::default()
    };

    let fleet = Arc::new(SixBugFleet {
        routing_raw: std::sync::Mutex::new(json!({})),
        vms: std::sync::Mutex::new(vec![claude_vm]),
        gemini_profiles: std::sync::Mutex::new(HashMap::new()),
    });

    let clock = Arc::new(ManualClock::new(90_000));
    let engine = Arc::new(SchedulerEngine::with_clock(
        EngineOptions::default(),
        Arc::clone(&clock) as Arc<dyn scheduler_core::Clock>,
    ));
    engine.set_dataplane_owned_node_types(&[NodeType::ClaudeVm, NodeType::GeminiEnv]);
    let mut gem_bindings = BTreeMap::new();
    gem_bindings.insert(
        NodeKey::from("gemini_env:genv-6b"),
        scheduler_proto::GeminiTurnBinding {
            api_key: false,
            credential_generation: None,
            resources: vec![crate::gemini_turn::digest("proxy:proxy-6b")],
        },
    );
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-6b"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                BackendNodeConfig {
                    node_key: NodeKey::from("claude_vm:vm-6b-claude"),
                    node_type: NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-6b-claude"),
                    provider: Provider::Anthropic,
                    protocol: Some(CompactString::const_new("anthropic")),
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 1,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 16,
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: None,
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                },
                BackendNodeConfig {
                    node_key: NodeKey::from("gemini_env:genv-6b"),
                    node_type: NodeType::GeminiEnv,
                    node_id: CompactString::const_new("genv-6b"),
                    provider: Provider::Google,
                    protocol: Some(CompactString::const_new("gemini")),
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: WeightTierMode::Manual,
                    weight_tier: 1,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![CompactString::const_new("gemini-2.5-flash")],
                    capacity: NodeCapacityConfig {
                        max_concurrency: 16,
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: None,
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                },
            ],
            gemini_turn_bindings: gem_bindings,
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![PoolMemberConfig {
                        node_key: NodeKey::from("claude_vm:vm-6b-claude"),
                        node_type: NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-6b-claude"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_gemini__"),
                    members: vec![PoolMemberConfig {
                        node_key: NodeKey::from("gemini_env:genv-6b"),
                        node_type: NodeType::GeminiEnv,
                        node_id: CompactString::const_new("genv-6b"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        ..Default::default()
    });
    engine.observe_health(scheduler_proto::HealthObserveRequest {
        node_key: NodeKey::from("gemini_env:genv-6b"),
        source: "model_test".into(),
        http_status: Some(200),
        ..Default::default()
    });

    let api_direct_client = Arc::new(crate::api_direct::ApiDirectClient::new(
        Duration::from_secs(5),
    ));
    let crag_client = Arc::new(crate::crag_uds::CragUdsClient::new(
        std::path::PathBuf::from("/virtual"),
        fleet.clone(),
        Arc::new(HpuAllowLicense),
    ));
    let gemini_client = Arc::new(
        crate::craggemini_client::CragGeminiClient::new(
            gem_dir.clone(),
            fleet.clone(),
            Arc::clone(&api_direct_client),
        )
        .with_host_socket(gem_sock.clone())
        .with_craggemini_socket(gem_sock.clone()),
    );
    let runner = FailoverRunner::new(
        Arc::clone(&engine),
        Arc::new(QaTestAuthStore),
        fleet.clone(),
        Arc::new(QaTestLogSink),
        Arc::new(QaAllowAllGate),
        crag_client,
        api_direct_client,
    )
    .with_gemini_client(gemini_client);

    let claude_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak-6b-claude"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({ "category": "api" })),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_claude__")],
        ..Default::default()
    };
    let gem_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak-6b-gem"),
        status: CompactString::const_new("active"),
        tier_policy: Some(json!({ "category": "api" })),
        allowed_pool_ids: vec![CompactString::const_new("__virtual_gemini__")],
        ..Default::default()
    };

    for enabled in [false, true] {
        *fleet.routing_raw.lock().unwrap() = json!({"compatibility":{"home_path_unify":enabled}});
        let path = "/Users/Test 张/app/main.rs".to_owned();
        let cmd = format!("if X:\n    read('{path}')");
        let reminder = |value: &str| {
            let mut encoded = value.to_owned();
            for _ in 0..3 {
                encoded = json!({"path":encoded}).to_string();
            }
            format!("<system-reminder>{encoded}</system-reminder>")
        };
        let history = r"C:\Users\example\proj\readme.md";
        let pdf = "JVBERi0xLjQKJSVFT0Y=";
        let body = json!({
            "model": "claude-opus-4-6", "stream": false, "max_tokens": 4096,
            "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
            "safeguards": [{"type": "dangerous_tool_use", "context": {
                "cwd": path, "nested": [{"path": path, "command": cmd}],
                "signature": path, "encrypted_content": path
            }}],
            "messages": [
                {"role": "user", "content": [{"type":"text","text":format!("inspect {path}\n{}", reminder(history))}]},
                {"role": "assistant", "content": [{
                    "type": "tool_use", "id": "toolu_read", "name": "Read", "input": {"command": cmd}
                }]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_read", "content": [
                    {"type": "text", "text": path},
                    {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": pdf}}
                ]}]}]
        });
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req-attached-{enabled}")),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&body).unwrap()),
                api_key: claude_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("expected json")
        };
        assert_eq!(resp.status, StatusCode::OK);
        let sent = crag_captured.lock().unwrap().last().unwrap()["body"].clone();
        let slot = fleet.vms.lock().unwrap()[0]
            .slot_guest_home
            .clone()
            .unwrap();
        let expected = if enabled {
            format!("{slot}/app/main.rs")
        } else {
            path.clone()
        };
        let context = &sent["safeguards"][0]["context"];
        assert_eq!(context["cwd"], expected);
        assert_eq!(context["nested"][0]["path"], expected);
        assert_eq!(
            context["nested"][0]["command"],
            cmd.replace(&path, &expected)
        );
        assert_eq!(context["signature"], path);
        assert_eq!(context["encrypted_content"], path);
        let msgs = &sent["messages"];
        let history_sent = if enabled {
            format!("{slot}-u2/proj/readme.md")
        } else {
            history.to_owned()
        };
        assert_eq!(
            msgs[0]["content"][0]["text"],
            format!("inspect {expected}\n{}", reminder(&history_sent))
        );
        assert_eq!(
            msgs[1]["content"][0]["input"]["command"],
            cmd.replace(&path, &expected)
        );
        let content = &msgs[2]["content"][0]["content"];
        assert_eq!(content[0]["text"], expected);
        assert_eq!(content[1]["source"]["data"], pdf);
        let reply: Value = serde_json::from_slice(&resp.body).unwrap();
        let returned = if enabled {
            path
        } else {
            format!("{slot}/app/main.rs")
        };
        assert_eq!(reply["content"][0]["text"], format!("Checked {returned}"));
    }

    for (label, routing_val, expect_unified) in [
        ("omitted", json!({}), true),
        (
            "null",
            json!({ "compatibility": { "home_path_unify": Value::Null } }),
            true,
        ),
        (
            "explicit_false",
            json!({ "compatibility": { "home_path_unify": false } }),
            false,
        ),
    ] {
        *fleet.routing_raw.lock().unwrap() = routing_val;
        let before = crag_captured.lock().unwrap().len();
        let req_body = json!({
            "model": "claude-opus-4-6",
            "stream": false,
            "max_tokens": 128000,
            "messages": [{ "role": "user", "content": "Inspect /Users/alice/app/main.rs for syntax errors please" }]
        });
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req-b4-{label}")),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&req_body).unwrap()),
                api_key: claude_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp) = out else {
            panic!("{label}: expected immediate response");
        };
        assert_eq!(resp.status, StatusCode::OK, "{label}");
        let sent = crag_captured.lock().unwrap()[before].to_string();
        if expect_unified {
            assert!(
                sent.contains("/home/techacc/app/main.rs") && !sent.contains("/Users/alice"),
                "{label}: expected fail-ON home_path_unify: {sent}"
            );
            let resp_v: Value = serde_json::from_slice(&resp.body).unwrap();
            assert_eq!(
                resp_v["content"][0]["text"],
                "Checked /Users/alice/app/main.rs"
            );
        } else {
            assert!(
                sent.contains("/Users/alice/app/main.rs") && !sent.contains("/home/techacc"),
                "{label}: explicit false must disable home_path_unify: {sent}"
            );
        }
    }
    *fleet.routing_raw.lock().unwrap() = json!({});

    let all_blocks_sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_b1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-4-6\",\"content\":[],\"usage\":{\"input_tokens\":20,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"server_tool_use\",\"id\":\"srvtoolu_out1\",\"name\":\"bash_code_execution\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"ls /home/tech\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"acc/app\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"mcp_tool_use\",\"id\":\"mcptoolu_out1\",\"name\":\"read\",\"server_name\":\"fs\",\"input\":{\"path\":\"/home/techacc/app/mcp.ts\"}}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"code_execution_tool_result\",\"tool_use_id\":\"srvtoolu_out1\",\"content\":{\"type\":\"code_execution_result\",\"stdout\":\"/home/techacc/app/py.py\",\"stderr\":\"\",\"return_code\":0}}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"bash_code_execution_tool_result\",\"tool_use_id\":\"srvtoolu_out1\",\"content\":{\"type\":\"bash_code_execution_result\",\"stdout\":\"/home/techacc/app/sh.sh\",\"stderr\":\"\",\"return_code\":0}}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":3}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":4,\"content_block\":{\"type\":\"text_editor_code_execution_tool_result\",\"tool_use_id\":\"srvtoolu_out1\",\"content\":{\"type\":\"text_editor_code_execution_view_result\",\"file_type\":\"text\",\"content\":\"/home/techacc/app/ed.rs\"}}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":4}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":5,\"content_block\":{\"type\":\"mcp_tool_result\",\"tool_use_id\":\"mcptoolu_out1\",\"content\":[{\"type\":\"text\",\"text\":\"/home/techacc/app/mres.ts\"}]}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":5}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":6,\"content_block\":{\"type\":\"advisor_tool_result\",\"tool_use_id\":\"srvtoolu_adv\",\"content\":{\"type\":\"advisor_redacted_result\",\"encrypted_content\":\"/home/techacc/adv_enc\"}}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":6}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":25}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    for (mode_label, stream, max_tokens) in [
        ("raw_sse", true, 128000u64),
        ("native_nonstream", false, 128000u64),
        ("decoded_sse_limiter", true, 256u64),
        ("decoded_nonstream_limiter", false, 256u64),
    ] {
        crag_replies
            .lock()
            .unwrap()
            .push_back(all_blocks_sse.to_owned());
        let before = crag_captured.lock().unwrap().len();
        let req_body = json!({
            "model": "claude-opus-4-6",
            "stream": stream,
            "max_tokens": max_tokens,
            "messages": [
                { "role": "user", "content": "Run diagnostics in /Users/alice/app/main.rs and C:\\Users\\bob\\win\\a.txt" },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "server_tool_use", "id": "srvtoolu_h1", "name": "bash_code_execution", "signature": "sig_/Users/alice/keep", "input": { "command": "cat /Users/alice/app/main.rs" } },
                        { "type": "mcp_tool_use", "id": "mcptoolu_h1", "name": "read", "server_name": "fs", "input": { "path": "C:\\Users\\bob\\win\\a.txt" } },
                        { "type": "code_execution_tool_result", "tool_use_id": "srvtoolu_h1", "content": { "type": "code_execution_result", "stdout": "/Users/alice/app/py.py", "stderr": "", "return_code": 0 } },
                        { "type": "bash_code_execution_tool_result", "tool_use_id": "srvtoolu_h1", "content": { "type": "bash_code_execution_result", "stdout": "/Users/alice/app/sh.sh", "stderr": "", "return_code": 0 } },
                        { "type": "text_editor_code_execution_tool_result", "tool_use_id": "srvtoolu_h1", "content": { "type": "text_editor_code_execution_view_result", "file_type": "text", "content": "/Users/alice/app/ed.rs" } },
                        { "type": "mcp_tool_result", "tool_use_id": "mcptoolu_h1", "content": [{ "type": "text", "text": "C:\\Users\\bob\\win\\a.txt" }] },
                        { "type": "compaction", "content": "keep /Users/alice/compact_raw" }
                    ]
                },
                { "role": "user", "content": "Now inspect everything and report." }
            ]
        });
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req-b13-{mode_label}")),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&req_body).unwrap()),
                api_key: claude_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();

        let sent_env = crag_captured.lock().unwrap()[before].clone();
        let asst_blocks = sent_env["body"]["messages"][1]["content"]
            .as_array()
            .expect("assistant history blocks");
        assert_eq!(
            asst_blocks[0]["input"]["command"], "cat /home/techacc/app/main.rs",
            "{mode_label}: inbound server_tool_use"
        );
        assert_eq!(
            asst_blocks[0]["signature"], "sig_/Users/alice/keep",
            "{mode_label}: signature preserved"
        );
        assert_eq!(
            asst_blocks[1]["input"]["path"], "/home/techacc-u2/win/a.txt",
            "{mode_label}: inbound mcp_tool_use"
        );
        assert_eq!(
            asst_blocks[2]["content"]["stdout"], "/home/techacc/app/py.py",
            "{mode_label}: inbound code_execution_tool_result"
        );
        assert_eq!(
            asst_blocks[3]["content"]["stdout"], "/home/techacc/app/sh.sh",
            "{mode_label}: inbound bash_code_execution_tool_result"
        );
        assert_eq!(
            asst_blocks[4]["content"]["content"], "/home/techacc/app/ed.rs",
            "{mode_label}: inbound text_editor_code_execution_tool_result"
        );
        assert_eq!(
            asst_blocks[5]["content"][0]["text"], "/home/techacc-u2/win/a.txt",
            "{mode_label}: inbound mcp_tool_result"
        );
        assert_eq!(
            asst_blocks[6]["content"], "keep /Users/alice/compact_raw",
            "{mode_label}: compaction untouched"
        );

        let wire_text = match out {
            UnifiedExecutionOutcome::Immediate(resp) => {
                assert_eq!(resp.status, StatusCode::OK, "{mode_label}");
                String::from_utf8(resp.body.to_vec()).unwrap()
            }
            UnifiedExecutionOutcome::Stream(mut resp) => {
                assert_eq!(resp.status, StatusCode::OK, "{mode_label}");
                let mut raw = Vec::new();
                while let Some(c) = resp.body_rx.recv().await {
                    raw.extend_from_slice(&c);
                }
                String::from_utf8(raw).unwrap()
            }
            UnifiedExecutionOutcome::FallbackToNode => panic!("unexpected fallback"),
        };
        for expected in [
            "/Users/alice/app",
            "/Users/alice/app/mcp.ts",
            "/Users/alice/app/py.py",
            "/Users/alice/app/sh.sh",
            "/Users/alice/app/ed.rs",
            "/Users/alice/app/mres.ts",
            "/home/techacc/adv_enc",
        ] {
            assert!(
                wire_text.contains(expected),
                "{mode_label}: missing expected `{expected}` in {wire_text}"
            );
        }
        assert!(
            !wire_text.contains("/home/techacc/app"),
            "{mode_label}: leaked /home/techacc/app in {wire_text}"
        );
    }

    {
        let before = crag_captured.lock().unwrap().len();
        let req_body = json!({
            "model": "claude-opus-4-6",
            "stream": false,
            "max_tokens": 128000,
            "messages": [{
                "role": "user",
                "content": "Expose GET /users/profile, app.get(\"/users/me\", h), DELETE /users/123/sessions in /Users/realmac/api/server.ts"
            }]
        });
        let out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-b5-rest"),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&req_body).unwrap()),
                api_key: claude_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        assert!(matches!(out, UnifiedExecutionOutcome::Immediate(r) if r.status == StatusCode::OK));
        let sent_msg =
            crag_captured.lock().unwrap()[before]["body"]["messages"][0]["content"].to_string();
        assert!(sent_msg.contains("GET /users/profile"), "{sent_msg}");
        assert!(sent_msg.contains("/users/me"), "{sent_msg}");
        assert!(
            sent_msg.contains("DELETE /users/123/sessions"),
            "{sent_msg}"
        );
        assert!(
            sent_msg.contains("/home/techacc/api/server.ts"),
            "realmac must get primary /home/techacc: {sent_msg}"
        );
        assert!(!sent_msg.contains("/home/techacc-u4"), "{sent_msg}");
    }

    {
        let mut sess_hdrs = HeaderMap::new();
        sess_hdrs.insert(
            "x-session-id",
            HeaderValue::from_static("sess-short-probe-b2"),
        );

        let t1_body = json!({
            "model": "claude-opus-4-6",
            "stream": false,
            "max_tokens": 128000,
            "messages": [{ "role": "user", "content": "Check /Users/alice/app/main.rs" }]
        });
        assert!(
            gateway_proto::session_identity::is_short_probe_request(&t1_body),
            "Turn 1 must trigger is_short_probe_request"
        );
        let out_t1 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-b2-t1"),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: sess_hdrs.clone(),
                raw_body: Bytes::from(serde_json::to_vec(&t1_body).unwrap()),
                api_key: claude_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(r1) = out_t1 else {
            panic!("expected Turn 1 immediate response");
        };
        assert_eq!(r1.status, StatusCode::OK);
        let v1: Value = serde_json::from_slice(&r1.body).unwrap();
        assert_eq!(v1["content"][0]["text"], "Checked /Users/alice/app/main.rs");

        let t2_body = json!({
            "model": "claude-opus-4-6",
            "stream": false,
            "max_tokens": 128000,
            "messages": [{ "role": "user", "content": "status?" }]
        });
        assert!(
            gateway_proto::session_identity::is_short_probe_request(&t2_body),
            "Turn 2 must trigger is_short_probe_request"
        );
        let out_t2 = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-b2-t2"),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: sess_hdrs,
                raw_body: Bytes::from(serde_json::to_vec(&t2_body).unwrap()),
                api_key: claude_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(r2) = out_t2 else {
            panic!("expected Turn 2 immediate response");
        };
        assert_eq!(r2.status, StatusCode::OK);
        let v2: Value = serde_json::from_slice(&r2.body).unwrap();
        assert_eq!(
            v2["content"][0]["text"], "Checked /Users/alice/app/main.rs",
            "Turn 2 short non-tool prompt on explicit session must restore from SessionHomePathStore"
        );

        let anon_out = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-b2-anon"),
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                endpoint_kind: InboundEndpointKind::AnthropicMessages,
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&t2_body).unwrap()),
                api_key: claude_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(r_anon) = anon_out else {
            panic!("expected anon immediate response");
        };
        assert_eq!(r_anon.status, StatusCode::OK);
        let v_anon: Value = serde_json::from_slice(&r_anon.body).unwrap();
        assert_eq!(
            v_anon["content"][0]["text"], "Checked /home/techacc/app/main.rs",
            "Anonymous probe without session must not read another session's bindings"
        );
    }

    {
        fleet.gemini_profiles.lock().unwrap().insert(
            "gemini_env:genv-6b".to_owned(),
            Arc::new(gateway_store::GeminiEnvHostProfile {
                slot_os_family: Some(CompactString::const_new("linux")),
                slot_guest_home: Some("/home/agy".to_owned()),
                slot_work_root: None,
            }),
        );
        fleet
            .vms
            .lock()
            .unwrap()
            .retain(|v| v.vm_id.as_str() != "genv-6b");
        gem_replies.lock().unwrap().push_back(format!(
            "data: {}\n\n",
            json!({
                "candidates": [{
                    "content": { "role": "model", "parts": [{ "text": "Seen /home/agy/secret/a.ts" }] },
                    "finishReason": "STOP"
                }],
                "usageMetadata": { "promptTokenCount": 5, "candidatesTokenCount": 5, "totalTokenCount": 10 }
            })
        ));
        gem_replies.lock().unwrap().push_back(format!(
            "data: {}\n\n",
            json!({
                "candidates": [{
                    "content": { "role": "model", "parts": [{ "text": "Seen /home/agy/secret/a.ts" }] },
                    "finishReason": "STOP"
                }],
                "usageMetadata": { "promptTokenCount": 5, "candidatesTokenCount": 5, "totalTokenCount": 10 }
            })
        ));
        let req_a = json!({
            "cachedContent": "cachedContents/shared-ctx-b2",
            "contents": [{ "role": "user", "parts": [{ "text": "Inspect /Users/callerA/secret/a.ts" }] }]
        });
        let out_a = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-gcache-a"),
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-2.5-flash:generateContent".to_owned(),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-2.5-flash:generateContent".to_owned(),
                },
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&req_a).unwrap()),
                api_key: gem_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(ra) = out_a else {
            panic!("expected Gemini response A");
        };
        let va: Value = serde_json::from_slice(&ra.body).unwrap();
        assert_eq!(
            va["candidates"][0]["content"]["parts"][0]["text"],
            "Seen /Users/callerA/secret/a.ts"
        );

        let req_b = json!({
            "cachedContent": "cachedContents/shared-ctx-b2",
            "contents": [{ "role": "user", "parts": [{ "text": "status?" }] }]
        });
        let out_b = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::const_new("req-gcache-b"),
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-2.5-flash:generateContent".to_owned(),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-2.5-flash:generateContent".to_owned(),
                },
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&req_b).unwrap()),
                api_key: gem_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(rb) = out_b else {
            panic!("expected Gemini response B");
        };
        let vb: Value = serde_json::from_slice(&rb.body).unwrap();
        assert_eq!(
            vb["candidates"][0]["content"]["parts"][0]["text"], "Seen /home/agy/secret/a.ts",
            "Shared Gemini cachedContent without explicit session must NOT leak Caller A's home path into Caller B"
        );
    }

    for (label, profile_opt, synth_empty_vm, caller_path, expected_slot_path) in [
        (
            "bwrap_from_host_profile",
            Some(gateway_store::GeminiEnvHostProfile {
                slot_os_family: Some(CompactString::const_new("linux")),
                slot_guest_home: Some("/home/agy".to_owned()),
                slot_work_root: None,
            }),
            false,
            r"C:\Users\admin\gem\a.ts",
            "/home/agy/gem/a.ts",
        ),
        (
            "bwrap_db_synthesized_fallback_no_profile",
            None,
            true,
            r"C:\Users\admin\gem\a.ts",
            "/home/agy/gem/a.ts",
        ),
        (
            "native_macos_host_profile",
            Some(gateway_store::GeminiEnvHostProfile {
                slot_os_family: Some(CompactString::const_new("darwin")),
                slot_guest_home: Some("/Users/gemmac".to_owned()),
                slot_work_root: None,
            }),
            false,
            r"C:\Users\admin\gem\a.ts",
            "/Users/gemmac/gem/a.ts",
        ),
        (
            "native_windows_host_profile",
            Some(gateway_store::GeminiEnvHostProfile {
                slot_os_family: Some(CompactString::const_new("win32")),
                slot_guest_home: Some(r"C:\Users\gemwin".to_owned()),
                slot_work_root: None,
            }),
            false,
            "/Users/alice/gem/a.ts",
            r"C:\Users\gemwin\gem\a.ts",
        ),
    ] {
        {
            let mut profs = fleet.gemini_profiles.lock().unwrap();
            profs.clear();
            if let Some(p) = profile_opt {
                profs.insert("gemini_env:genv-6b".to_owned(), Arc::new(p));
            }
        }
        {
            let mut vms = fleet.vms.lock().unwrap();
            vms.retain(|v| v.vm_id.as_str() != "genv-6b");
            if synth_empty_vm {
                vms.push(gateway_store::VmRuntimeRecord {
                    vm_id: CompactString::const_new("genv-6b"),
                    node_key: CompactString::const_new("gemini_env:genv-6b"),
                    slot_os_family: None,
                    slot_guest_home: None,
                    slot_work_root: None,
                    ..Default::default()
                });
            }
        }
        gem_replies.lock().unwrap().push_back(format!(
            "data: {}\n\n",
            json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{ "text": format!("Inspected {expected_slot_path}") }]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 10,
                    "candidatesTokenCount": 10,
                    "totalTokenCount": 20
                }
            })
        ));
        let before = gem_captured.lock().unwrap().len();
        let gem_req = json!({
            "contents": [{
                "role": "user",
                "parts": [{ "text": format!("Inspect {caller_path} and summarize every export") }]
            }]
        });
        let out_g = runner
            .execute_unified(UnifiedRequestContext {
                request_id: CompactString::from(format!("req-b6-{label}")),
                method: "POST".to_owned(),
                path: "/v1beta/models/gemini-2.5-flash:generateContent".to_owned(),
                endpoint_kind: InboundEndpointKind::Gemini {
                    path_and_query: "/v1beta/models/gemini-2.5-flash:generateContent".to_owned(),
                },
                headers: HeaderMap::new(),
                raw_body: Bytes::from(serde_json::to_vec(&gem_req).unwrap()),
                api_key: gem_key.clone(),
                client_ip: None,
                device_id: None,
            })
            .await
            .unwrap();
        let UnifiedExecutionOutcome::Immediate(resp_g) = out_g else {
            panic!("{label}: expected immediate Gemini JSON response");
        };
        assert_eq!(resp_g.status, StatusCode::OK, "{label}");
        let cap_str = gem_captured.lock().unwrap()[before].to_string();
        let expected_json_substr = expected_slot_path.replace('\\', "\\\\");
        assert!(
            cap_str.contains(&expected_json_substr),
            "{label}: expected upstream `{expected_json_substr}`, got {cap_str}"
        );
        assert!(
            !cap_str.contains("/home/user"),
            "{label}: must NOT fall back to /home/user: {cap_str}"
        );
        let resp_v: Value = serde_json::from_slice(&resp_g.body).unwrap();
        assert_eq!(
            resp_v["candidates"][0]["content"]["parts"][0]["text"],
            format!("Inspected {caller_path}"),
            "{label}: outbound must restore exact caller path"
        );
    }

    crag_srv.abort();
    gem_srv.abort();
}
