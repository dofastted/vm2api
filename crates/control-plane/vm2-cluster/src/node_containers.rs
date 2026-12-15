//! The cluster page's container panel on a node (`docker-remote.mjs:316-541`, C1x):
//! `buildCreateSpec` / `createAndStartContainer`, `containerAction`, `removeContainer`,
//! `containerLogs` (+ `demuxDockerLog`) and `dockerInfo`, over the node's Engine client
//! (`manager.docker(id)`). Request paths, bodies, timeouts, accepted statuses and error codes
//! are Node's (golden `node_containers.json`, recorded against the fake daemon).
//!
//! Nothing here deletes or renames anything on its own: removal is the operator's explicit
//! `DELETE …/docker/containers/:cid`; "absent" never triggers a write.

use std::time::Duration;

use serde_json::{Map, Value, json};
use vm2_slot::docker_engine::{
    DockerConnector, Engine, EngineError, RawResponse, docker_message, encode_uri_component,
    valid_container_name, valid_container_ref,
};
use vm2_slot::jscompat_local::json::JsValue;

use crate::error::{ClusterError, ClusterResult};
use crate::manager::js_string;
use crate::node_images::{NodeEngine, pull_image};
use crate::ssh::text::js_trim;

/// `dockerRequest`'s default `timeoutMs`.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

fn engine_err(e: EngineError) -> ClusterError {
    ClusterError::new(e.status, e.code, e.message)
}

/// A V8 `TypeError` escaping `createAndStartContainer`: the route's `fail` answers it 500
/// `cluster_error` with the error's message.
fn type_error(message: String) -> ClusterError {
    ClusterError::new(500, "cluster_error", message)
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(_) => true,
    }
}

/// `for (const raw of v || [])`: an array yields its items, a string its code points; a
/// truthy value that is neither throws V8's `TypeError`.
fn js_iter(v: Option<&Value>) -> ClusterResult<Vec<Value>> {
    if !truthy(v) {
        return Ok(Vec::new());
    }
    let tail = "is not iterable (cannot read property Symbol(Symbol.iterator))";
    match v {
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(Value::String(s)) => Ok(s.chars().map(|c| Value::String(c.into())).collect()),
        Some(x @ Value::Number(_)) => Err(type_error(format!("number {} {tail}", js_string(x)))),
        Some(Value::Bool(_)) => Err(type_error(format!("boolean true {tail}"))),
        _ => Err(type_error(format!("object {tail}"))),
    }
}

/// `normalizeImageRef(image)`: `nginx` → `nginx:latest`; tags, digests and registry ports kept.
pub fn normalize_image_ref(image: &str) -> String {
    let r = js_trim(image);
    if r.contains('@') {
        return r.to_string();
    }
    let last = r.rfind('/').map_or(0, |i| i + 1);
    if r[last..].contains(':') {
        r.to_string()
    } else {
        format!("{r}:latest")
    }
}

/// `IMAGE_RE`: `/^[a-z0-9][a-z0-9._\-/:@]{0,254}$/i`.
fn valid_image(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 255
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b'/' | b':' | b'@')
        })
}

/// `ENV_KEY_RE`: `/^[A-Za-z_][A-Za-z0-9_]*$/`.
fn valid_env_key(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

fn digits(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|c| c.is_ascii_digit())
}

/// `/^(?:(\d{1,3}(?:\.\d{1,3}){3}):)?(\d{1,5}):(\d{1,5})(?:\/(tcp|udp))?$/` →
/// `(host ip, host port, container port, protocol)`.
fn parse_port(s: &str) -> Option<(String, u32, u32, &'static str)> {
    let (head, proto) = match s.split_once('/') {
        Some((h, "tcp")) => (h, "tcp"),
        Some((h, "udp")) => (h, "udp"),
        Some(_) => return None,
        None => (s, "tcp"),
    };
    let parts: Vec<&str> = head.split(':').collect();
    let (ip, host, container) = match parts.as_slice() {
        [h, c] => ("", *h, *c),
        [ip, h, c] => {
            let quads: Vec<&str> = ip.split('.').collect();
            if quads.len() != 4 || !quads.iter().all(|q| digits(q, 3)) {
                return None;
            }
            (*ip, *h, *c)
        }
        _ => return None,
    };
    if !digits(host, 5) || !digits(container, 5) {
        return None;
    }
    Some((
        ip.to_string(),
        host.parse().ok()?,
        container.parse().ok()?,
        proto,
    ))
}

