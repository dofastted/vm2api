//! Cluster routes (`/api/panel/cluster/*`, `cluster/cluster-routes.mjs:149-330`) and the slot
//! migration route (`/api/panel/vms/:id/migration`, `panel-routes.mjs:3227-3265`).
//!
//! The routes talk to a [`ClusterApi`]: vm2d implements it over `vm2_cluster::ClusterManager`
//! (`list` → `repo.list` + `view`, `probe`, `add` (StoreRepo `created_by` per request), `remove`,
//! `reconnect`, `start_docker_install` / `install_job`, direct link set / clear,
//! `preflight::preflight_node`, the node's Engine client for the Docker sub-routes) and over
//! `vm2_cluster::migration` (`start_slot_migration` on the slot's serial executor, `job_view`).
//!
//! **Never the session-expiry status.** Every failure is Node's `fail(res, err)` envelope
//! `{ ok:false, error:{ type:'cluster', code, message } }` with the error's own status; an SSH
//! authentication failure is 422 `auth_failed` (vm2-cluster maps it so). A `ClusterFailure` with
//! that status is answered 422 (defence in depth: the console treats it as an expired session).

use super::RequestMeta;
use super::p7util::deps_or_500;
use crate::auth::AuthContext;
use crate::body::read_json_body;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, patch, post, put};
use http::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/cluster/local", get(local)),
        (Method::Get, "/api/panel/cluster/nodes", get(list)),
        (Method::Post, "/api/panel/cluster/nodes", post(add)),
        (Method::Post, "/api/panel/cluster/nodes/probe", post(probe)),
        (Method::Get, "/api/panel/cluster/nodes/:id", get(node_get)),
        (
            Method::Patch,
            "/api/panel/cluster/nodes/:id",
            patch(node_update),
        ),
        (
            Method::Delete,
            "/api/panel/cluster/nodes/:id",
            delete(node_remove),
        ),
        (
            Method::Post,
            "/api/panel/cluster/nodes/:id/probe",
            post(node_probe),
        ),
        (
            Method::Post,
            "/api/panel/cluster/nodes/:id/reconnect",
            post(node_reconnect),
        ),
        (
            Method::Put,
            "/api/panel/cluster/nodes/:id/direct-link",
            put(direct_set),
        ),
        (
            Method::Delete,
            "/api/panel/cluster/nodes/:id/direct-link",
            delete(direct_clear),
        ),
        (
            Method::Get,
            "/api/panel/cluster/nodes/:id/docker/info",
            get(docker_info),
        ),
        (
            Method::Post,
            "/api/panel/cluster/nodes/:id/preflight",
            post(preflight),
        ),
        (
            Method::Post,
            "/api/panel/cluster/nodes/:id/slot-image",
            post(slot_image_start),
        ),
        (
            Method::Get,
            "/api/panel/cluster/nodes/:id/slot-image",
            get(slot_image_job),
        ),
        (
            Method::Post,
            "/api/panel/cluster/nodes/:id/docker/install",
            post(docker_install_start),
        ),
        (
            Method::Get,
            "/api/panel/cluster/nodes/:id/docker/install",
            get(docker_install_job),
        ),
        (
            Method::Get,
            "/api/panel/cluster/nodes/:id/docker/containers",
            get(containers_list),
        ),
        (
            Method::Post,
            "/api/panel/cluster/nodes/:id/docker/containers",
            post(containers_create),
        ),
        (
            Method::Delete,
            "/api/panel/cluster/nodes/:id/docker/containers/:containerId",
            delete(container_remove),
        ),
        (
            Method::Get,
            "/api/panel/cluster/nodes/:id/docker/containers/:containerId/logs",
            get(container_logs),
        ),
        (
            Method::Post,
            "/api/panel/cluster/nodes/:id/docker/containers/:containerId/start",
            post(container_action),
        ),
        (
            Method::Post,
            "/api/panel/cluster/nodes/:id/docker/containers/:containerId/stop",
            post(container_action),
        ),
        (
            Method::Post,
            "/api/panel/cluster/nodes/:id/docker/containers/:containerId/restart",
            post(container_action),
        ),
        (
            Method::Get,
            "/api/panel/vms/:id/migration",
            get(migration_get),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/migration",
            post(migration_start),
        ),
    ]
}

