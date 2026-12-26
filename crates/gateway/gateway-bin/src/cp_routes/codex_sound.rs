//! The Sound tools of the restricted MCP endpoint: which task and file a call refers to, who may
//! use them, and whether the task in a reply has been paid for.
//!
//! The kernel checks the other arguments. Before it uses a `voice_id` it looks that up in the
//! public catalog, on the same account and in the same upstream session, so a voice private to
//! the account is refused there.

use super::codex_media::{MediaCall, json_rpc_failure};
use super::codex_video::{
    Done, Operation, bad_reply, dispatch, invalid, json_reply, registry_unavailable, reject, save,
    url_hash, valid_file_id,
};
use crate::p2_routes::{codex_account_ref, codex_free_plan};
use crate::proxy::GatewayDataPlane;
use axum::response::Response;
use gateway_store::ApiKeyAuthRecord;
use gateway_upstream::{CodexFileLookupResult, CodexFileOwnership, CodexMediaKind, CodexSoundTask};
use scheduler_proto::{NodeKey, NodeType, ScheduleError};
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// `codex_connector_id` of an upload that Sound may extend.
pub(super) const CONNECTOR: &str = "connector_openai_audiogen";
const RESULT: &str = "sound.get_audio_result";

/// Which charge a tool makes. Both make new audio, so they are sent once and never again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SoundCharge {
    Generate,
    Extend,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SoundCall {
    pub(super) name: &'static str,
    pub(super) charge: Option<SoundCharge>,
    pub(super) task: Option<String>,
    /// File ID and the hash of the `download_url` it is presented with.
    pub(super) file: Option<(String, String)>,
}

pub(super) fn is_sound_tool(message: &Value) -> bool {
    message["params"]["name"]
        .as_str()
        .is_some_and(|name| name.starts_with("sound."))
}

/// Polling collects audio the key already paid for, so it works after that used up its quota.
pub(super) fn collects_paid_task(message: &Value) -> bool {
    message["method"] == "tools/call" && message["params"]["name"] == RESULT
}

fn text(args: &Map<String, Value>, key: &'static str) -> Result<Option<String>, Response> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    match value.as_str().map(str::trim) {
        Some(text) if !text.is_empty() => Ok(Some(text.to_owned())),
        _ => Err(invalid(format!(
            "arguments.{key} must be a non-empty string"
        ))),
    }
}

/// Reads what decides access and charge. Everything else is the kernel's to check.
pub(super) fn parse_call(message: &Value) -> Result<SoundCall, Response> {
    let params = &message["params"];
    let args = params["arguments"]
        .as_object()
        .ok_or_else(|| invalid("The Sound tool needs an arguments object"))?;
    let mut call = SoundCall {
        name: "",
        charge: None,
        task: None,
        file: None,
    };
    call.name = match params["name"].as_str() {
        Some("sound.generate_audio") => {
            if args.contains_key("source_state") || args.contains_key("voice_id") {
                return Err(invalid(
                    "source_state and voice_id belong to sound.extend_audio",
                ));
            }
            call.charge = Some(SoundCharge::Generate);
            call.task = text(args, "retry_task_id")?;
            "sound.generate_audio"
        }
        Some("sound.extend_audio") => {
            let voice = text(args, "voice_id")?;
            if voice.is_some() == args.contains_key("source_state") {
                return Err(invalid("Give either source_state or voice_id, not both"));
            }
            if let Some(state) = args.get("source_state") {
                let id = state["file_id"].as_str().filter(|id| valid_file_id(id));
                let url = state["download_url"].as_str().filter(|url| !url.is_empty());
                let (Some(id), Some(url)) = (id, url) else {
                    return Err(invalid("source_state needs file_id and download_url"));
                };
                call.file = Some((id.to_owned(), url_hash(url)));
            }
            call.charge = Some(SoundCharge::Extend);
            call.task = text(args, "retry_task_id")?;
            "sound.extend_audio"
        }
        Some(RESULT) => {
            call.task = text(args, "task_id")?;
            if call.task.is_none() {
                return Err(invalid("arguments.task_id is required"));
            }
            RESULT
        }
        Some("sound.list_voices") => {
            if params["arguments"] != json!({"source": "voicecaster"}) {
                return Err(invalid(
                    r#"sound.list_voices only accepts {"source":"voicecaster"}"#,
                ));
            }
            "sound.list_voices"
        }
        Some("sound.get_voice") => {
            if text(args, "voice_id")?.is_none() {
                return Err(invalid("arguments.voice_id is required"));
            }
            "sound.get_voice"
        }
        _ => return Err(invalid("Unsupported Sound tool")),
    };
    Ok(call)
}

/// As with files, one answer covers every reason so IDs cannot be probed.
pub(super) fn task_unavailable() -> Response {
    reject(
        404,
        "sound_task_unavailable",
        "The Sound task is unavailable for this API key",
    )
}

pub(super) fn file_unavailable() -> Response {
    reject(
        404,
        "sound_file_unavailable",
        "The Sound source file is unavailable for this API key; upload it again",
    )
}

/// Tasks share the registry with files, under keys no upload can have.
fn task_key(id: &str) -> String {
    format!("sound-task:{id}")
}