/// `buildCreateSpec(input)`: the validated create request.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateSpec {
    pub name: Option<String>,
    pub image: String,
    pub body: Value,
}

/// `buildCreateSpec(input)`.
pub fn build_create_spec(input: &Value) -> ClusterResult<CreateSpec> {
    if input.is_null() {
        return Err(type_error(
            "Cannot read properties of null (reading 'image')".into(),
        ));
    }
    let field = |k: &str| input.as_object().and_then(|o| o.get(k));
    let image_raw = if truthy(field("image")) {
        js_string(field("image").unwrap_or(&Value::Null))
    } else {
        String::new()
    };
    let image = js_trim(&image_raw).to_string();
    if !valid_image(&image) {
        return Err(ClusterError::new(400, "invalid_image", "镜像名不合法"));
    }
    let name = if truthy(field("name")) {
        js_trim(&js_string(field("name").unwrap_or(&Value::Null))).to_string()
    } else {
        String::new()
    };
    if !name.is_empty() && !valid_container_name(&name) {
        return Err(ClusterError::new(
            400,
            "invalid_name",
            "容器名只能用字母数字和 _ . -",
        ));
    }
    let restart = if truthy(field("restart")) {
        js_string(field("restart").unwrap_or(&Value::Null))
    } else {
        "unless-stopped".to_string()
    };
    if !matches!(
        restart.as_str(),
        "no" | "always" | "unless-stopped" | "on-failure"
    ) {
        return Err(ClusterError::new(400, "invalid_restart", "重启策略不合法"));
    }

    let mut exposed = Map::new();
    let mut bindings = Map::new();
    for raw in js_iter(field("ports"))? {
        let raw_s = js_string(&raw);
        let Some((ip, host, container, proto)) = parse_port(js_trim(&raw_s))
            .filter(|(_, h, c, _)| (1..=65535).contains(h) && (1..=65535).contains(c))
        else {
            return Err(ClusterError::new(
                400,
                "invalid_port",
                format!("端口映射不合法：{raw_s}（格式 主机端口:容器端口[/tcp|udp]）"),
            ));
        };
        let key = format!("{container}/{proto}");
        exposed.insert(key.clone(), json!({}));
        let entry = bindings.entry(key).or_insert_with(|| json!([]));
        if let Value::Array(a) = entry {
            a.push(json!({ "HostIp": ip, "HostPort": host.to_string() }));
        }
    }

    let mut env = Vec::new();
    for raw in js_iter(field("env"))? {
        let line = js_string(&raw);
        // `line.indexOf('=')` in UTF-16 units; `eq < 1` = missing or leading.
        let ok = line
            .find('=')
            .filter(|eq| *eq >= 1)
            .is_some_and(|eq| valid_env_key(&line[..eq]));
        if !ok {
            return Err(ClusterError::new(
                400,
                "invalid_env",
                format!("环境变量不合法：{line}（格式 KEY=value）"),
            ));
        }
        env.push(Value::String(line));
    }

    let cmd: Vec<Value> = match field("cmd") {
        Some(Value::Array(a)) => a
            .iter()
            .map(js_string)
            .filter(|s| !s.is_empty())
            .map(Value::String)
            .collect(),
        _ => Vec::new(),
    };

    let image = normalize_image_ref(&image);
    let mut body = Map::new();
    body.insert("Image".into(), json!(image));
    if !env.is_empty() {
        body.insert("Env".into(), Value::Array(env));
    }
    if !cmd.is_empty() {
        body.insert("Cmd".into(), Value::Array(cmd));
    }
    body.insert("ExposedPorts".into(), Value::Object(exposed));
    body.insert("Labels".into(), json!({ "vm2api.cluster": "1" }));
    body.insert(
        "HostConfig".into(),
        json!({ "PortBindings": Value::Object(bindings), "RestartPolicy": { "Name": restart } }),
    );
    Ok(CreateSpec {
        name: (!name.is_empty()).then_some(name),
        image,
        body: Value::Object(body),
    })
}