// ----------------------------------------------------------------------------- port

/// Node's `ClusterError(status, code, message)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterFailure {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl ClusterFailure {
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

pub type ClusterResult<T> = Result<T, ClusterFailure>;

/// Who added a node (`creatorFromRequest`), stored in `cluster_nodes.created_by_*`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Creator {
    pub source: String,
    pub user_id: Option<String>,
    pub username: Option<String>,
}

/// What the cluster routes need from vm2-cluster (implemented in vm2d over `ClusterManager`).
#[async_trait]
pub trait ClusterApi: Send + Sync {
    /// `manager.listAsync({ includeCreatedBy })`: node views in `created_at, id` order.
    async fn list(&self, include_created_by: bool) -> ClusterResult<Vec<Value>>;
    /// `manager.localStatus({ refresh })`.
    async fn local_status(&self, refresh: bool) -> ClusterResult<Value>;
    /// `manager.add(body, createdBy)`: the view with `created_by`.
    async fn add(&self, body: &Value, creator: Option<Creator>) -> ClusterResult<Value>;
    /// `manager.probe(body)`.
    async fn probe(&self, body: &Value) -> ClusterResult<Value>;
    /// `manager.get(id)` (404 `node_not_found`).
    async fn get(&self, id: &str) -> ClusterResult<Value>;
    /// `manager.update(id, body)`.
    async fn update(&self, id: &str, body: &Value) -> ClusterResult<Value>;
    /// `manager.probeUpdate(id, body)`.
    async fn probe_update(&self, id: &str, body: &Value) -> ClusterResult<Value>;
    /// `manager.remove(id)`.
    async fn remove(&self, id: &str) -> ClusterResult<()>;
    /// `manager.reconnect(id)` → the node view.
    async fn reconnect(&self, id: &str) -> ClusterResult<Value>;
    /// `manager.setDirectLink(id, body)` → the node view.
    async fn set_direct_link(&self, id: &str, body: &Value) -> ClusterResult<Value>;
    /// `manager.clearDirectLink(id)` → the node view.
    async fn clear_direct_link(&self, id: &str) -> ClusterResult<Value>;
    /// `dockerInfo(manager.docker(id))`.
    async fn docker_info(&self, id: &str) -> ClusterResult<Value>;
    /// `preflightNode(id, { kernel, runtime })`.
    async fn preflight(&self, id: &str, kernel: &str, runtime: &str) -> ClusterResult<Value>;
    /// `startSlotImageBuild(id, kernel, { runtime })` (after `manager.get(id)`).
    async fn start_slot_image(&self, id: &str, kernel: &str, runtime: &str)
    -> ClusterResult<Value>;
    /// `slotImageJob(id, kernel, runtime_type)` (after `manager.get(id)`).
    async fn slot_image_job(
        &self,
        id: &str,
        kernel: &str,
        runtime: Option<&str>,
    ) -> ClusterResult<Value>;
    /// `manager.startDockerInstall(id)`.
    async fn start_docker_install(&self, id: &str) -> ClusterResult<Value>;
    /// `listContainers(manager.docker(id))`.
    async fn list_containers(&self, id: &str) -> ClusterResult<Vec<Value>>;
    /// `createAndStartContainer(manager.docker(id), body)`.
    async fn create_container(&self, id: &str, body: &Value) -> ClusterResult<Value>;
    /// `removeContainer(manager.docker(id), cid)`.
    async fn remove_container(&self, id: &str, cid: &str) -> ClusterResult<()>;
    /// `containerLogs(manager.docker(id), cid, { tail, tty })` → `{ ..., tty }`.
    async fn container_logs(
        &self,
        id: &str,
        cid: &str,
        tail: i64,
        tty: Option<bool>,
    ) -> ClusterResult<Value>;
    /// `containerAction(manager.docker(id), cid, action)`.
    async fn container_action(&self, id: &str, cid: &str, action: &str) -> ClusterResult<()>;
    /// `getVm(projectRoot, id)` exists.
    async fn slot_exists(&self, vm_id: &str) -> bool;
    /// `slotMigrationJob(projectRoot, id)` (`null` = no journal).
    async fn migration_job(&self, vm_id: &str) -> ClusterResult<Value>;
    /// `startSlotMigration(...)` → the initial job (202).
    async fn start_migration(
        &self,
        vm_id: &str,
        body: &Value,
        bind_subscription: bool,
    ) -> ClusterResult<Value>;
}

