use super::*;
use crate::kernel::KernelSupervisor;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use vm2_panel::handlers::slots::detail::crag_telemetry_status;

const MAX_TELEMETRY_LOG_BYTES: usize = 65_536;
const MAX_TELEMETRY_AUDIT_BYTES: usize = 512 * 1024;
const MAX_TELEMETRY_APPLY_BYTES: usize = 16_384;

pub(super) fn sanitize_telemetry_iso(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    vm2_oauth::js::date_parse(s).map(|_| s.to_owned())
}

pub(super) fn sanitize_telemetry_error(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    let b = s.as_bytes();
    if !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
    {
        Some(s.to_owned())
    } else {
        None
    }
}

fn sanitize_telemetry_count(value: Option<&Value>) -> Option<u64> {
    let n = value?.as_u64()?;
    (n <= 9_007_199_254_740_991).then_some(n)
}

fn sanitize_telemetry_source(value: Option<&Value>) -> Option<String> {
    match value?.as_str()? {
        "native_cc" => Some("native_cc".to_owned()),
        "crag" => Some("crag".to_owned()),
        _ => None,
    }
}

pub fn sanitize_crag_telemetry_status(raw: Option<&Value>) -> Option<Value> {
    let v = crag_telemetry_status(raw);
    (!v.is_null()).then_some(v)
}

pub fn sanitize_crag_telemetry_log_entries(raw: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = raw else {
        return Vec::new();
    };
    let start = items.len().saturating_sub(40);
    let mut out = Vec::new();
    for record in &items[start..] {
        let Some(map) = record.as_object() else {
            continue;
        };
        let Some(at) = sanitize_telemetry_iso(map.get("at")) else {
            continue;
        };
        let Some(Value::Bool(ok)) = map.get("ok") else {
            continue;
        };
        let Some(events) = sanitize_telemetry_count(map.get("events")) else {
            continue;
        };
        let error = sanitize_telemetry_error(map.get("error"));
        let source = sanitize_telemetry_source(map.get("source"));
        let mut entry = Map::new();
        entry.insert("at".into(), Value::String(at));
        entry.insert("ok".into(), Value::Bool(*ok));
        entry.insert("events".into(), json!(events));
        entry.insert(
            "error".into(),
            error.map(Value::String).unwrap_or(Value::Null),
        );
        if let Some(src) = source {
            entry.insert("source".into(), Value::String(src));
        }
        if let Ok(line) = serde_json::to_string(&Value::Object(entry)) {
            out.push(line);
        }
    }
    out
}

fn decode_chunked(mut raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let pos = raw.windows(2).position(|w| w == b"\r\n")?;
        let line = std::str::from_utf8(&raw[..pos]).ok()?;
        let hex_len = line.split(';').next()?.trim();
        let len = usize::from_str_radix(hex_len, 16).ok()?;
        raw = &raw[pos + 2..];
        if len == 0 {
            return Some(out);
        }
        if raw.len() < len + 2 {
            return None;
        }
        out.extend_from_slice(&raw[..len]);
        raw = &raw[len + 2..];
    }
}

async fn uds_http_json(
    project_root: &Path,
    vm: &Value,
    method: &str,
    req_path: &str,
    body: Option<&Value>,
    timeout_ms: u64,
    max_response_bytes: usize,
) -> Result<(u16, Value), &'static str> {
    let exec = KernelExec::new(project_root, vm);
    let paths = kernel_paths(&exec);
    let Some(socket) = paths.socket_path else {
        return Err("worker_socket_missing");
    };
    let token = paths
        .token_path
        .and_then(|t| fs::read_to_string(t).ok())
        .map(|t| t.trim().to_owned())
        .unwrap_or_default();
    if token.is_empty() {
        return Err("worker_token_missing");
    }
    let payload = body
        .map(|b| serde_json::to_vec(b).unwrap_or_else(|_| b"{}".to_vec()))
        .unwrap_or_default();
    let timeout = Duration::from_millis(timeout_ms.max(100));

    let call = async {
        let mut stream = UnixStream::connect(&socket)
            .await
            .map_err(|_| "worker_transport_error")?;
        let mut req = format!(
            "{method} {req_path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nx-kin-internal-token: {token}\r\nx-internal-token: {token}\r\n"
        );
        if body.is_some() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        req.push_str("\r\n");
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|_| "worker_transport_error")?;
        if !payload.is_empty() {
            stream
                .write_all(&payload)
                .await
                .map_err(|_| "worker_transport_error")?;
        }
        stream.flush().await.map_err(|_| "worker_transport_error")?;

        let cap = max_response_bytes.saturating_add(16_384);
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream
                .read(&mut buf)
                .await
                .map_err(|_| "worker_transport_error")?;
            if n == 0 {
                break;
            }
            if raw.len().saturating_add(n) > cap {
                return Err("worker_response_too_large");
            }
            raw.extend_from_slice(&buf[..n]);
        }
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("worker_transport_error")?;
        let head = std::str::from_utf8(&raw[..header_end]).map_err(|_| "worker_transport_error")?;
        let mut lines = head.split("\r\n");
        let status_line = lines.next().ok_or("worker_transport_error")?;
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or("worker_transport_error")?;
        let mut chunked = false;
        let mut content_len: Option<usize> = None;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                let vl = v.trim();
                if kl == "transfer-encoding" && vl.to_ascii_lowercase().contains("chunked") {
                    chunked = true;
                } else if kl == "content-length" {
                    content_len = vl.parse().ok();
                }
            }
        }
        let body_slice = &raw[header_end + 4..];
        let body_bytes: Vec<u8> = if chunked {
            decode_chunked(body_slice).ok_or("worker_transport_error")?
        } else if let Some(len) = content_len {
            if len > max_response_bytes {
                return Err("worker_response_too_large");
            }
            body_slice[..body_slice.len().min(len)].to_vec()
        } else {
            if body_slice.len() > max_response_bytes {
                return Err("worker_response_too_large");
            }
            body_slice.to_vec()
        };
        let parsed = serde_json::from_slice::<Value>(&body_bytes).unwrap_or(Value::Null);
        Ok((status, parsed))
    };

    match tokio::time::timeout(timeout, call).await {
        Ok(r) => r,
        Err(_) => Err("worker_timeout"),
    }
}

