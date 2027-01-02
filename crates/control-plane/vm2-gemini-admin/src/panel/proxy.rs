use super::GeminiPanel;
use super::envs::ToEnvOpts;
use crate::answer::{fail_code, obj, ok};
use crate::collab::ProxyPoolView;
use crate::envview::{ProxyForOpts, environment_view, proxy_for, proxy_record_for};
use crate::error::PanelError;
use crate::host_api::HostApi;
use crate::jsv::{to_js_string, trim, truthy};
use crate::request::PanelRequest;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;
use vm2_slot::exit::{GeminiBinding, ProxySeats};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::proxy_risk::ipv4_slash24;

pub fn normalize_explicit_ip(raw: Option<&Value>) -> Option<String> {
    let t = trim(raw?.as_str()?);
    if t.is_empty() || crate::jsv::len16(t) > 64 {
        return None;
    }
    let unwrapped = if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
        &t[1..t.len() - 1]
    } else {
        t
    };
    unwrapped
        .parse::<IpAddr>()
        .ok()
        .map(|_| unwrapped.to_owned())
}

pub fn normalize_explicit_geo(raw: Option<&Value>) -> Value {
    match raw {
        Some(v @ Value::Object(_)) => v.clone(),
        _ => Value::Null,
    }
}

pub(super) use crate::envview::proxy_geo_of;

pub fn proxy_slash24(proxy: &Value) -> Option<String> {
    proxy["geo"]["ip"]
        .as_str()
        .and_then(ipv4_slash24)
        .or_else(|| binding_subnet(proxy["geo_ip"].as_str(), proxy["host"].as_str()))
}

fn binding_subnet(geo: Option<&str>, host: Option<&str>) -> Option<String> {
    geo.and_then(ipv4_slash24)
        .or_else(|| host.and_then(ipv4_slash24))
}

fn subnet_lookup(pool: &dyn ProxyPoolView) -> impl FnMut(&str) -> Option<String> + '_ {
    let mut by_id: HashMap<String, String> = HashMap::new();
    for p in pool.proxies(None) {
        if let Some(pid) = p.get("id").and_then(Value::as_str)
            && let Some(s24) = proxy_slash24(&p)
        {
            by_id.insert(pid.to_owned(), s24);
        }
    }
    move |pid| {
        if let Some(s) = by_id.get(pid) {
            return Some(s.clone());
        }
        let s = pool.with_auth(pid).as_ref().and_then(proxy_slash24)?;
        by_id.insert(pid.to_owned(), s.clone());
        Some(s)
    }
}

pub fn active_slash24_holders(
    environments: &[Value],
    pool: &dyn ProxyPoolView,
    target_proxy_id: &str,
    exclude_env_id: Option<&str>,
) -> Vec<String> {
    let mut resolve = subnet_lookup(pool);
    let Some(target_s24) = resolve(target_proxy_id) else {
        return Vec::new();
    };
    environments
        .iter()
        .filter_map(|e| {
            if e.get("auth_state").and_then(Value::as_str).map(trim) == Some("disabled") {
                return None;
            }
            let eid = e.get("id").map(to_js_string)?;
            if exclude_env_id.is_some_and(|ex| ex == eid) {
                return None;
            }
            let pid = e.get("proxy_id").and_then(Value::as_str).map(trim)?;
            if pid.is_empty() {
                return None;
            }
            let s24 = resolve(pid)?;
            (s24 == target_s24).then_some(eid)
        })
        .collect()
}

pub fn active_proxy_seat_holders(environments: &[Value], proxy_id: &str) -> Vec<String> {
    environments
        .iter()
        .filter(|e| {
            e.get("auth_state").and_then(Value::as_str).map(trim) != Some("disabled")
                && e.get("proxy_id").and_then(Value::as_str).map(trim) == Some(proxy_id)
        })
        .map(|e| {
            e.get("id")
                .map(to_js_string)
                .unwrap_or_else(|| "undefined".into())
        })
        .collect()
}

type SeatCounts = HashMap<String, usize>;

fn seat_counts(envs: &[Value]) -> SeatCounts {
    let mut counts = HashMap::new();
    for env in envs {
        if env["auth_state"].as_str().map(trim) != Some("disabled")
            && let Some(pid) = env["proxy_id"]
                .as_str()
                .map(trim)
                .filter(|id| !id.is_empty())
        {
            *counts.entry(pid.to_owned()).or_default() += 1;
        }
    }
    counts
}

fn add_pending(counts: &mut SeatCounts, pending: &[Arc<PendingSeat>]) {
    for hold in pending {
        *counts.entry(hold.proxy_id.clone()).or_default() += 1;
    }
}

const LIST_WAIT: Duration = Duration::from_millis(50);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(1);
const REFRESH_AFTER: Duration = Duration::from_secs(2);
const MAX_AGE: Duration = Duration::from_secs(15);

pub(super) struct ProxyInventory {
    host: Arc<dyn HostApi>,
    state: parking_lot::Mutex<InventoryState>,
}

#[derive(Default)]
struct InventoryState {
    next: u64,
    published: u64,
    snapshot: Option<(Instant, Arc<SeatCounts>)>,
    retry_after: Option<Instant>,
    inflight: Option<(Instant, watch::Receiver<()>)>,
}

struct ListRead {
    seq: u64,
    started: Instant,
    done: watch::Sender<()>,
}

impl InventoryState {
    fn current(&self) -> Option<Arc<SeatCounts>> {
        let (started, counts) = self.snapshot.as_ref()?;
        (started.elapsed() < MAX_AGE).then(|| counts.clone())
    }

    fn active(&self) -> Option<(Instant, watch::Receiver<()>)> {
        self.inflight
            .as_ref()
            .filter(|(_, rx)| rx.has_changed().is_ok())
            .cloned()
    }

    fn begin(&mut self) -> ListRead {
        self.next += 1;
        let (done, rx) = watch::channel(());
        let started = Instant::now();
        if self.active().is_none() {
            self.inflight = Some((started, rx));
        }
        ListRead {
            seq: self.next,
            started,
            done,
        }
    }

    fn invalidate(&mut self) {
        self.published = self.next;
        self.snapshot = None;
        self.retry_after = None;
    }
}

impl ProxyInventory {
    pub(super) fn new(host: Arc<dyn HostApi>) -> Self {
        Self {
            host,
            state: Default::default(),
        }
    }

    fn publish(&self, read: ListRead, view: &Value) {
        if let Some(rows) = view["environments"].as_array()
            && rows.iter().all(Value::is_object)
            && read.started.elapsed() < MAX_AGE
        {
            let counts = Arc::new(seat_counts(rows));
            let mut state = self.state.lock();
            if read.seq > state.published {
                state.published = read.seq;
                state.snapshot = Some((read.started, counts));
                state.retry_after = None;
            }
        }
    }