// ----------------------------------------------------------------------------- read cache

const READ_CACHE_FRESH_MS: i64 = 3_000;
const READ_CACHE_STALE_MS: i64 = 6_000;
const TTY_CACHE_TTL_MS: i64 = 10 * 60_000;
const TTY_CACHE_MAX_ENTRIES: usize = 512;

/// `cachedRead` (cluster-routes.mjs:83-120): 3 s fresh; up to 6 s the stale value is served and
/// refreshed once in the background; `?refresh=1` bypasses. Plus the container TTY cache.
#[derive(Default)]
pub struct ClusterCache {
    reads: parking_lot::Mutex<HashMap<String, (i64, Value)>>,
    epoch: parking_lot::Mutex<u64>,
    tty: parking_lot::Mutex<Vec<(String, bool, i64)>>,
}

impl ClusterCache {
    fn invalidate(&self, prefix: &str) {
        *self.epoch.lock() += 1;
        self.reads.lock().retain(|k, _| !k.starts_with(prefix));
    }

    fn invalidate_node(&self, node: &str) {
        self.invalidate("nodes");
        self.invalidate(&format!("docker:{node}:"));
        let p = format!("{node}\0");
        self.tty.lock().retain(|(k, _, _)| !k.starts_with(&p));
    }

    fn get_tty(&self, node: &str, cid: &str, now: i64) -> Option<bool> {
        let key = format!("{node}\0{cid}");
        let mut t = self.tty.lock();
        let pos = t.iter().position(|(k, _, _)| *k == key)?;
        if t[pos].2 <= now {
            t.remove(pos);
            return None;
        }
        Some(t[pos].1)
    }

    fn set_tty(&self, node: &str, cid: &str, tty: bool, now: i64) {
        let key = format!("{node}\0{cid}");
        let mut t = self.tty.lock();
        if let Some(pos) = t.iter().position(|(k, _, _)| *k == key) {
            t.remove(pos);
        } else if t.len() >= TTY_CACHE_MAX_ENTRIES {
            t.remove(0);
        }
        t.push((key, tty, now + TTY_CACHE_TTL_MS));
    }

    fn drop_tty(&self, node: &str, cid: &str) {
        let key = format!("{node}\0{cid}");
        self.tty.lock().retain(|(k, _, _)| *k != key);
    }
}

/// Serves `key` from the cache (fresh, or stale with one background refresh), else loads it.
async fn cached_read<F, Fut>(
    state: &PanelState,
    cache: &Arc<ClusterCache>,
    key: String,
    bypass: bool,
    loader: F,
) -> ClusterResult<Value>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ClusterResult<Value>> + Send + 'static,
{
    let now = state.now();
    if !bypass {
        let hit = cache.reads.lock().get(&key).cloned();
        if let Some((at, value)) = hit {
            let age = (now - at).max(0);
            if age <= READ_CACHE_FRESH_MS {
                return Ok(value);
            }
            if age <= READ_CACHE_STALE_MS {
                let c = cache.clone();
                let epoch = *c.epoch.lock();
                let st = state.clone();
                let k = key.clone();
                tokio::spawn(async move {
                    if let Ok(v) = loader().await {
                        if *c.epoch.lock() == epoch {
                            c.reads.lock().insert(k, (st.now(), v));
                        }
                    }
                });
                return Ok(value);
            }
        }
    } else {
        *cache.epoch.lock() += 1;
    }
    let epoch = *cache.epoch.lock();
    let value = loader().await?;
    if *cache.epoch.lock() == epoch {
        cache.reads.lock().insert(key, (state.now(), value.clone()));
    }
    Ok(value)
}