pub(super) async fn owned_task(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    id: &str,
) -> Result<CodexFileOwnership, Response> {
    let found = dp
        .failover
        .codex_file_registry()
        .lookup_checked(&task_key(id), api_key.id.as_str())
        .await
        .map_err(|_| registry_unavailable())?;
    match found {
        CodexFileLookupResult::Owned(owner) if owner.sound_task.is_some() => Ok(owner),
        _ => Err(task_unavailable()),
    }
}

/// Codex slots Sound must not run on: free ones, and those whose plan is not known.
pub(super) fn unpaid_nodes(dp: &GatewayDataPlane) -> Vec<NodeKey> {
    let config = dp.engine.config_snapshot();
    config
        .raw
        .nodes
        .iter()
        .filter(|node| node.node_type == NodeType::CodexVm)
        .filter(|node| {
            dp.fleet_store
                .get_vm(&node.node_id)
                .and_then(|vm| codex_free_plan(&config, node, &vm))
                != Some(false)
        })
        .map(|node| node.node_key.clone())
        .collect()
}

/// The refusal when no slot the key can reach was even a candidate. A paid account that is only
/// busy or cooling down keeps the scheduler's own answer.
pub(super) fn no_paid_account(err: &ScheduleError, ruled_out: &[NodeKey]) -> Option<Response> {
    let explain = err.explain()?;
    let mut seen = explain
        .order
        .iter()
        .map(|entry| &entry.node)
        .chain(explain.excluded.iter().map(|entry| &entry.node));
    seen.all(|node| ruled_out.contains(node)).then(|| {
        reject(
            503,
            "sound_account_unavailable",
            "Sound needs a paid ChatGPT account, and none is available for this API key",
        )
    })
}

/// Binds the task in a successful reply to the key. The charge is only dropped when that is the
/// task the call asked to `retry` and the key has paid for it already.
pub(super) async fn settle(
    call: &mut MediaCall,
    done: &Done,
    retry: Option<&str>,
) -> Result<(), Response> {
    let Some(id) = task_id(&done.body) else {
        tracing::warn!(request_id = %call.req_id, "sound reply names no task, it cannot be polled");
        return Ok(());
    };
    let key = task_key(&id);
    let found = call
        .dp
        .failover
        .codex_file_registry()
        .lookup_checked(&key, call.api_key.id.as_str())
        .await
        .map_err(|_| registry_unavailable())?;
    let mut owner = match found {
        CodexFileLookupResult::Owned(owner) => owner,
        CodexFileLookupResult::ForbiddenOwner => return Err(task_unavailable()),
        CodexFileLookupResult::NotTracked => done.ownership(&call.api_key),
    };
    let charged = owner.sound_task.is_some_and(|task| task.charged);
    if charged && retry == Some(id.as_str()) {
        call.waive_charge();
        return Ok(());
    }
    owner.sound_task = Some(CodexSoundTask { charged });
    call.unpaid = Some((key.clone(), owner.clone()));
    owner.sound_task = Some(CodexSoundTask { charged: true });
    save(&call.dp, &key, owner).await
}