/// `containerPath(id)` (400 `invalid_container` before any request).
fn container_path(id: &str) -> ClusterResult<String> {
    if !valid_container_ref(id) {
        return Err(ClusterError::new(
            400,
            "invalid_container",
            "容器 ID 不合法",
        ));
    }
    Ok(format!("/containers/{}", encode_uri_component(id)))
}

/// `JSON.parse(res.body)` of an answer Node trusts to be JSON (a parse failure is V8's
/// `SyntaxError`, answered 500 `cluster_error`).
fn parse_body(res: &RawResponse) -> ClusterResult<JsValue> {
    res.json()
        .ok_or_else(|| type_error("Docker API 返回的不是 JSON".into()))
}

/// `createAndStartContainer(connect, input)` → `{ id, name, image }`: create (`?name=` only
/// when named), a 404 (image absent) pulls once and creates again, then `start`.
pub async fn create_and_start_container(
    docker: &NodeEngine,
    input: &Value,
) -> ClusterResult<Value> {
    let spec = build_create_spec(input)?;
    let path = match &spec.name {
        Some(n) => format!("/containers/create?name={}", encode_uri_component(n)),
        None => "/containers/create".to_string(),
    };
    let body = crate::js::to_js(&spec.body);
    let mut res = docker
        .request("POST", &path, Some(&body), REQUEST_TIMEOUT)
        .await
        .map_err(engine_err)?;
    if res.status == 404 {
        pull_image(docker, &spec.image, &mut |_| {}).await?;
        res = docker
            .request("POST", &path, Some(&body), REQUEST_TIMEOUT)
            .await
            .map_err(engine_err)?;
    }
    if res.status != 201 {
        return Err(ClusterError::new(
            if res.status == 409 { 409 } else { 502 },
            "docker_create_failed",
            docker_message(&res),
        ));
    }
    let doc = parse_body(&res)?;
    // `containerPath(id)` = `String(id || '')`: a missing ID is refused before any request.
    let id = doc
        .get("Id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    container_action(docker, &id, "start").await?;
    Ok(json!({ "id": id, "name": spec.name, "image": spec.image }))
}

/// `containerAction(connect, id, action)` (`start` / `stop` / `restart`; 304 = already so).
pub async fn container_action<C: DockerConnector>(
    docker: &Engine<C>,
    id: &str,
    action: &str,
) -> ClusterResult<()> {
    docker
        .container_action(id, action, None)
        .await
        .map_err(engine_err)
}

/// `removeContainer(connect, id)`: `DELETE ?force=1&v=1` (the container's anonymous volumes go
/// with it, as in Node).
pub async fn remove_container<C: DockerConnector>(
    docker: &Engine<C>,
    id: &str,
) -> ClusterResult<()> {
    docker
        .remove_container(id, true, true)
        .await
        .map_err(engine_err)
}

/// `demuxDockerLog(buf)`: `[stream,0,0,0,size BE]` frames; a malformed or cut frame ends it.
pub fn demux_docker_log(buf: &[u8]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 8 <= buf.len() {
        let kind = buf[off];
        let size =
            u32::from_be_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]) as usize;
        if kind > 2 || buf[off + 1] != 0 || buf[off + 2] != 0 || buf[off + 3] != 0 {
            break;
        }
        if off + 8 + size > buf.len() {
            break;
        }
        let text = String::from_utf8_lossy(&buf[off + 8..off + 8 + size]).into_owned();
        out.push(json!({ "stream": if kind == 2 { "stderr" } else { "stdout" }, "text": text }));
        off += 8 + size;
    }
    out
}