// ----------------------------------------------------------------------------- helpers

/// The console reads an authentication status from `/api/panel/*` as an expired session; a
/// cluster failure carrying it (an SSH auth error that bypassed vm2-cluster's own 422 mapping) is
/// answered 422 `auth_failed`-style instead. `response::json` refuses that status anyway.
fn not_session_expiry(status: u16) -> u16 {
    if StatusCode::from_u16(status).is_ok_and(|s| s.as_u16() == 400 + 1) {
        422
    } else {
        status
    }
}

/// `fail(res, err)` (never the session-expiry status, see module docs).
pub(super) fn fail(e: &ClusterFailure) -> Response {
    let status = not_session_expiry(e.status);
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json(
        status,
        &json!({ "ok": false, "error": { "type": "cluster", "code": e.code, "message": e.message } }),
    )
}

struct Ctx {
    api: Arc<dyn ClusterApi>,
    cache: Arc<ClusterCache>,
}

fn ctx(state: &PanelState) -> Result<Ctx, Box<Response>> {
    let deps = deps_or_500(state).ok_or_else(|| Box::new(crate::p7::missing()))?;
    let api = deps
        .cluster
        .clone()
        .ok_or_else(|| Box::new(crate::p7::missing()))?;
    Ok(Ctx {
        api,
        cache: deps.cluster_cache.clone(),
    })
}

/// `readBody(req, MAX_BODY)` failures inside `handle()`: an error with `status` that is not a
/// `ClusterError` → `{ type:'cluster', code:'bad_request', message }` (cluster-routes.mjs:321-327).
pub(super) async fn body(body: Body) -> Result<Value, Box<Response>> {
    read_json_body(body, 64 * 1024).await.map_err(|e| {
        let message = e
            .body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        Box::new(json(
            e.status,
            &json!({ "ok": false, "error": { "type": "cluster", "code": "bad_request", "message": message } }),
        ))
    })
}

fn node_id(meta: &RequestMeta) -> Result<String, Box<Response>> {
    // NODE_RE: `[a-z0-9-]{1,64}`; anything else falls through to the cluster 404.
    let id = meta.path.split('/').nth(5).unwrap_or("").to_owned();
    let valid = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if valid {
        Ok(id)
    } else {
        Err(Box::new(cluster_not_found()))
    }
}

/// The cluster handler's own 404 (`route` returned false).
pub fn cluster_not_found() -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "ok": false, "error": { "type": "cluster", "code": "not_found", "message": "not found" } }),
    )
}