    async fn observe(
        &self,
        op: &str,
        full_list: bool,
        request: impl Future<Output = Result<Value, PanelError>>,
    ) -> Result<Value, PanelError> {
        let read = full_list.then(|| self.state.lock().begin());
        let response = request.await?;
        if let Some(read) = read {
            self.publish(read, &response);
        } else if matches!(
            op,
            "create" | "proxy-bind" | "authorize-rt" | "enable" | "disable" | "delete"
        ) {
            self.state.lock().invalidate();
        }
        Ok(response)
    }

    async fn counts(self: &Arc<Self>) -> Option<Arc<SeatCounts>> {
        let deadline = Instant::now() + LIST_WAIT;
        let expiring = {
            let state = self.state.lock();
            state.active().filter(|(started, _)| {
                state.retry_after == Some(*started + REFRESH_TIMEOUT)
                    && started.elapsed() >= REFRESH_TIMEOUT
                    && state.current().is_none()
            })
        };
        if let Some((_, mut done)) = expiring {
            let _ = tokio::time::timeout_at(deadline, done.changed()).await;
        }
        let (started, mut done) = {
            let mut state = self.state.lock();
            if state
                .snapshot
                .as_ref()
                .is_some_and(|(at, _)| at.elapsed() < REFRESH_AFTER)
            {
                return state.current();
            }
            let done = if let Some(done) = state.active() {
                done
            } else {
                if state.retry_after.is_some_and(|at| Instant::now() < at) {
                    return state.current();
                }
                let read = state.begin();
                let done = (read.started, read.done.subscribe());
                let expires = read.started + REFRESH_TIMEOUT;
                state.retry_after = Some(expires);
                let inventory = self.clone();
                tokio::spawn(async move {
                    let request = inventory.host.call("list", crate::jsv::empty());
                    if let Ok(Ok(view)) = tokio::time::timeout_at(expires, request).await {
                        inventory.publish(read, &view);
                    }
                });
                done
            };
            if let Some(counts) = state.current() {
                return Some(counts);
            }
            done
        };
        let wait_until = deadline.min(started + LIST_WAIT);
        if Instant::now() < wait_until {
            let _ = tokio::time::timeout_at(wait_until, done.changed()).await;
        }
        self.state.lock().current()
    }
}

#[async_trait::async_trait]
impl HostApi for ProxyInventory {
    async fn call(&self, op: &str, payload: Value) -> Result<Value, PanelError> {
        let full_list = op == "list" && payload.as_object().is_some_and(Map::is_empty);
        self.observe(op, full_list, self.host.call(op, payload))
            .await
    }

    async fn call_with_timeout(
        &self,
        op: &str,
        payload: Value,
        timeout_ms: Option<f64>,
    ) -> Result<Value, PanelError> {
        let full_list = op == "list" && payload.as_object().is_some_and(Map::is_empty);
        self.observe(
            op,
            full_list,
            self.host.call_with_timeout(op, payload, timeout_ms),
        )
        .await
    }
}

fn tenant_owned(row: &JsObject) -> bool {
    row.get("owner_user_id")
        .and_then(JsValue::as_str)
        .is_some_and(|id| !trim(id).is_empty())
}

fn inventory_subnet(row: &JsObject) -> Option<String> {
    let geo = row
        .get("geo_ip")
        .and_then(JsValue::as_str)
        .filter(|_| !tenant_owned(row));
    binding_subnet(geo, row.get("host").and_then(JsValue::as_str))
}

#[async_trait::async_trait]
impl vm2_panel::p7::GeminiInventory for GeminiPanel {
    async fn env_ids(&self) -> Option<Vec<String>> {
        let listed = self
            .deps
            .host
            .call("list", crate::jsv::empty())
            .await
            .ok()?;
        Some(
            listed["environments"]
                .as_array()?
                .iter()
                .filter_map(|e| e["id"].as_str().map(str::to_owned))
                .collect(),
        )
    }

    async fn proxy_usage(
        &self,
        rows: &[JsObject],
        page: &[Value],
        limit: usize,
    ) -> Option<HashMap<String, GeminiBinding>> {
        let mut counts = self.proxy_inventory.counts().await?;
        let pending = self.pending_seats.lock().clone();
        if !pending.is_empty() {
            add_pending(Arc::make_mut(&mut counts), &pending);
        }
        let mut held = HashSet::new();
        if limit == 1 {
            held.extend(pending.iter().filter_map(|p| p.subnet.clone()));
            for row in rows {
                if row
                    .get("id")
                    .and_then(JsValue::as_str)
                    .is_some_and(|id| counts.contains_key(id))
                    && let Some(net) = inventory_subnet(row)
                {
                    held.insert(net);
                }
            }
        }
        let visible = (page.len() < rows.len()).then(|| {
            page.iter()
                .filter_map(|p| p["id"].as_str())
                .collect::<HashSet<_>>()
        });
        let mut bindings = HashMap::with_capacity(page.len());
        for row in rows {
            let Some(id) = row.get("id").and_then(JsValue::as_str) else {
                continue;
            };
            if visible.as_ref().is_some_and(|ids| !ids.contains(id)) {
                continue;
            }
            let address_supported = super::valid_id(id)
                && vm2_slot::socks::socks_proxy_url(Some(&JsValue::Object(row.clone())), "socks5")
                    .is_ok_and(|raw| crate::envview::binding_url(raw, tenant_owned(row)).is_ok());
            bindings.insert(
                id.to_owned(),
                GeminiBinding {
                    used: counts.get(id).copied().unwrap_or(0),
                    address_supported,
                    subnet_conflict: !held.is_empty()
                        && inventory_subnet(row).is_some_and(|net| held.contains(&net)),
                },
            );
        }
        Some(bindings)
    }
}

impl GeminiPanel {
    pub async fn release_proxy_seat_for_env(&self, id: &str) -> Result<Value, PanelError> {
        let res = self
            .deps
            .host
            .call(
                "disable",
                obj([
                    ("id", Value::from(id)),
                    ("clear_proxy_id", Value::Bool(true)),
                ]),
            )
            .await?;
        self.deps.scheduler.invalidate_catalog_cache();
        Ok(res)
    }

    pub(super) fn check_binding(
        &self,
        proxy_id: &str,
        owner: Option<&str>,
        expected: &str,
    ) -> Result<(), PanelError> {
        let current = proxy_for(
            self.deps.proxy_pool.as_deref(),
            proxy_id,
            ProxyForOpts {
                owner,
                for_binding: true,
                ..Default::default()
            },
        )?;
        if current != expected {
            return Err(PanelError::host("gemini_proxy_unavailable", 409));
        }
        Ok(())
    }

    pub(super) async fn reserve_auto_proxy(
        self: &Arc<Self>,
        owner: Option<&str>,
    ) -> Result<SeatHold, PanelError> {
        self.reserve_seat(None, None, owner).await
    }

    pub(crate) async fn claim_seat(
        self: &Arc<Self>,
        proxy_id: &str,
        env_id: Option<&str>,
    ) -> Result<SeatHold, PanelError> {
        self.reserve_seat(Some(proxy_id), env_id, None).await
    }