/// The task a reply names: its receipt, or the one `Task ID:` label next to finished audio.
/// Nothing else in the reply is searched.
fn task_id(raw: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Reply {
        result: Output,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Output {
        structured_content: Option<Value>,
        #[serde(default)]
        content: Vec<Block>,
    }
    #[derive(Deserialize)]
    struct Block {
        #[serde(rename = "type")]
        kind: String,
        text: Option<String>,
    }
    fn receipt(value: &Value) -> Option<String> {
        value["task_id"].as_str().map(str::to_owned)
    }

    let output = serde_json::from_slice::<Reply>(raw).ok()?.result;
    let texts = || {
        output
            .content
            .iter()
            .filter(|block| block.kind == "text")
            .filter_map(|block| block.text.as_deref())
    };
    let labelled = || {
        let audio = |block: &Block| block.kind == "resource_link";
        output.content.iter().any(audio).then_some(())?;
        let mut labels = texts().filter_map(|text| text.trim().strip_prefix("Task ID:"));
        let label = labels.next()?.trim().to_owned();
        labels.next().is_none().then_some(label)
    };
    let id = output
        .structured_content
        .as_ref()
        .and_then(receipt)
        .or_else(|| texts().find_map(|text| receipt(&serde_json::from_str(text).ok()?)))
        .or_else(labelled)?;
    // A word that is not an ID would be shared by unrelated keys.
    let hex = id
        .strip_prefix("ag_")
        .or_else(|| id.strip_prefix("audiogen_"))?;
    (hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(id)
}

/// `tools/list` with both kinds switched on. The kernel lists each on its own, and Sound may need
/// another account. A kind that fails is left out, so neither can take the other down.
pub(super) async fn list_all_tools(
    call: &mut MediaCall,
    body: &Value,
    model: &str,
) -> Result<Response, Response> {
    let mut tools = Vec::new();
    let mut listed = false;
    let mut failed = None;
    for kind in [CodexMediaKind::Video, CodexMediaKind::Sound] {
        let done = dispatch(call, Operation::mcp(kind, model, body)).await;
        let failure = match done {
            Ok(done) => match (json_rpc_failure(&done.body), tools_of(&done.body)) {
                (None, Some(found)) => {
                    tools.extend(found);
                    listed = true;
                    continue;
                }
                (None, None) => (None, Err(bad_reply())),
                (code, _) => (code, Ok(json_reply(done.body))),
            },
            Err(resp) => (None, Err(resp)),
        };
        failed.get_or_insert(failure);
    }
    if let Some((code, resp)) = failed
        && !listed
    {
        call.failure = code;
        return resp;
    }
    let reply = json!({"jsonrpc": "2.0", "id": body["id"], "result": {"tools": tools}});
    Ok(json_reply(reply.to_string().into()))
}

fn tools_of(raw: &[u8]) -> Option<Vec<Value>> {
    #[derive(Deserialize)]
    struct Reply {
        result: List,
    }
    #[derive(Deserialize)]
    struct List {
        tools: Vec<Value>,
    }
    Some(serde_json::from_slice::<Reply>(raw).ok()?.result.tools)
}

/// A new record for the account that served `done`.
impl Done {
    pub(super) fn ownership(&self, api_key: &ApiKeyAuthRecord) -> CodexFileOwnership {
        CodexFileOwnership {
            api_key_id: api_key.id.clone(),
            node_key: self.vm.node_key.clone(),
            node_id: self.vm.vm_id.clone(),
            account_ref: codex_account_ref(&self.vm).into(),
            account_id: self.vm.account_id.clone(),
            env_generation: self.env_generation,
            binding_generation: Some(self.binding_generation),
            video: None,
            sound_task: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TASK: &str = "ag_0123456789abcdef0123456789abcdef";
    const OTHER: &str = "audiogen_0123456789abcdef0123456789abcdef";

    fn call(name: &str, arguments: Value) -> Result<SoundCall, u16> {
        parse_call(&json!({"params": {"name": name, "arguments": arguments}}))
            .map_err(|resp| resp.status().as_u16())
    }

    #[test]
    fn arguments_name_one_source_and_only_the_public_catalog() {
        let state = json!({"file_id": "file_1", "download_url": "https://blob.invalid/a"});
        for (name, args) in [
            ("sound.create_voice", json!({})),
            ("sound.list_voices", json!({})),
            ("sound.list_voices", json!({"source": "personal"})),
            (
                "sound.list_voices",
                json!({"source": "voicecaster", "after": "x"}),
            ),
            ("sound.get_voice", json!({})),
            ("sound.get_audio_result", json!({})),
            ("sound.get_audio_result", json!({"task_id": 1})),
            ("sound.generate_audio", json!({"voice_id": "voice_1"})),
            ("sound.generate_audio", json!({"source_state": state})),
            ("sound.generate_audio", json!({"retry_task_id": ""})),
            ("sound.extend_audio", json!({})),
            (
                "sound.extend_audio",
                json!({"voice_id": "voice_1", "source_state": state}),
            ),
            (
                "sound.extend_audio",
                json!({"source_state": {"file_id": "file_1"}}),
            ),
            (
                "sound.extend_audio",
                json!({"source_state": {"file_id": "../x", "download_url": "u"}}),
            ),
            ("sound.generate_audio", json!("text")),
        ] {
            assert_eq!(call(name, args.clone()), Err(400), "{name} {args}");
        }
        assert!(call("sound.list_voices", json!({"source": "voicecaster"})).is_ok());
        let extend = call(
            "sound.extend_audio",
            json!({"source_state": state, "retry_task_id": TASK}),
        )
        .unwrap();
        assert_eq!(extend.charge, Some(SoundCharge::Extend));
        assert_eq!(extend.task.as_deref(), Some(TASK));
        assert_eq!(
            extend.file,
            Some(("file_1".to_owned(), url_hash("https://blob.invalid/a")))
        );
    }

    #[test]
    fn a_task_comes_from_the_receipt_or_the_only_label_beside_audio() {
        let link = json!({"type": "resource_link", "uri": "sediment://file_a"});
        let text = |text: String| json!({"type": "text", "text": text});
        let label = |id: &str| text(format!("Task ID: {id}"));
        for (result, want) in [
            (json!({"structuredContent": {"task_id": TASK}}), Some(TASK)),
            (
                json!({"structuredContent": null, "content":
                    [text(json!({"task_id": TASK, "status": "pending"}).to_string())]}),
                Some(TASK),
            ),
            (json!({"content": [link, label(OTHER)]}), Some(OTHER)),
            (json!({"content": [label(TASK)]}), None),
            (json!({"content": [link, label(TASK), label(OTHER)]}), None),
            (
                json!({"content": [link, text(format!("See Task ID: {TASK}"))]}),
                None,
            ),
            (json!({"content": [link, label("pending")]}), None),
            (json!({"structuredContent": {"task_id": "pending"}}), None),
            (json!({"content": [link]}), None),
        ] {
            let raw = json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string();
            assert_eq!(task_id(raw.as_bytes()).as_deref(), want, "{raw}");
        }
    }
}