pub(super) fn query(meta: &RequestMeta, name: &str) -> Option<String> {
    url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

fn bypass(meta: &RequestMeta) -> bool {
    query(meta, "refresh").as_deref() == Some("1")
}

/// `kernelOf(value)`: `/^[a-z0-9.-]{1,32}$/` after trim.
fn kernel_of(v: Option<&Value>) -> ClusterResult<String> {
    let s = match v {
        None | Some(Value::Null) => String::new(),
        Some(x) => vm2_store::jscompat_local::to_js_string(x),
    };
    let k = vm2_store::jscompat_local::js_trim(&s).to_owned();
    let ok = (1..=32).contains(&k.len())
        && k.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
    if ok {
        Ok(k)
    } else {
        Err(ClusterFailure::new(
            400,
            "invalid_kernel",
            "缺少或非法的 kernel",
        ))
    }
}

/// `runtimeKind({ runtime_type })`.
fn runtime_of(v: Option<&Value>) -> String {
    let s = v
        .and_then(Value::as_str)
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    match s.as_str() {
        "kvm" => "kvm".into(),
        "host" => "host".into(),
        _ => "docker".into(),
    }
}

/// `clampInt(v, lo, hi, dflt)` (`Number.parseInt(v, 10)`).
pub(super) fn clamp_int(v: Option<&str>, lo: i64, hi: i64, dflt: i64) -> i64 {
    let Some(s) = v else { return dflt };
    let t = s.trim_start();
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let lead: String = digits.chars().take_while(char::is_ascii_digit).collect();
    if lead.is_empty() {
        return dflt;
    }
    let n: i64 = lead.parse().unwrap_or(i64::MAX);
    let n = if neg { -n } else { n };
    n.clamp(lo, hi)
}

/// `creatorFromRequest(req)`.
fn creator(auth: &AuthContext) -> Option<Creator> {
    let id = auth.identity();
    if id.source == "master_key" {
        return Some(Creator {
            source: id.source.to_owned(),
            user_id: None,
            username: None,
        });
    }
    id.user.clone().filter(|u| !u.is_empty()).map(|u| Creator {
        source: id.source.to_owned(),
        user_id: auth.user_id.clone(),
        username: Some(u),
    })
}

macro_rules! try_ctx {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(r) => return *r,
        }
    };
}

macro_rules! try_cluster {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return fail(&e),
        }
    };
}

// ----------------------------------------------------------------------------- routes

/// `GET /api/panel/cluster/nodes[?include_created_by=1][&refresh=1]`.
async fn list(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let include = query(&meta, "include_created_by").as_deref() == Some("1");
    if include && auth.identity().role.as_str() != "admin" {
        return fail(&ClusterFailure::new(
            403,
            "forbidden",
            "只有管理员可以查看 VPS 添加人",
        ));
    }
    let key = if include {
        "nodes:list:creators"
    } else {
        "nodes:list"
    };
    let api = c.api.clone();
    let items = try_cluster!(
        cached_read(&state, &c.cache, key.into(), bypass(&meta), move || {
            let api = api.clone();
            async move { api.list(include).await.map(Value::Array) }
        })
        .await
    );
    json(StatusCode::OK, &ok(json!({ "items": items })))
}

/// `GET /api/panel/cluster/local`.
async fn local(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let v = try_cluster!(c.api.local_status(bypass(&meta)).await);
    json(StatusCode::OK, &ok(v))
}

/// `POST /api/panel/cluster/nodes`.
async fn add(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    b: Body,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let b = try_ctx!(body(b).await);
    let created = try_cluster!(c.api.add(&b, creator(&auth)).await);
    c.cache.invalidate("nodes");
    json(StatusCode::CREATED, &ok(created))
}

/// `POST /api/panel/cluster/nodes/probe`.
async fn probe(State(state): State<PanelState>, b: Body) -> Response {
    let c = try_ctx!(ctx(&state));
    let b = try_ctx!(body(b).await);
    let v = try_cluster!(c.api.probe(&b).await);
    json(StatusCode::OK, &ok(v))
}

async fn node_get(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let v = try_cluster!(c.api.get(&id).await);
    json(StatusCode::OK, &ok(v))
}

async fn node_update(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    b: Body,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let b = try_ctx!(body(b).await);
    let v = try_cluster!(c.api.update(&id, &b).await);
    c.cache.invalidate_node(&id);
    // cluster-manager.mjs:878: an adopted connection edit revokes the node's unused shell tickets.
    if !vm2_cluster::node_edit::is_label_only(&b) {
        state
            .tickets
            .revoke_target(crate::ws::WsKind::ClusterShell, &id);
    }
    json(StatusCode::OK, &ok(v))
}