    async fn reserve_seat(
        self: &Arc<Self>,
        requested: Option<&str>,
        env_id: Option<&str>,
        owner: Option<&str>,
    ) -> Result<SeatHold, PanelError> {
        let unavailable = || PanelError::host("gemini_proxy_unavailable", 409);
        let pool = self.deps.proxy_pool.as_deref().ok_or_else(unavailable)?;
        let _guard = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.seat_selection.lock(),
        )
        .await
        .map_err(|_| PanelError::host("gemini_host_busy", 503))?;
        // A hold can finish while the host is returning a pre-commit list.
        let pending = self.pending_seats.lock().clone();
        let listed = self.deps.host.call("list", crate::jsv::empty()).await?;
        let envs = listed["environments"]
            .as_array()
            .ok_or_else(PanelError::protocol)?;
        let limit = ProxySeats::new(0, pool.bind_limit_gemini().ok_or_else(unavailable)?).limit;
        let mut counts = seat_counts(envs);
        add_pending(&mut counts, &pending);
        let mut ips = HashSet::new();
        let mut subnets = HashSet::new();
        if requested.is_none() && limit == 1 {
            let mut resolve = subnet_lookup(pool);
            subnets.extend(counts.keys().filter_map(|id| resolve(id)));
            subnets.extend(pending.iter().filter_map(|hold| hold.subnet.clone()));
            for env in envs
                .iter()
                .filter(|e| e["auth_state"].as_str().map(trim) != Some("disabled"))
            {
                let egress = &env["computer_profile"]["egress"];
                if let Some(ip) = normalize_explicit_ip(egress.get("request_ip_address"))
                    .or_else(|| normalize_explicit_ip(egress.get("bound_ip")))
                {
                    ips.insert(super::create::canonical_ip(&ip));
                }
            }
        }
        for hold in &pending {
            ips.extend(hold.ip.lock().clone());
        }
        let proxy_id = if let Some(id) = requested {
            if limit == 1 {
                let subnet = pool
                    .proxy_row(None, id)
                    .or_else(|| pool.with_auth(id))
                    .as_ref()
                    .and_then(proxy_slash24);
                if !active_slash24_holders(envs, pool, id, env_id).is_empty()
                    || (subnet.is_some()
                        && pending
                            .iter()
                            .any(|p| p.proxy_id != id && p.subnet == subnet))
                {
                    return Err(PanelError::host("gemini_proxy_slash24_conflict", 409));
                }
            }
            if let Some(env) = env_id
                && active_proxy_seat_holders(envs, id).iter().any(|h| h == env)
            {
                return Ok(SeatHold::none());
            }
            ProxySeats::new(counts.get(id).copied().unwrap_or(0), limit as f64)
                .check()
                .map_err(|_| PanelError::host("gemini_proxy_seat_taken", 409))?;
            id.to_owned()
        } else {
            super::create::pick_auto_proxy(
                pool,
                owner,
                self.deps
                    .supplier_tags
                    .as_ref()
                    .is_none_or(|s| s.allow_platform_proxy_fallback()),
                &counts,
                &mut ips,
                &subnets,
                limit,
            )
            .ok_or_else(|| PanelError::host("gemini_no_unique_proxy", 409))?
        };
        let row = (limit == 1)
            .then(|| proxy_record_for(pool, &proxy_id, owner).or_else(|| pool.with_auth(&proxy_id)))
            .flatten();
        let claim = Arc::new(PendingSeat {
            proxy_id: proxy_id.clone(),
            ip: parking_lot::Mutex::new(row.as_ref().and_then(super::create::row_ip)),
            subnet: row.as_ref().and_then(proxy_slash24),
        });
        self.pending_seats.lock().push(claim.clone());
        Ok(SeatHold {
            proxy_id,
            claim: Some((self.clone(), claim)),
            exclusive: limit == 1 && requested.is_none(),
            used_ips: ips,
        })
    }

    pub(crate) async fn proxy_geo_and_ip(
        &self,
        proxy_id: &str,
        owner: Option<&str>,
        explicit_ip: Option<&Value>,
    ) -> (Value, Option<String>) {
        let pool = self.deps.proxy_pool.as_deref();
        let proxy = pool.and_then(|p| proxy_record_for(p, proxy_id, owner));
        let raw_auth = pool.and_then(|p| p.with_auth(proxy_id));
        let mut geo = proxy
            .as_ref()
            .and_then(|p| p.get("geo"))
            .filter(|g| matches!(g, Value::Object(_) | Value::Array(_)))
            .cloned()
            .or_else(|| proxy_geo_of(proxy.as_ref()))
            .or_else(|| proxy_geo_of(raw_auth.as_ref()));
        let incomplete = |g: &Option<Value>| match g {
            None => true,
            Some(g) => {
                !g.get("ip").is_some_and(truthy)
                    || (!g.get("timezone").is_some_and(truthy)
                        && !g.get("country").is_some_and(truthy)
                        && !g.get("country_code").is_some_and(truthy))
                    || g.get("error").is_some_and(truthy)
            }
        };
        if incomplete(&geo)
            && let Some(d) = self.deps.geo.as_ref()
            && let Some(detected) = d.detect_geo(proxy_id).await
            && matches!(detected, Value::Object(_) | Value::Array(_))
        {
            geo = Some(detected);
        }
        let usable = geo.filter(|g| !g.get("error").is_some_and(truthy));
        let ip = normalize_explicit_ip(explicit_ip)
            .or_else(|| normalize_explicit_ip(usable.as_ref().and_then(|g| g.get("ip"))));
        (usable.unwrap_or(Value::Null), ip)
    }

    pub(super) async fn proxy_route(
        self: &Arc<Self>,
        req: &PanelRequest,
        id: &str,
    ) -> Result<crate::answer::PanelAnswer, PanelError> {
        let body = req.read_body(4096)?;
        let Some(proxy_id) = body
            .get("proxy_id")
            .and_then(Value::as_str)
            .filter(|p| super::valid_id(p))
        else {
            return Ok(fail_code(400, "gemini_invalid_proxy_id"));
        };
        let proxy_id = proxy_id.to_owned();
        let raw = self
            .deps
            .host
            .call("get", obj([("id", Value::from(id))]))
            .await?;
        let bare = crate::envview::EnvViewInput {
            id: Some(id),
            with_proxy_ready: true,
            ..crate::envview::EnvViewInput::bare(
                self.deps.catalog.as_ref(),
                self.deps.profiles.as_ref(),
                self.now(),
            )
        };
        let environment = environment_view(&raw, &bare)?;
        let owner = self.env_owner_of(id);
        let url = proxy_for(
            self.deps.proxy_pool.as_deref(),
            &proxy_id,
            ProxyForOpts {
                owner: owner.as_deref(),
                for_binding: true,
                ..ProxyForOpts::default()
            },
        )?;
        let egress = self.egress_options_for(&proxy_id, owner.as_deref());
        let seat = self.claim_seat(&proxy_id, Some(id)).await?;
        let identity = self.deps.identity.clone();
        let existing_profile = raw
            .get("computer_profile")
            .filter(|p| truthy(p))
            .cloned()
            .or_else(|| identity.as_ref().and_then(|i| i.read_profile(id)));
        let explicit_ip = body
            .get("egress_ip")
            .filter(|v| !v.is_null())
            .or_else(|| body.get("request_ip_address"));
        let explicit_geo = normalize_explicit_geo(body.get("geo"));
        let mut synced: Option<(Value, Value, Option<String>, bool)> = None;
        let mut backfilled: Option<Value> = None;
        let attempt: Result<Value, PanelError> = async {
            if let Some(profile) = &existing_profile {
                let (geo, ip) = self
                    .proxy_geo_and_ip(&proxy_id, owner.as_deref(), explicit_ip)
                    .await;
                let dir_exists = identity.as_ref().is_some_and(|i| i.computer_dir_exists(id));
                let args = obj([
                    ("computerDir", Value::Bool(dir_exists)),
                    ("existingProfile", profile.clone()),
                    ("requestIp", ip.clone().map_or(Value::Null, Value::from)),
                    ("proxyGeo", geo.clone()),
                    ("explicitGeo", explicit_geo.clone()),
                    ("fallbackSeed", Value::from(id)),
                    ("persist", Value::Bool(false)),
                ]);
                let net = match identity.as_ref() {
                    Some(i) => i.sync_network(id, &args)?,
                    None => Value::Null,
                };
                synced = Some((net, geo, ip, dir_exists));
            } else if identity.as_ref().is_some_and(|i| i.must_build()) {
                let Some(i) = identity.as_ref().filter(|i| i.can_build()) else {
                    return Err(PanelError::host("gemini_computer_unavailable", 503));
                };
                let (geo, ip) = self
                    .proxy_geo_and_ip(&proxy_id, owner.as_deref(), explicit_ip)
                    .await;
                let pref = self.deps.prefs.resolved(id);
                let args = obj([
                    ("boundIp", ip.clone().map_or(Value::Null, Value::from)),
                    ("requestIp", ip.clone().map_or(Value::Null, Value::from)),
                    ("proxyGeo", geo),
                    ("explicitGeo", explicit_geo.clone()),
                    ("fingerprintRev", Value::from(1)),
                    (
                        "telemetryEnabled",
                        pref["effective_telemetry_enabled"].clone(),
                    ),
                    (
                        "telemetryMode",
                        Value::from(match pref["telemetry_enabled"].as_bool() {
                            Some(true) => "enabled",
                            Some(false) => "disabled",
                            None => "inherit",
                        }),
                    ),
                    (
                        "account",
                        raw.get("account")
                            .filter(|a| truthy(a))
                            .cloned()
                            .unwrap_or_else(crate::jsv::empty),
                    ),
                ]);
                backfilled = Some(i.create(id, &args)?);
            }
            let identity_sync = synced
                .as_ref()
                .map(|(n, ..)| n.clone())
                .filter(truthy)
                .or_else(|| backfilled.clone());
            let mut payload = Map::new();
            payload.insert("id".into(), Value::from(id));
            payload.insert("previous_proxy_id".into(), environment["proxy_id"].clone());
            payload.insert("proxy_id".into(), Value::from(proxy_id.as_str()));
            payload.insert("proxy_url".into(), Value::from(url.as_str()));
            if let Some(e) = &egress {
                payload.insert("egress_options".into(), e.clone());
            }
            if let Some(sync) = identity_sync {
                payload.insert(
                    "computer_profile".into(),
                    sync.get("profile").cloned().unwrap_or(Value::Null),
                );
                payload.insert(
                    "system_files".into(),
                    sync.get("systemFiles").cloned().unwrap_or(Value::Null),
                );
            }
            self.check_binding(&proxy_id, owner.as_deref(), &url)?;
            self.deps
                .host
                .call("proxy-bind", Value::Object(payload))
                .await
        }
        .await;
        drop(seat);
        let result = match attempt {
            Ok(r) => r,
            Err(e) => {
                if backfilled.is_some() {
                    self.deps.computers.remove_computer_dir(id);
                }
                return Err(e);
            }
        };
        if let (Some((net, geo, ip, true)), Some(i)) = (&synced, identity.as_ref())
            && truthy(net)
        {
            let args = obj([
                ("computerDir", Value::Bool(true)),
                (
                    "existingProfile",
                    net.get("profile").cloned().unwrap_or(Value::Null),
                ),
                ("requestIp", ip.clone().map_or(Value::Null, Value::from)),
                ("proxyGeo", geo.clone()),
                ("explicitGeo", explicit_geo),
                ("fallbackSeed", Value::from(id)),
                ("persist", Value::Bool(true)),
            ]);
            let _ = i.sync_network(id, &args);
        }
        self.test_runs.invalidate(id);
        self.deps.scheduler.credential_replaced(id).await;
        self.post_proxy_bind_recovery(id, &result, &proxy_id, &url, egress.clone());
        self.deps.scheduler.invalidate_catalog_cache();
        self.deps.scheduler.sync_config_now("gemini_proxy").await;
        let view = self.to_env_view(
            &result,
            ToEnvOpts {
                id: Some(id),
                proxy_id: Some(proxy_id.as_str()),
                owner_user_id: Some(owner),
                ..ToEnvOpts::default()
            },
        )?;
        Ok(ok(view))
    }

    pub(crate) fn post_proxy_bind_recovery(
        self: &Arc<Self>,
        id: &str,
        result: &Value,
        proxy_id: &str,
        proxy_url: &str,
        egress: Option<Value>,
    ) {
        self.deps.scheduler.model_result(
            id,
            "",
            &serde_json::json!({
                "error_code": "gemini_proxy_restored",
                "credential_generation": result["credential_generation"],
            }),
        );
        self.invalidate_inventory_cache(Some(id));

        let needs_discovery = result.get("models_discovered") != Some(&Value::Bool(true))
            && result
                .get("call_models")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
            && result.get("auth_state").and_then(Value::as_str) == Some("authorized")
            && result.get("auth_method").and_then(Value::as_str) != Some("api_key")
            && result.get("oauth_imported") != Some(&Value::Bool(true));
        if !needs_discovery {
            return;
        }
        {
            let mut inflight = self.proxy_discovery_inflight.lock();
            if !inflight.insert(id.to_owned()) {
                return;
            }
        }
        let panel = self.clone();
        let env_id = id.to_owned();
        let pid = proxy_id.to_owned();
        let purl = proxy_url.to_owned();
        tokio::spawn(async move {
            struct DiscoveryGuard {
                panel: Arc<GeminiPanel>,
                env_id: String,
            }
            impl Drop for DiscoveryGuard {
                fn drop(&mut self) {
                    self.panel
                        .proxy_discovery_inflight
                        .lock()
                        .remove(&self.env_id);
                }
            }
            let _guard = DiscoveryGuard {
                panel: panel.clone(),
                env_id: env_id.clone(),
            };
            let mut payload = Map::new();
            payload.insert("id".into(), Value::from(env_id.as_str()));
            payload.insert("proxy_id".into(), Value::from(pid.as_str()));
            payload.insert("proxy_url".into(), Value::from(purl.as_str()));
            if let Some(e) = egress {
                payload.insert("egress_options".into(), e);
            }
            match panel.deps.host.call("models", Value::Object(payload)).await {
                Ok(discovered) => {
                    panel.deps.catalog_sync.sync_discovered_models(&discovered);
                    panel.deps.scheduler.invalidate_catalog_cache();
                    panel.invalidate_inventory_cache(Some(&env_id));
                    panel
                        .deps
                        .scheduler
                        .sync_config_now("gemini_proxy_models_discovered")
                        .await;
                }
                Err(err) => {
                    tracing::warn!(
                        env = %env_id,
                        code = %err.code(),
                        "async model discovery after proxy-bind failed"
                    );
                }
            }
        });
    }
}