/// `containerLogs(connect, id, { tail, tty })` → `{ tty, lines }`. `tty: None` asks the
/// container's inspect document (`Config.Tty`).
pub async fn container_logs<C: DockerConnector>(
    docker: &Engine<C>,
    id: &str,
    tail: i64,
    tty: Option<bool>,
) -> ClusterResult<Value> {
    // `Math.min(5000, Math.max(1, Number.parseInt(tail, 10) || 200))`: 0 is falsy → 200.
    let n = if tail == 0 { 200 } else { tail.clamp(1, 5000) };
    let path = container_path(id)?;
    let is_tty = match tty {
        Some(t) => t,
        None => {
            let res = docker
                .request("GET", &format!("{path}/json"), None, REQUEST_TIMEOUT)
                .await
                .map_err(engine_err)?;
            if res.status != 200 {
                return Err(ClusterError::new(
                    match res.status {
                        404 => 404,
                        409 => 409,
                        _ => 502,
                    },
                    "docker_api_error",
                    docker_message(&res),
                ));
            }
            if res.body.is_empty() {
                false
            } else {
                parse_body(&res)?
                    .get("Config")
                    .and_then(|c| c.get("Tty"))
                    .is_some_and(JsValue::truthy)
            }
        }
    };
    let res = docker
        .request(
            "GET",
            &format!("{path}/logs?stdout=1&stderr=1&timestamps=1&tail={n}"),
            None,
            REQUEST_TIMEOUT,
        )
        .await
        .map_err(engine_err)?;
    if res.status != 200 {
        return Err(ClusterError::new(
            502,
            "docker_api_error",
            docker_message(&res),
        ));
    }
    let lines = if is_tty {
        vec![json!({ "stream": "stdout", "text": String::from_utf8_lossy(&res.body) })]
    } else {
        demux_docker_log(&res.body)
    };
    Ok(json!({ "tty": is_tty, "lines": lines }))
}

/// `dockerJson(connect, { path, timeoutMs })` with Node's error mapping (`null` for an empty
/// body).
pub async fn docker_json<C: DockerConnector>(
    docker: &Engine<C>,
    path: &str,
    timeout: Duration,
) -> ClusterResult<Option<JsValue>> {
    let res = docker
        .request("GET", path, None, timeout)
        .await
        .map_err(engine_err)?;
    if res.status != 200 {
        return Err(ClusterError::new(
            match res.status {
                404 => 404,
                409 => 409,
                _ => 502,
            },
            "docker_api_error",
            docker_message(&res),
        ));
    }
    if res.body.is_empty() {
        return Ok(None);
    }
    parse_body(&res).map(Some)
}

fn js(v: Option<&JsValue>) -> Value {
    v.map(vm2_slot::json_bridge::to_serde)
        .unwrap_or(Value::Null)
}

/// `dockerInfo(connect)`: `/version` + `/info` (together) reduced to the panel fields.
pub async fn docker_info<C: DockerConnector>(docker: &Engine<C>) -> ClusterResult<Value> {
    let (v, info) = tokio::join!(
        docker_json(docker, "/version", Duration::from_secs(10)),
        docker_json(docker, "/info", Duration::from_secs(15)),
    );
    let (v, info) = (v?, info?);
    let or_null = |o: &Option<JsValue>, k: &str| {
        o.as_ref()
            .and_then(|o| o.get(k))
            .filter(|x| x.truthy())
            .map_or(Value::Null, |x| js(Some(x)))
    };
    let nullish = |o: &Option<JsValue>, k: &str| {
        o.as_ref()
            .and_then(|o| o.get(k))
            .filter(|x| !x.is_null())
            .map_or(Value::Null, |x| js(Some(x)))
    };
    Ok(json!({
        "version": or_null(&v, "Version"),
        "api_version": or_null(&v, "ApiVersion"),
        "os": or_null(&info, "OperatingSystem"),
        "arch": or_null(&info, "Architecture"),
        "cpus": nullish(&info, "NCPU"),
        "mem_bytes": nullish(&info, "MemTotal"),
        "root_dir": nullish(&info, "DockerRootDir"),
        "containers": nullish(&info, "Containers"),
        "running": nullish(&info, "ContainersRunning"),
        "images": nullish(&info, "Images"),
    }))
}