pub async fn uds_telemetry_apply(
    project_root: &Path,
    vm: &Value,
    body: &Value,
    timeout_ms: u64,
) -> (u16, Value) {
    match uds_http_json(
        project_root,
        vm,
        "POST",
        "/internal/v1/telemetry/apply",
        Some(body),
        timeout_ms,
        MAX_TELEMETRY_APPLY_BYTES,
    )
    .await
    {
        Ok(r) => r,
        Err(code) => (
            0,
            json!({ "error": { "code": code, "message": "Slot control request failed" } }),
        ),
    }
}

pub async fn fetch_crag_telemetry_log(project_root: &Path, vm: &Value, timeout_ms: u64) -> Value {
    match uds_http_json(
        project_root,
        vm,
        "GET",
        "/internal/v1/telemetry/log",
        None,
        timeout_ms,
        MAX_TELEMETRY_LOG_BYTES,
    )
    .await
    {
        Err(_) => json!({ "ok": false, "unsupported": true, "status": 0, "transportError": true }),
        Ok((status, _)) if status == 404 || status == 405 || status == 0 => {
            json!({ "ok": false, "unsupported": true, "status": status })
        }
        Ok((status, body))
            if status == 200 && body.is_object() && body.get("ok") == Some(&Value::Bool(true)) =>
        {
            let entries = sanitize_crag_telemetry_log_entries(body.get("entries"));
            let status_v = sanitize_crag_telemetry_status(body.get("status"));
            json!({
                "ok": true,
                "entries": entries,
                "status": status_v.unwrap_or(Value::Null),
            })
        }
        Ok((status, body)) => {
            let err_code = sanitize_telemetry_error(
                body.pointer("/error/code")
                    .or_else(|| body.pointer("/error/type")),
            )
            .unwrap_or_else(|| "telemetry_log_unavailable".into());
            json!({
                "ok": false,
                "unsupported": false,
                "status": status,
                "error": err_code,
            })
        }
    }
}

pub async fn read_crag_telemetry_audit(
    project_root: &Path,
    vm: &Value,
    timeout_ms: u64,
) -> Result<String, String> {
    let (status, body) = uds_http_json(
        project_root,
        vm,
        "POST",
        "/internal/v1/telemetry/audit",
        Some(&json!({})),
        timeout_ms,
        MAX_TELEMETRY_AUDIT_BYTES,
    )
    .await
    .map_err(|_| "telemetry_audit_unavailable".to_owned())?;
    if !(200..300).contains(&status) {
        return Err("telemetry_audit_unavailable".into());
    }
    let Some(Value::Array(rows)) = body.get("rows") else {
        return Err("telemetry_audit_unavailable".into());
    };
    let lines: Vec<String> = rows
        .iter()
        .filter_map(|r| serde_json::to_string(r).ok())
        .collect();
    Ok(lines.join("\n"))
}

fn may_run_live_crag_slot(vm: &Value, routing: &Value, host_native: bool) -> bool {
    let js_vm = from_serde(vm);
    if is_codex_vm(&js_vm) || host_native {
        return false;
    }
    let status = vm
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if status == "stopped" {
        return false;
    }
    vm2_slot::engine::resolve_kernel_dataplane(&js_vm, &from_serde(routing)) == Some("crag")
}