impl GeminiPanel {
    pub(super) async fn fingerprint_reset(
        &self,
        req: &PanelRequest,
        id: &str,
    ) -> Result<crate::answer::PanelAnswer, PanelError> {
        let body = match req.read_body(4096) {
            Ok(v @ Value::Object(_)) => v,
            _ => crate::jsv::empty(),
        };
        let Some(identity) = self.deps.identity.clone().filter(|i| i.can_build()) else {
            return Ok(crate::error::host_fail("gemini_computer_unavailable"));
        };
        let current = self
            .deps
            .host
            .call("get", obj([("id", Value::from(id))]))
            .await?;
        let owner = self.env_owner_of(id);
        let proxy_id = current
            .get("proxy_id")
            .map(to_js_string)
            .unwrap_or_default();
        let explicit_ip = body
            .get("egress_ip")
            .filter(|v| !v.is_null())
            .or_else(|| body.get("request_ip_address"));
        let (geo, egress_ip) = self
            .proxy_geo_and_ip(&proxy_id, owner.as_deref(), explicit_ip)
            .await;
        let prev = current
            .get("computer_profile")
            .filter(|p| truthy(p))
            .cloned()
            .or_else(|| identity.read_profile(id));
        let prev_rev = crate::jsv::to_number(prev.as_ref().and_then(|p| p.get("fingerprint_rev")));
        let next_rev = if prev_rev.is_finite() && prev_rev.fract() == 0.0 && prev_rev >= 1.0 {
            prev_rev + 1.0
        } else {
            2.0
        };
        let bound = egress_ip.clone().or_else(|| {
            prev.as_ref()
                .and_then(|p| p.get("egress"))
                .and_then(|e| e.get("bound_ip"))
                .filter(|v| truthy(v))
                .map(to_js_string)
        });
        let pref = self.deps.prefs.resolved(id);
        let account = prev
            .as_ref()
            .and_then(|p| p.get("account"))
            .filter(|a| truthy(a))
            .or_else(|| current.get("account").filter(|a| truthy(a)))
            .cloned()
            .unwrap_or_else(crate::jsv::empty);
        let args = obj([
            ("boundIp", bound.clone().map_or(Value::Null, Value::from)),
            (
                "requestIp",
                egress_ip.or(bound).map_or(Value::Null, Value::from),
            ),
            ("proxyGeo", geo),
            ("explicitGeo", normalize_explicit_geo(body.get("geo"))),
            ("fingerprintRev", crate::jsv::number(next_rev)),
            (
                "telemetryEnabled",
                pref["effective_telemetry_enabled"].clone(),
            ),
            (
                "telemetryMode",
                Value::from(match pref["telemetry_enabled"].as_bool() {
                    Some(true) => "enabled",
                    Some(false) => "disabled",
                    None => "inherit",
                }),
            ),
            ("account", account),
            ("force", Value::Bool(true)),
        ]);
        let created = identity.create(id, &args)?;
        let updated = self
            .deps
            .host
            .call(
                "fingerprint-reset",
                obj([
                    ("id", Value::from(id)),
                    (
                        "computer_profile",
                        created.get("profile").cloned().unwrap_or(Value::Null),
                    ),
                    (
                        "system_files",
                        created.get("systemFiles").cloned().unwrap_or(Value::Null),
                    ),
                    (
                        "telemetry_enabled",
                        pref["effective_telemetry_enabled"].clone(),
                    ),
                ]),
            )
            .await?;
        self.deps.scheduler.invalidate_catalog_cache();
        let view = self.to_env_view(
            &updated,
            ToEnvOpts {
                id: Some(id),
                owner_user_id: Some(owner),
                ..ToEnvOpts::default()
            },
        )?;
        Ok(ok(view))
    }
}