async fn node_probe(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    b: Body,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let b = try_ctx!(body(b).await);
    let v = try_cluster!(c.api.probe_update(&id, &b).await);
    json(StatusCode::OK, &ok(v))
}

async fn node_remove(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    try_cluster!(c.api.remove(&id).await);
    c.cache.invalidate_node(&id);
    json(StatusCode::OK, &ok(json!({ "id": id })))
}

async fn node_reconnect(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let v = try_cluster!(c.api.reconnect(&id).await);
    c.cache.invalidate_node(&id);
    json(StatusCode::OK, &ok(v))
}

async fn direct_set(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    b: Body,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let b = try_ctx!(body(b).await);
    let v = try_cluster!(c.api.set_direct_link(&id, &b).await);
    c.cache.invalidate("nodes");
    json(StatusCode::OK, &ok(v))
}

async fn direct_clear(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let v = try_cluster!(c.api.clear_direct_link(&id).await);
    c.cache.invalidate("nodes");
    json(StatusCode::OK, &ok(v))
}

async fn docker_info(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let api = c.api.clone();
    let nid = id.clone();
    let v = try_cluster!(
        cached_read(
            &state,
            &c.cache,
            format!("docker:{id}:info"),
            bypass(&meta),
            move || {
                let api = api.clone();
                let nid = nid.clone();
                async move { api.docker_info(&nid).await }
            }
        )
        .await
    );
    json(StatusCode::OK, &ok(v))
}

async fn preflight(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    b: Body,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let b = try_ctx!(body(b).await);
    let kernel = try_cluster!(kernel_of(b.get("kernel")));
    let runtime = runtime_of(b.get("runtime_type"));
    let v = try_cluster!(c.api.preflight(&id, &kernel, &runtime).await);
    json(StatusCode::OK, &ok(v))
}

async fn slot_image_start(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    b: Body,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let b = try_ctx!(body(b).await);
    try_cluster!(c.api.get(&id).await);
    let kernel = try_cluster!(kernel_of(b.get("kernel")));
    let runtime = runtime_of(b.get("runtime_type"));
    let v = try_cluster!(c.api.start_slot_image(&id, &kernel, &runtime).await);
    json(StatusCode::ACCEPTED, &ok(v))
}

async fn slot_image_job(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    try_cluster!(c.api.get(&id).await);
    let kernel = try_cluster!(kernel_of(
        query(&meta, "kernel").map(Value::String).as_ref()
    ));
    let runtime = query(&meta, "runtime_type");
    let v = try_cluster!(c.api.slot_image_job(&id, &kernel, runtime.as_deref()).await);
    json(StatusCode::OK, &ok(v))
}

async fn docker_install_start(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let v = try_cluster!(c.api.start_docker_install(&id).await);
    json(StatusCode::ACCEPTED, &ok(v))
}

/// `GET .../docker/install` → `manager.get(id).install`.
async fn docker_install_job(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let node = try_cluster!(c.api.get(&id).await);
    json(
        StatusCode::OK,
        &ok(node.get("install").cloned().unwrap_or(Value::Null)),
    )
}

async fn containers_list(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let api = c.api.clone();
    let nid = id.clone();
    let items = try_cluster!(
        cached_read(
            &state,
            &c.cache,
            format!("docker:{id}:containers"),
            bypass(&meta),
            move || {
                let api = api.clone();
                let nid = nid.clone();
                async move { api.list_containers(&nid).await.map(Value::Array) }
            }
        )
        .await
    );
    json(StatusCode::OK, &ok(json!({ "items": items })))
}

async fn containers_create(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    b: Body,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let b = try_ctx!(body(b).await);
    let v = try_cluster!(c.api.create_container(&id, &b).await);
    c.cache.invalidate(&format!("docker:{id}:"));
    json(StatusCode::CREATED, &ok(v))
}