pub async fn read_crag_telemetry_runtime(
    vm: &Value,
    routing: &Value,
    supervisor: &KernelSupervisor,
    host_native: bool,
) -> Option<Value> {
    let id = str_trimmed(vm.get("id"));
    if !valid_slot_id(&id) || !may_run_live_crag_slot(vm, routing, host_native) {
        return None;
    }
    let observed = supervisor.health(vm, 2500).await;
    if observed.get("ok") != Some(&Value::Bool(true)) {
        return None;
    }
    sanitize_crag_telemetry_status(observed.get("telemetry"))
}

pub fn read_local_telemetry_log(vm: &Value, slot_dir: &Path) -> Result<String, String> {
    let run_dir = vm
        .get("runtime")
        .and_then(|r| r.get("worker_run_dir"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| slot_dir.join("run"));
    let file = run_dir.join("telemetry-upload.log");
    let cpath =
        std::ffi::CString::new(file.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: NUL-terminated path, plain open syscall.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(String::new());
        }
        return Err(err.to_string());
    }
    // SAFETY: freshly opened owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut f = fs::File::from(owned);
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_TELEMETRY_LOG_BYTES as u64 {
        return Ok(String::new());
    }
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut buf).map_err(|e| e.to_string())?;
    if buf.len() > MAX_TELEMETRY_LOG_BYTES {
        return Ok(String::new());
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub async fn read_slot_telemetry_log(
    seed_hosts: &SeedHosts,
    vm: &Value,
    slot_dir: &Path,
) -> Result<String, String> {
    let Some(nid) = node_id(vm) else {
        return read_local_telemetry_log(vm, slot_dir);
    };
    let node = seed_hosts
        .node
        .get()
        .ok_or_else(|| "cluster node runtime is not attached".to_owned())?;
    let ns = vm2_cluster::remote_slot::NodeSession::open(&node.mgr, &nid)
        .await
        .map_err(|e| e.message)?;
    let id = str_trimmed(vm.get("id"));
    let root = vm2_cluster::manager::remote_slot_dir(&ns.host, &id);
    let bytes = vm2_cluster::remote_fs::read_remote_file_no_follow(
        &*ns.conn.session,
        &format!("{root}/run/telemetry-upload.log"),
        Some(MAX_TELEMETRY_LOG_BYTES),
    )
    .await
    .map_err(|e| e.message)?;
    Ok(bytes
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default())
}

pub async fn read_telemetry_upload_log_with_status(
    project_root: &Path,
    vm: &Value,
    routing: &Value,
    supervisor: &KernelSupervisor,
    seed_hosts: &SeedHosts,
    host_native: bool,
) -> Result<Value, String> {
    let id = str_trimmed(vm.get("id"));
    if !valid_slot_id(&id) {
        return Ok(json!({ "entries": [], "status": null }));
    }
    let mut text: Option<String> = None;
    if may_run_live_crag_slot(vm, routing, host_native) {
        let live = fetch_crag_telemetry_log(project_root, vm, 2500).await;
        if live.get("ok") == Some(&Value::Bool(true)) {
            if let Some(Value::Array(arr)) = live.get("entries") {
                let start = arr.len().saturating_sub(40);
                let entries: Vec<Value> = arr[start..]
                    .iter()
                    .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                    .cloned()
                    .collect();
                let status = sanitize_crag_telemetry_status(live.get("status"));
                return Ok(json!({
                    "entries": entries,
                    "status": status.unwrap_or(Value::Null),
                }));
            }
        }
        let observed = supervisor.health(vm, 2500).await;
        if supports_crag_telemetry_audit(&observed) {
            if let Ok(audit) = read_crag_telemetry_audit(project_root, vm, 2500).await {
                text = Some(audit);
            }
        }
    }
    let raw = match text {
        Some(t) => t,
        None => {
            let slot_dir = project_root.join("vms").join(&id);
            read_slot_telemetry_log(seed_hosts, vm, &slot_dir).await?
        }
    };
    let non_empty: Vec<&str> = raw.lines().filter(|l| !l.is_empty()).collect();
    let start = non_empty.len().saturating_sub(40);
    let mut entries = Vec::new();
    for line in &non_empty[start..] {
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(Value::String(at)) = rec.get("at") else {
            continue;
        };
        let Some(Value::Bool(ok)) = rec.get("ok") else {
            continue;
        };
        let Some(events) = sanitize_telemetry_count(rec.get("events")) else {
            continue;
        };
        let error = sanitize_telemetry_error(rec.get("error"));
        let source = sanitize_telemetry_source(rec.get("source"));
        let mut entry = Map::new();
        entry.insert("at".into(), Value::String(at.clone()));
        entry.insert("ok".into(), Value::Bool(*ok));
        entry.insert("events".into(), json!(events));
        entry.insert(
            "error".into(),
            error.map(Value::String).unwrap_or(Value::Null),
        );
        if let Some(src) = source {
            entry.insert("source".into(), Value::String(src));
        }
        if let Ok(s) = serde_json::to_string(&Value::Object(entry)) {
            entries.push(Value::String(s));
        }
    }
    Ok(json!({ "entries": entries, "status": null }))
}