pub(super) struct PendingSeat {
    proxy_id: String,
    ip: parking_lot::Mutex<Option<String>>,
    subnet: Option<String>,
}

#[derive(Default)]
pub struct SeatHold {
    pub(super) proxy_id: String,
    claim: Option<(Arc<GeminiPanel>, Arc<PendingSeat>)>,
    exclusive: bool,
    used_ips: HashSet<String>,
}

impl SeatHold {
    fn none() -> Self {
        Self::default()
    }

    pub(super) fn record_ip(&self, ip: Option<&str>) -> Result<(), PanelError> {
        let (Some((panel, claim)), Some(ip)) = (&self.claim, ip) else {
            return Ok(());
        };
        let ip = super::create::canonical_ip(ip);
        let pending = panel.pending_seats.lock();
        if self.exclusive
            && (self.used_ips.contains(&ip)
                || pending
                    .iter()
                    .any(|p| !Arc::ptr_eq(p, claim) && p.ip.lock().as_ref() == Some(&ip)))
        {
            return Err(PanelError::host("gemini_no_unique_proxy", 409));
        }
        *claim.ip.lock() = Some(ip);
        Ok(())
    }
}

impl Drop for SeatHold {
    fn drop(&mut self) {
        if let Some((panel, claim)) = self.claim.take() {
            panel
                .pending_seats
                .lock()
                .retain(|p| !Arc::ptr_eq(p, &claim));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn active_proxy_seat_holders_excludes_disabled_envs() {
        let envs = vec![
            json!({"id": "env-active", "proxy_id": "px-1", "auth_state": "authorized"}),
            json!({"id": "env-disabled", "proxy_id": "px-1", "auth_state": "disabled"}),
            json!({"id": "env-reauth", "proxy_id": "px-1", "auth_state": "reauth_required"}),
            json!({"id": "env-other", "proxy_id": "px-2", "auth_state": "authorized"}),
        ];
        let holders = active_proxy_seat_holders(&envs, "px-1");
        assert_eq!(holders, vec!["env-active", "env-reauth"]);
    }

    use crate::collab::{CatalogSync, ProxyPoolView, SchedulerView};
    use crate::host_api::HostApi;
    use crate::panel::{GeminiPanelDeps, MaintenanceApi};
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    struct DummyMaint;
    #[async_trait]
    impl MaintenanceApi for DummyMaint {
        async fn call(
            &self,
            _op: crate::gemini_host::maintenance::MaintenanceOp,
            _body: Value,
        ) -> Result<Value, crate::gemini_host::GeminiError> {
            Ok(json!({}))
        }
    }

    struct ProxyBindHost {
        models_discovered: bool,
        models_gate: Arc<Notify>,
        models_called: Arc<AtomicBool>,
    }

    #[async_trait]
    impl HostApi for ProxyBindHost {
        async fn call(&self, op: &str, body: Value) -> Result<Value, PanelError> {
            match op {
                "list" => Ok(json!({"environments":[]})),
                "get" => Ok(json!({
                    "id": body["id"],
                    "proxy_id": "px-old",
                    "auth_state": "authorized",
                    "auth_method": "oauth",
                    "models_discovered": self.models_discovered,
                    "credential_generation": "gen-1"
                })),
                "proxy-bind" => Ok(json!({
                    "id": body["id"],
                    "proxy_id": body["proxy_id"],
                    "auth_state": "authorized",
                    "auth_method": "oauth",
                    "models_discovered": self.models_discovered,
                    "credential_generation": "gen-1"
                })),
                "models" => {
                    self.models_called.store(true, Ordering::SeqCst);
                    self.models_gate.notified().await;
                    Ok(json!({
                        "id": body["id"],
                        "proxy_id": body["proxy_id"],
                        "auth_state": "authorized",
                        "auth_method": "oauth",
                        "models_discovered": true,
                        "models": ["gemini-4-neon"]
                    }))
                }
                _ => Ok(json!({})),
            }
        }
    }

    struct MockProxyPool;
    impl ProxyPoolView for MockProxyPool {
        fn proxies(&self, _owner: Option<&str>) -> Vec<Value> {
            vec![json!({
                "id": "px-new",
                "enabled": true,
                "status": "ok",
                "url": "http://203.0.113.20:8080"
            })]
        }
        fn with_auth(&self, id: &str) -> Option<Value> {
            (id == "px-new").then(|| {
                json!({
                    "id": "px-new",
                    "enabled": true,
                    "status": "ok",
                    "url": "http://203.0.113.20:8080"
                })
            })
        }
    }

    struct RecordingScheduler {
        model_results: Arc<Mutex<Vec<(String, Value)>>>,
        sync_reasons: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl SchedulerView for RecordingScheduler {
        fn model_result(&self, id: &str, _model: &str, result: &Value) {
            self.model_results
                .lock()
                .push((id.to_owned(), result.clone()));
        }
        async fn sync_config_now(&self, reason: &str) {
            self.sync_reasons.lock().push(reason.to_owned());
        }
    }

    struct RecordingCatalogSync {
        synced: Arc<AtomicBool>,
    }
    impl CatalogSync for RecordingCatalogSync {
        fn sync_discovered_models(&self, _env: &Value) {
            self.synced.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn proxy_bind_clears_proxy_fault_and_spawns_async_model_discovery() {
        let gate = Arc::new(Notify::new());
        let models_called = Arc::new(AtomicBool::new(false));
        let model_results = Arc::new(Mutex::new(Vec::new()));
        let sync_reasons = Arc::new(Mutex::new(Vec::new()));
        let catalog_synced = Arc::new(AtomicBool::new(false));

        let mut deps = GeminiPanelDeps::new(
            Arc::new(ProxyBindHost {
                models_discovered: false,
                models_gate: gate.clone(),
                models_called: models_called.clone(),
            }),
            Arc::new(DummyMaint),
        );
        deps.proxy_pool = Some(Arc::new(MockProxyPool));
        deps.scheduler = Arc::new(RecordingScheduler {
            model_results: model_results.clone(),
            sync_reasons: sync_reasons.clone(),
        });
        deps.catalog_sync = Arc::new(RecordingCatalogSync {
            synced: catalog_synced.clone(),
        });
        let panel = Arc::new(GeminiPanel::new(deps));

        let req = PanelRequest::new("PUT", "/api/panel/gemini/environments/env-bind-1/proxy")
            .with_body(r#"{"proxy_id":"px-new"}"#);
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            panel.proxy_route(&req, "env-bind-1"),
        )
        .await
        .expect("proxy_route must not block on async model discovery")
        .expect("proxy_route ok");
        assert_eq!(answer.status, 200);

        assert!(
            model_results.lock().iter().any(|(id, v)| {
                id == "env-bind-1" && v["error_code"] == "gemini_proxy_restored"
            })
        );

        tokio::task::yield_now().await;
        for _ in 0..20 {
            if models_called.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(models_called.load(Ordering::SeqCst));
        gate.notify_waiters();

        for _ in 0..20 {
            if catalog_synced.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(catalog_synced.load(Ordering::SeqCst));
        assert!(
            sync_reasons
                .lock()
                .iter()
                .any(|r| r == "gemini_proxy_models_discovered")
        );
    }

    struct StubPool {
        rows: Vec<Value>,
    }

    impl ProxyPoolView for StubPool {
        fn proxies(&self, _owner: Option<&str>) -> Vec<Value> {
            self.rows.clone()
        }
        fn with_auth(&self, id: &str) -> Option<Value> {
            self.rows
                .iter()
                .find(|r| r.get("id").and_then(Value::as_str) == Some(id))
                .cloned()
        }
    }

    #[test]
    fn auto_skips_unsupported_endpoints_and_only_counts_gemini_seats() {
        let pool = StubPool {
            rows: vec![
                json!({"id":"a","enabled":true,"status":"ok","host":"2001:db8::5","scheme":"socks5"}),
                json!({"id":"b","enabled":true,"status":"ok","host":"relay.example.org","scheme":"socks5","bound_vm_ids":["claude","codex"]}),
            ],
        };
        let pick = |n, limit| {
            super::super::create::pick_auto_proxy(
                &pool,
                None,
                false,
                &HashMap::from([("b".into(), n)]),
                &mut HashSet::new(),
                &HashSet::new(),
                limit,
            )
        };
        assert_eq!(pick(1, 2).as_deref(), Some("b"));
        assert_eq!(pick(2, 2), None);
        assert_eq!(pick(0, 0).as_deref(), Some("b"));
        assert_eq!(pick(1, 0), None);
    }

    #[derive(Default)]
    struct SeatHost {
        unavailable: Mutex<Option<bool>>,
        active: AtomicBool,
        creating: AtomicBool,
        pause_list: AtomicBool,
        slow_list: AtomicBool,
        invalid_list: AtomicBool,
        other_ip: AtomicBool,
    }

    impl ProxyPoolView for SeatHost {
        fn proxies(&self, _: Option<&str>) -> Vec<Value> {
            let state = *self.unavailable.lock();
            if state == Some(true) {
                return vec![];
            }
            vec![
                json!({"id":"px-1", "enabled":state.is_none(), "status":"ok", "scheme":"socks5", "host":"relay.example.org", "port":1080}),
            ]
        }
        fn with_auth(&self, id: &str) -> Option<Value> {
            (id == "px-1").then(|| json!({"url":"socks5://relay.example.org:1080"}))
        }
        fn bind_limit_gemini(&self) -> Option<f64> {
            Some(1.0)
        }
    }

    #[async_trait]
    impl HostApi for SeatHost {
        async fn call(&self, op: &str, body: Value) -> Result<Value, PanelError> {
            match op {
                "list" => {
                    if self.slow_list.swap(false, Ordering::SeqCst) {
                        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
                    }
                    if self.invalid_list.load(Ordering::SeqCst) {
                        return Ok(json!({}));
                    }
                    let snapshot = if self.other_ip.load(Ordering::SeqCst) {
                        json!({"environments":[{"id":"other","proxy_id":"px-other","auth_state":"authorized","computer_profile":{"egress":{"bound_ip":"2001:db8::7"}}}]})
                    } else if self.active.load(Ordering::SeqCst) {
                        json!({"environments":[{"id":"first","proxy_id":"px-1","auth_state":"authorized"}]})
                    } else {
                        json!({"environments":[]})
                    };
                    if self.pause_list.swap(false, Ordering::SeqCst) {
                        tokio::task::yield_now().await;
                    }
                    Ok(snapshot)
                }
                "create" => {
                    assert_eq!(body["proxy_id"], "px-1");
                    assert!(
                        body["proxy_url"]
                            .as_str()
                            .is_some_and(|s| s.starts_with("socks5h://"))
                    );
                    self.creating.store(true, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    Err(PanelError::host("gemini_environment_conflict", 409))
                }
                _ => panic!("unexpected operation {op}"),
            }
        }
    }

    fn seat_panel() -> (Arc<GeminiPanel>, Arc<SeatHost>) {
        let host = Arc::new(SeatHost::default());
        let mut deps = GeminiPanelDeps::new(host.clone(), Arc::new(DummyMaint));
        deps.proxy_pool = Some(host.clone());
        (Arc::new(GeminiPanel::new(deps)), host)
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_usage_tracks_holds_and_rejects_an_invalid_inventory() {
        use vm2_panel::p7::GeminiInventory;
        let (panel, host) = seat_panel();
        let rows = [JsObject::new()
            .with("id", "px-1")
            .with("host", "relay.example")
            .with("port", 1080.0)];
        let page = [json!({"id":"px-1"})];
        assert_eq!(
            panel.proxy_usage(&rows, &page, 1).await.unwrap()["px-1"].used,
            0
        );
        let hold = panel.claim_seat("px-1", None).await.unwrap();
        let usage = panel.proxy_usage(&rows, &page, 1).await.unwrap();
        assert_eq!(usage["px-1"].used, 1);
        assert!(panel.claim_seat("px-1", None).await.is_err());
        drop(hold);
        assert_eq!(
            panel.proxy_usage(&rows, &page, 1).await.unwrap()["px-1"].used,
            0
        );
        host.invalid_list.store(true, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(3)).await;
        assert_eq!(
            panel.proxy_usage(&rows, &page, 1).await.unwrap()["px-1"].used,
            0
        );
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(12)).await;
        assert!(panel.proxy_usage(&rows, &page, 1).await.is_none());
        host.invalid_list.store(false, Ordering::SeqCst);
        host.active.store(true, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(
            panel.proxy_usage(&rows, &page, 1).await.unwrap()["px-1"].used,
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_one_proxy_inventory_only_spends_one_list_budget() {
        let (panel, host) = seat_panel();
        host.slow_list.store(true, Ordering::SeqCst);
        let start = Instant::now();
        for _ in 0..4 {
            assert!(panel.proxy_inventory.counts().await.is_none());
        }
        assert!(
            start.elapsed() <= Duration::from_millis(55),
            "{:?}",
            start.elapsed()
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(panel.proxy_inventory.counts().await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_usage_reuses_background_lists_but_not_results_from_before_a_write() {
        use vm2_panel::p7::GeminiInventory;
        #[derive(Default)]
        struct ChangingHost {
            calls: std::sync::atomic::AtomicUsize,
            active: AtomicBool,
            pause: AtomicBool,
        }
        #[async_trait]
        impl HostApi for ChangingHost {
            async fn call(&self, op: &str, _: Value) -> Result<Value, PanelError> {
                if op == "list" {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    let active = self.active.load(Ordering::SeqCst);
                    if self.pause.swap(false, Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(450)).await;
                    }
                    return Ok(if active {
                        json!({"environments":[{"id":"env","proxy_id":"px-1"}]})
                    } else {
                        json!({"environments":[]})
                    });
                }
                self.active.store(
                    matches!(op, "create" | "enable" | "authorize-rt"),
                    Ordering::SeqCst,
                );
                Ok(json!({}))
            }
        }
        let host = Arc::new(ChangingHost::default());
        let panel = Arc::new(GeminiPanel::new(GeminiPanelDeps::new(
            host.clone(),
            Arc::new(DummyMaint),
        )));
        let rows = [JsObject::new()
            .with("id", "px-1")
            .with("host", "relay.example")
            .with("port", 1080.0)];
        let page = [json!({"id":"px-1"})];
        let read = || panel.proxy_usage(&rows, &page, 1);
        let bg = crate::background::Background {
            panel: panel.clone(),
        };
        bg.startup_warm_once().await.unwrap();
        assert_eq!(read().await.unwrap()["px-1"].used, 0);
        assert_eq!(host.calls.load(Ordering::SeqCst), 1);
        for (op, used) in [
            ("create", 1),
            ("proxy-bind", 0),
            ("enable", 1),
            ("disable", 0),
            ("authorize-rt", 1),
            ("delete", 0),
        ] {
            panel.deps.host.call(op, json!({"id":"env"})).await.unwrap();
            assert_eq!(read().await.unwrap()["px-1"].used, used, "{op}");
        }
        host.pause.store(true, Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(3)).await;
        let before = Instant::now();
        assert_eq!(read().await.unwrap()["px-1"].used, 0);
        assert_eq!(before.elapsed(), Duration::ZERO);
        tokio::task::yield_now().await;
        assert!(!host.pause.load(Ordering::SeqCst));
        panel.deps.host.call("create", json!({})).await.unwrap();
        tokio::time::advance(Duration::from_millis(500)).await;
        tokio::task::yield_now().await;
        assert_eq!(read().await.unwrap()["px-1"].used, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_inventory_reports_host_busy_to_queued_creates_without_spending_a_seat() {
        let (panel, host) = seat_panel();
        host.slow_list.store(true, Ordering::SeqCst);
        let mut first = Box::pin(panel.claim_seat("px-1", None));
        assert!(futures_util::poll!(&mut first).is_pending());
        let start = tokio::time::Instant::now();
        let requests = [
            r#"{"name":"auto","auto_allocate_proxy":true}"#,
            r#"{"name":"manual","proxy_id":"px-1"}"#,
        ]
        .map(|body| PanelRequest::new("POST", "/api/panel/gemini/environments").with_body(body));
        let replies =
            futures_util::future::join_all((0..8).map(|i| panel.handle(&requests[i % 2]))).await;
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(5));
        let statuses: Vec<_> = replies.iter().map(|r| r.as_ref().unwrap().status).collect();
        assert_eq!(statuses, [503; 8]);
        for answer in replies {
            let error = &answer.unwrap().body.unwrap()["error"];
            assert_eq!(error["code"], "gemini_host_busy");
            assert!(error["message"].as_str().unwrap().contains("稍后重试"));
        }
        assert!(!host.creating.load(Ordering::SeqCst));
        let held = first.await.unwrap();
        assert!(
            matches!(panel.claim_seat("px-1", None).await, Err(e) if e.code() == "gemini_proxy_seat_taken")
        );
        drop(held);
        assert!(panel.claim_seat("px-1", None).await.is_ok());
    }

    #[tokio::test]
    async fn duplicate_ip_discovered_after_selection_is_a_conflict_and_releases_the_seat() {
        let (panel, host) = seat_panel();
        host.other_ip.store(true, Ordering::SeqCst);
        let req = PanelRequest::new("POST", "/api/panel/gemini/environments").with_body(
            r#"{"name":"test","auto_allocate_proxy":true,"egress_ip":"2001:0DB8:0:0:0:0:0:7"}"#,
        );
        let answer = panel.handle(&req).await.unwrap();
        assert_eq!(answer.status, 409);
        assert_eq!(
            answer.body.unwrap()["error"]["code"],
            "gemini_no_unique_proxy"
        );
        assert!(!host.creating.load(Ordering::SeqCst));
        assert!(panel.claim_seat("px-1", None).await.is_ok());
    }

    #[tokio::test]
    async fn unreadable_inventory_never_counts_as_an_empty_pool() {
        let (panel, host) = seat_panel();
        host.invalid_list.store(true, Ordering::SeqCst);
        for body in [
            r#"{"name":"test","auto_allocate_proxy":true}"#,
            r#"{"name":"test","proxy_id":"px-1"}"#,
        ] {
            let req = PanelRequest::new("POST", "/api/panel/gemini/environments").with_body(body);
            assert!(
                matches!(panel.create_environment(&req).await, Err(e) if e.code() == crate::error::PROTOCOL_ERROR)
            );
        }
        assert!(!host.creating.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn auto_create_failure_and_cancellation_release_the_last_seat() {
        let (panel, host) = seat_panel();
        let req = PanelRequest::new("POST", "/api/panel/gemini/environments")
            .with_body(r#"{"name":"test","auto_allocate_proxy":true}"#);
        for cancel in [false, true] {
            host.creating.store(false, Ordering::SeqCst);
            let mut create = Box::pin(panel.create_environment(&req));
            assert!(futures_util::poll!(&mut create).is_pending());
            assert!(host.creating.load(Ordering::SeqCst));
            assert!(panel.claim_seat("px-1", None).await.is_err());
            if cancel {
                drop(create);
            } else {
                assert!(create.await.is_err());
            }
            assert!(panel.claim_seat("px-1", None).await.is_ok());
        }
    }

    #[tokio::test]
    async fn delayed_list_cannot_reclaim_a_committed_seat() {
        let (panel, host) = seat_panel();
        let hold = panel.claim_seat("px-1", None).await.unwrap();
        host.pause_list.store(true, Ordering::SeqCst);
        let mut second = Box::pin(panel.claim_seat("px-1", None));
        assert!(futures_util::poll!(&mut second).is_pending());
        host.active.store(true, Ordering::SeqCst);
        drop(hold);
        assert!(matches!(second.await, Err(e) if e.code() == "gemini_proxy_seat_taken"));
    }

    #[tokio::test]
    async fn disabled_or_deleted_during_claim_never_reaches_host_create() {
        for deleted in [false, true] {
            let (panel, host) = seat_panel();
            let req = PanelRequest::new("POST", "/api/panel/gemini/environments")
                .with_body(r#"{"name":"test","proxy_id":"px-1"}"#);
            host.pause_list.store(true, Ordering::SeqCst);
            let mut create = Box::pin(panel.create_environment(&req));
            assert!(futures_util::poll!(&mut create).is_pending());
            *host.unavailable.lock() = Some(deleted);
            assert!(matches!(create.await, Err(e) if e.code() == "gemini_proxy_unavailable"));
            assert!(!host.creating.load(Ordering::SeqCst));
            *host.unavailable.lock() = None;
            assert!(panel.claim_seat("px-1", None).await.is_ok());
        }
    }

    #[test]
    fn auto_proxy_reuses_an_occupied_exit_until_the_configured_limit() {
        let pool = StubPool {
            rows: vec![json!({"id":"px-1", "enabled":true, "status":"ok", "geo_ip":"192.0.2.1"})],
        };
        let pick = |used, limit| {
            super::super::create::pick_auto_proxy(
                &pool,
                None,
                false,
                &HashMap::from([("px-1".into(), used)]),
                &mut HashSet::from(["192.0.2.1".into()]),
                &HashSet::new(),
                limit,
            )
        };
        assert_eq!(pick(0, 1), None);
        assert_eq!(pick(4, 5).as_deref(), Some("px-1"));
        assert_eq!(pick(5, 5), None);
    }

    #[test]
    fn active_slash24_holders_blocks_same_subnet_and_excludes_self_or_disabled() {
        let pool = StubPool {
            rows: vec![
                json!({"id": "px-a1", "host": "167.253.154.10"}),
                json!({"id": "px-a2", "host": "167.253.154.99"}),
                json!({"id": "px-b1", "host": "23.133.104.5", "geo": {"ip": "23.133.104.5"}}),
                json!({"id": "px-dom", "host": "proxy.example.com"}),
            ],
        };
        let envs = vec![
            json!({"id": "env-1", "proxy_id": "px-a1", "auth_state": "authorized"}),
            json!({"id": "env-dis", "proxy_id": "px-a2", "auth_state": "disabled"}),
            json!({"id": "env-2", "proxy_id": "px-b1", "auth_state": "authorized"}),
        ];
        assert_eq!(
            active_slash24_holders(&envs, &pool, "px-a2", None),
            vec!["env-1"]
        );
        assert!(active_slash24_holders(&envs, &pool, "px-a2", Some("env-1")).is_empty());
        assert_eq!(
            active_slash24_holders(&envs, &pool, "px-b1", Some("env-1")),
            vec!["env-2"]
        );
        assert!(active_slash24_holders(&envs, &pool, "px-dom", None).is_empty());
    }
}