/// `decodeURIComponent(cm[1])` → 400 `invalid_container` on a bad escape.
fn container_id(meta: &RequestMeta) -> ClusterResult<String> {
    let raw = meta.path.split('/').nth(8).unwrap_or("");
    crate::jscompat_local::decode_uri_component(raw)
        .ok_or_else(|| ClusterFailure::new(400, "invalid_container", "容器 ID 不合法"))
}

async fn container_remove(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let cid = try_cluster!(container_id(&meta));
    try_cluster!(c.api.remove_container(&id, &cid).await);
    c.cache.drop_tty(&id, &cid);
    c.cache.invalidate(&format!("docker:{id}:"));
    json(StatusCode::OK, &ok(json!({ "id": cid })))
}

async fn container_logs(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let cid = try_cluster!(container_id(&meta));
    let tail = clamp_int(query(&meta, "tail").as_deref(), 1, 5000, 200);
    let cached = if bypass(&meta) {
        None
    } else {
        c.cache.get_tty(&id, &cid, state.now())
    };
    let res = match c.api.container_logs(&id, &cid, tail, cached).await {
        Ok(v) => v,
        Err(e) => {
            if cached.is_some() {
                c.cache.drop_tty(&id, &cid);
            }
            return fail(&e);
        }
    };
    if cached.is_none() {
        let tty = res
            .get("tty")
            .is_some_and(vm2_store::jscompat_local::truthy);
        c.cache.set_tty(&id, &cid, tty, state.now());
    }
    json(StatusCode::OK, &ok(res))
}

async fn container_action(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = try_ctx!(node_id(&meta));
    let cid = try_cluster!(container_id(&meta));
    let action = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    try_cluster!(c.api.container_action(&id, &cid, &action).await);
    c.cache.invalidate(&format!("docker:{id}:"));
    json(StatusCode::OK, &ok(json!({ "id": cid, "action": action })))
}

// ----------------------------------------------------------------------------- migration

/// `isValidVmId(id)`: `/^[A-Za-z0-9_-]+$/` and not reserved.
fn valid_vm_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !matches!(id, "active")
}

fn migration_error(status: u16, code: &str, message: &str) -> Response {
    let status = not_session_expiry(status);
    json(
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        &json!({ "ok": false, "error": { "code": code, "message": message } }),
    )
}

async fn migration_get(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = meta.path.split('/').nth(4).unwrap_or("").to_owned();
    if !valid_vm_id(&id) {
        return migration_error(400, "invalid_vm_id", "非法槽位 ID");
    }
    if !c.api.slot_exists(&id).await {
        return migration_error(404, "vm_not_found", "槽位不存在");
    }
    match c.api.migration_job(&id).await {
        Ok(v) => json(StatusCode::OK, &ok(v)),
        Err(e) => migration_error(e.status, &e.code, &e.message),
    }
}

async fn migration_start(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    b: Body,
) -> Response {
    let c = try_ctx!(ctx(&state));
    let id = meta.path.split('/').nth(4).unwrap_or("").to_owned();
    if !valid_vm_id(&id) {
        return migration_error(400, "invalid_vm_id", "非法槽位 ID");
    }
    if !c.api.slot_exists(&id).await {
        return migration_error(404, "vm_not_found", "槽位不存在");
    }
    let b = match read_json_body(b, 8192).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    // Only a master key or a same-origin admin session may re-take a CRAG seat.
    let identity = auth.identity();
    let bind_subscription = auth.is_master_kind()
        || (!auth.has_api_key_kind()
            && identity.role.as_str() == "admin"
            && identity.user.as_deref().is_some_and(|u| !u.is_empty())
            && meta.same_origin_post(state.config.base_url.as_deref()));
    match c.api.start_migration(&id, &b, bind_subscription).await {
        Ok(job) => json(StatusCode::ACCEPTED, &ok(job)),
        // vm2-cluster already redacts (`migration::redact_secrets`) the messages it produces.
        Err(e) => migration_error(e.status, &e.code, &e.message),
    }
}
