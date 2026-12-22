//! Route ownership manifest (`contracts/routes.json`).
//!
//! By default every route group is owned by Rust and no Node child runs (zero-Node mode): a request
//! Rust does not answer gets a 404. `KIN_CONTROL_PLANE=node`, `KIN_ROUTE_OWNER_<GROUP>=node` or a
//! narrowed dataplane move the whole control plane (including `other`) to the hosted Node child.
//! Inference still follows the configured dataplane platforms.
//! - [`RouteOwnership::observe_forward`] classifies a request that reached the Node fallback as
//!   registered, covered by the static-file catch-all, or unregistered (a path nobody wrote down);
//! - [`OwnerConfig`] reads `KIN_CONTROL_PLANE` / `KIN_ROUTE_OWNER_<GROUP>` and refuses to start when
//!   a group is switched to `rust` while it still has routes that are not ported;
//! - [`RouteOwnership::needs_node`] says whether any route still needs the Node child.
//!
//! The embedded copy under `assets/` is byte-identical to `contracts/routes.json`
//! (`scripts/ci/check-contracts.mjs` fails on drift).

use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::warn;

const EMBEDDED_MANIFEST: &str = include_str!("../assets/routes.json");
const EXTENSIONS: &str = include_str!(concat!(env!("OUT_DIR"), "/extensions.json"));
/// Groups that make up the control plane (everything except inference and the health/static extras).
pub const CONTROL_PLANE_GROUPS: &[&str] = &[
    "panel",
    "oauth",
    "vm_cluster",
    "gemini_host",
    "billing_shop",
    "integration",
];
const MAX_UNREGISTERED_SAMPLES: usize = 64;
const CATCH_ALL_PATTERN: &str = "/**";

#[derive(Debug, Clone, Copy, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Owner {
    Rust,
    Node,
}

impl Owner {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rust" => Some(Self::Rust),
            "node" => Some(Self::Node),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Node => "node",
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RouteStatus {
    Ported,
    Gated,
    Partial,
    Todo,
}

impl RouteStatus {
    /// A route Rust can serve (possibly only once the dataplane enables its platform).
    fn rust_can_serve(self) -> bool {
        matches!(self, Self::Ported | Self::Gated)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RouteEntry {
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub group: String,
    pub status: RouteStatus,
    #[serde(default)]
    pub owner_default: Option<Owner>,
}

#[derive(Debug, Deserialize)]
struct RawManifest {
    schema: u32,
    routes: Vec<RouteEntry>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
enum Seg {
    Literal(String),
    /// `:id` — any non-empty segment.
    Param,
    /// `models/{model}:generateContent` — a segment with a single `{..}` hole.
    Template {
        prefix: String,
        suffix: String,
    },
}

#[derive(Debug, Clone)]
struct Compiled {
    entry: usize,
    segs: Vec<Seg>,
    /// `/**`: matches any remaining segments.
    rest: bool,
    /// `*`: matches every path (only `OPTIONS *`).
    any_path: bool,
    literals: usize,
    templates: usize,
}

impl Compiled {
    fn new(entry: usize, pattern: &str) -> Self {
        if pattern == "*" {
            return Self {
                entry,
                segs: Vec::new(),
                rest: false,
                any_path: true,
                literals: 0,
                templates: 0,
            };
        }
        let mut segs = Vec::new();
        let mut rest = false;
        for raw in pattern.split('/').filter(|s| !s.is_empty()) {
            if raw == "**" {
                rest = true;
                break;
            }
            segs.push(if raw.starts_with(':') {
                Seg::Param
            } else if let Some((prefix, tail)) = raw.split_once('{')
                && let Some((_, suffix)) = tail.split_once('}')
            {
                // Only a literal prefix or suffix makes a template more specific than `:id`.
                if prefix.is_empty() && suffix.is_empty() {
                    Seg::Param
                } else {
                    Seg::Template {
                        prefix: prefix.to_owned(),
                        suffix: suffix.to_owned(),
                    }
                }
            } else {
                Seg::Literal(raw.to_owned())
            });
        }
        let literals = segs.iter().filter(|s| matches!(s, Seg::Literal(_))).count();
        let templates = segs
            .iter()
            .filter(|s| matches!(s, Seg::Template { .. }))
            .count();
        Self {
            entry,
            segs,
            rest,
            any_path: false,
            literals,
            templates,
        }
    }

    fn matches(&self, parts: &[&str]) -> bool {
        if self.any_path {
            return true;
        }
        if self.rest {
            if parts.len() < self.segs.len() {
                return false;
            }
        } else if parts.len() != self.segs.len() {
            return false;
        }
        self.segs.iter().zip(parts).all(|(seg, part)| match seg {
            Seg::Literal(lit) => lit == part,
            Seg::Param => !part.is_empty(),
            Seg::Template { prefix, suffix } => {
                part.len() > prefix.len() + suffix.len()
                    && part.starts_with(prefix.as_str())
                    && part.ends_with(suffix.as_str())
            }
        })
    }

    /// More literal segments win; templates beat bare params; the catch-all loses to everything.
    fn rank(&self) -> (u8, usize, usize) {
        (
            u8::from(!self.rest && !self.any_path),
            self.literals,
            self.templates,
        )
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum RouteClass {
    /// A specific manifest row matched.
    Registered(usize),
    /// Only the static-file catch-all (`GET /**`) matched.
    CatchAll,
    /// Nothing matched: a path somebody serves but nobody wrote down.
    Unregistered,
}

#[derive(Debug)]
pub struct RouteManifest {
    entries: Vec<RouteEntry>,
    /// Compiled patterns by method, best match first.
    by_method: HashMap<String, Vec<Compiled>>,
}

impl RouteManifest {
    pub fn parse(json_text: &str) -> Result<Self, String> {
        Self::parse_with_extensions(json_text, "[]")
    }

    fn parse_with_extensions(json_text: &str, extensions: &str) -> Result<Self, String> {
        let mut raw: RawManifest =
            serde_json::from_str(json_text).map_err(|e| format!("route manifest: {e}"))?;
        if raw.schema != 1 {
            return Err(format!("route manifest: unsupported schema {}", raw.schema));
        }
        let extra: Vec<RawManifest> = serde_json::from_str(extensions)
            .map_err(|e| format!("route manifest extensions: {e}"))?;
        let base_len = raw.routes.len();
        for extension in extra {
            if extension.schema != raw.schema {
                return Err(format!("unsupported extension schema {}", extension.schema));
            }
            raw.routes.extend(extension.routes);
        }
        let mut by_method: HashMap<String, Vec<Compiled>> = HashMap::new();
        for (idx, entry) in raw.routes.iter().enumerate() {
            let extension = idx >= base_len;
            if extension && !CONTROL_PLANE_GROUPS.contains(&entry.group.as_str()) {
                return Err(format!(
                    "unsupported extension group {} for {}",
                    entry.group, entry.path
                ));
            }
            for pattern in std::iter::once(&entry.path).chain(entry.aliases.iter()) {
                if pattern.split('/').any(|part| matches!(part, "." | "..")) {
                    return Err(format!("invalid dot segment in {} {pattern}", entry.method));
                }
                let list = by_method
                    .entry(entry.method.to_ascii_uppercase())
                    .or_default();
                let route = Compiled::new(idx, pattern);
                if extension
                    && list.iter().any(|prior| {
                        prior.segs == route.segs
                            && prior.rest == route.rest
                            && prior.any_path == route.any_path
                    })
                {
                    return Err(format!(
                        "duplicate extension route {} {pattern}",
                        entry.method
                    ));
                }
                list.push(route);
            }
        }
        for list in by_method.values_mut() {
            list.sort_by_key(|c| std::cmp::Reverse(c.rank()));
        }
        Ok(Self {
            entries: raw.routes,
            by_method,
        })
    }

    pub fn embedded() -> Self {
        Self::parse_with_extensions(EMBEDDED_MANIFEST, EXTENSIONS)
            .expect("embedded route manifests must parse")
    }

    pub fn entries(&self) -> &[RouteEntry] {
        &self.entries
    }

    pub fn groups(&self) -> BTreeSet<&str> {
        self.entries.iter().map(|e| e.group.as_str()).collect()
    }

    /// `method` is the HTTP method, or `"WS"` for a WebSocket upgrade.
    pub fn classify(&self, method: &str, path: &str) -> RouteClass {
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let Some(list) = self.by_method.get(&method.to_ascii_uppercase()) else {
            return RouteClass::Unregistered;
        };
        for compiled in list {
            if compiled.matches(&parts) {
                let entry = &self.entries[compiled.entry];
                return if compiled.rest && entry.path == CATCH_ALL_PATTERN {
                    RouteClass::CatchAll
                } else {
                    RouteClass::Registered(compiled.entry)
                };
            }
        }
        RouteClass::Unregistered
    }
}

/// A hosted Node child starts a complete control plane. Mounting a second one would give both
/// processes the same cluster sockets and independent account quota write-back queues.
#[derive(Debug, Clone)]
pub struct OwnerConfig {
    control_plane: Owner,
    inference: Owner,
}

impl Default for OwnerConfig {
    fn default() -> Self {
        Self {
            control_plane: Owner::Rust,
            inference: Owner::Rust,
        }
    }
}

impl OwnerConfig {
    /// Forward every group to the configured Node address.
    pub fn all_node(_manifest: &RouteManifest) -> Self {
        Self {
            control_plane: Owner::Node,
            inference: Owner::Node,
        }
    }

    /// Explicit inference ownership takes precedence in the manifest. Disabled platforms
    /// still need a Node fallback in the actual gateway dispatch.
    pub fn from_vars<I: IntoIterator<Item = (String, String)>>(
        manifest: &RouteManifest,
        vars: I,
    ) -> Result<Self, String> {
        let known = manifest.groups();
        let mut control_plane = None;
        let mut groups = BTreeMap::new();
        let mut dataplane_mode: Option<String> = None;
        let mut dataplane_platforms: Option<String> = None;
        for (key, value) in vars {
            if key == "KIN_CONTROL_PLANE" {
                if value.trim().is_empty() {
                    continue;
                }
                control_plane = Some(Owner::parse(&value).ok_or_else(|| {
                    format!("KIN_CONTROL_PLANE must be `rust` or `node`, got `{value}`")
                })?);
            } else if key == "KIN_RUST_DATAPLANE_MODE" {
                dataplane_mode = Some(value);
            } else if key == "KIN_RUST_DATAPLANE_PLATFORMS" {
                dataplane_platforms = Some(value);
            } else if let Some(suffix) = key.strip_prefix("KIN_ROUTE_OWNER_") {
                if value.trim().is_empty() {
                    continue;
                }
                let group = suffix.to_ascii_lowercase();
                if !known.contains(group.as_str()) {
                    return Err(format!(
                        "{key}: unknown route group `{group}` (known: {})",
                        known.iter().copied().collect::<Vec<_>>().join(", ")
                    ));
                }
                let owner = Owner::parse(&value)
                    .ok_or_else(|| format!("{key} must be `rust` or `node`, got `{value}`"))?;
                groups.insert(group, owner);
            }
        }
        let (_, platforms) = crate::config::resolve_dataplane(
            dataplane_mode.as_deref(),
            dataplane_platforms.as_deref(),
        );
        let platform_owner = if platforms.all_enabled() {
            Owner::Rust
        } else {
            Owner::Node
        };
        let requested_inference = groups.remove("inference");
        let inference = requested_inference.unwrap_or(platform_owner);
        let needs_node = platform_owner == Owner::Node
            || inference == Owner::Node
            || control_plane == Some(Owner::Node)
            || groups.values().any(|owner| *owner == Owner::Node);
        if !needs_node {
            return Ok(Self::default());
        }

        let mut triggers = Vec::new();
        let mut overridden = Vec::new();
        match control_plane {
            Some(Owner::Node) => triggers.push("KIN_CONTROL_PLANE=node".to_owned()),
            Some(Owner::Rust) => overridden.push("KIN_CONTROL_PLANE=rust".to_owned()),
            None => {}
        }
        if requested_inference == Some(Owner::Node) {
            triggers.push("KIN_ROUTE_OWNER_INFERENCE=node".to_owned());
        }
        for (group, owner) in groups {
            let setting = format!(
                "KIN_ROUTE_OWNER_{}={}",
                group.to_ascii_uppercase(),
                owner.as_str()
            );
            match owner {
                Owner::Node => triggers.push(setting),
                Owner::Rust => overridden.push(setting),
            }
        }
        if !platforms.all_enabled() {
            let explicit = dataplane_platforms
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(value) = explicit {
                triggers.push(format!(
                    "KIN_RUST_DATAPLANE_PLATFORMS={}",
                    value.escape_debug()
                ));
            } else if let Some(value) = dataplane_mode {
                triggers.push(format!(
                    "KIN_RUST_DATAPLANE_MODE={}",
                    value.trim().escape_debug()
                ));
            }
        }
        let overrides = if overridden.is_empty() {
            String::new()
        } else {
            format!(" Overriding {}.", overridden.join(", "))
        };
        let quota = if platforms.anthropic {
            " Rust handles Claude inference, so Claude panel quotas update only on probes. Enable scheduled quota probes."
        } else {
            ""
        };
        warn!(
            "Node owns all control-plane groups and `other` because of {}.{overrides} \
             Panel endpoints for plugins, aggregated risk logs, live usage logs, computer specs, computer databases, \
             Gemini onboarding progress and retries, editing dynamic risk rules, manually blocking devices and sessions, \
             and API key scope previews return 404. Unblocking devices and sessions remains available. \
             Without the Rust dataplane, Google AI Plan status reports supported=false and other Google AI Plan panel endpoints return 404.{quota} \
             To restore full Rust, remove KIN_CONTROL_PLANE=node and all KIN_ROUTE_OWNER_*=node settings \
             and unset KIN_RUST_DATAPLANE_MODE and KIN_RUST_DATAPLANE_PLATFORMS. \
             On Docker, recreate the container because a restart does not reload .env. Otherwise, restart the gateway.",
            triggers.join(", ")
        );
        Ok(Self {
            control_plane: Owner::Node,
            inference,
        })
    }

    pub fn from_env(manifest: &RouteManifest) -> Result<Self, String> {
        Self::from_vars(manifest, std::env::vars())
    }

    pub fn owner_of(&self, group: &str) -> Owner {
        if group == "inference" {
            self.inference
        } else {
            self.control_plane
        }
    }
}

pub struct RouteOwnership {
    manifest: RouteManifest,
    owners: OwnerConfig,
    registered: AtomicU64,
    catch_all: AtomicU64,
    unregistered: AtomicU64,
    samples: Mutex<Vec<String>>,
}

impl RouteOwnership {
    pub fn new(manifest: RouteManifest, owners: OwnerConfig) -> Self {
        Self {
            manifest,
            owners,
            registered: AtomicU64::new(0),
            catch_all: AtomicU64::new(0),
            unregistered: AtomicU64::new(0),
            samples: Mutex::new(Vec::new()),
        }
    }

    /// Embedded manifest with every group pinned to Node ([`OwnerConfig::all_node`]): the library
    /// default of `GatewayHttpState::new`, which forwards everything it does not answer to the Node
    /// address it was given. The `kin-gateway` binary always installs [`Self::from_env`] instead.
    pub fn embedded_default() -> Self {
        let manifest = RouteManifest::embedded();
        let owners = OwnerConfig::all_node(&manifest);
        Self::new(manifest, owners)
    }

    /// Embedded manifest plus the operator's `KIN_CONTROL_PLANE` / `KIN_ROUTE_OWNER_*` /
    /// dataplane narrowing; nothing set means every group on Rust and no Node child. Fails when a
    /// group asked to be `rust` still has routes Rust cannot serve.
    pub fn from_env() -> Result<Self, String> {
        let manifest = RouteManifest::embedded();
        let owners = OwnerConfig::from_env(&manifest)?;
        let me = Self::new(manifest, owners);
        me.validate()?;
        Ok(me)
    }

    /// Refuse an owner the code cannot honour: a group that is `rust` (requested or by default)
    /// must have every route `ported` (or `gated` behind a dataplane platform).
    pub fn validate(&self) -> Result<(), String> {
        let mut problems: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for entry in self.manifest.entries() {
            if self.owners.owner_of(&entry.group) == Owner::Rust && !entry.status.rust_can_serve() {
                problems
                    .entry(entry.group.as_str())
                    .or_default()
                    .push(format!("{} {}", entry.method, entry.path));
            }
        }
        if problems.is_empty() {
            return Ok(());
        }
        let mut msg = String::from("route owner request cannot be honoured:");
        for (group, routes) in problems {
            let shown: Vec<&str> = routes.iter().take(5).map(String::as_str).collect();
            msg.push_str(&format!(
                " group `{group}` is set to rust but {} route(s) are not ported (e.g. {});",
                routes.len(),
                shown.join(", ")
            ));
        }
        Err(msg)
    }

    /// Every configuration requiring the hosted child also gives it the entire control plane.
    pub fn needs_node(&self) -> bool {
        self.owners.control_plane == Owner::Node
    }

    /// Effective owner of a route group (`Owner::Rust` unless handed back to Node via env).
    pub fn owner_of(&self, group: &str) -> Owner {
        self.owners.owner_of(group)
    }

    /// All control-plane groups share the same owner.
    pub fn any_control_plane_rust(&self) -> bool {
        !self.needs_node()
    }

    /// Mount `ControlPlaneRuntime` only in zero-Node mode.
    pub fn any_rust_mounted(&self) -> bool {
        self.any_control_plane_rust()
    }

    pub fn other_owned_by_rust(&self) -> bool {
        self.any_control_plane_rust()
    }

    /// True when `POST /admin/models/refresh` (in the `other` group) should be handled by Rust.
    pub fn should_serve_other_admin_in_rust(&self, method: &str, path: &str) -> bool {
        self.other_owned_by_rust()
            && method.eq_ignore_ascii_case("POST")
            && path == "/admin/models/refresh"
    }

    /// True when a catch-all `GET`/`HEAD` request (`GET /**`) that did not match any static file
    /// or API/inference route should receive Rust's 404 instead of forwarding to Node.
    pub fn should_serve_catchall_in_rust(&self, method: &str, path: &str) -> bool {
        if !self.other_owned_by_rust() {
            return false;
        }
        if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
            return false;
        }
        if crate::cp_routes::other_routes::should_skip_web_dist_path(path) {
            return false;
        }
        matches!(self.manifest.classify("GET", path), RouteClass::CatchAll)
    }

    /// True when an HTTP `(method, path)` belongs to a control-plane group assigned to `rust`
    /// and its manifest status is `ported`.
    pub fn should_serve_control_plane_http_in_rust(&self, method: &str, path: &str) -> bool {
        if !self.any_control_plane_rust() {
            return false;
        }
        match self.manifest.classify(method, path) {
            RouteClass::Registered(idx) => {
                let entry = &self.manifest.entries()[idx];
                CONTROL_PLANE_GROUPS.contains(&entry.group.as_str())
                    && self.owners.owner_of(&entry.group) == Owner::Rust
                    && entry.status.rust_can_serve()
            }
            RouteClass::CatchAll | RouteClass::Unregistered => false,
        }
    }

    /// True when a WebSocket upgrade `path` belongs to a control-plane group assigned to `rust`
    /// and its manifest `WS` entry is `ported`.
    pub fn should_serve_control_plane_ws_in_rust(&self, path: &str) -> bool {
        if !self.any_control_plane_rust() {
            return false;
        }
        match self.manifest.classify("WS", path) {
            RouteClass::Registered(idx) => {
                let entry = &self.manifest.entries()[idx];
                CONTROL_PLANE_GROUPS.contains(&entry.group.as_str())
                    && self.owners.owner_of(&entry.group) == Owner::Rust
                    && entry.status.rust_can_serve()
            }
            RouteClass::CatchAll | RouteClass::Unregistered => false,
        }
    }

    /// True when the Rust control plane should try serving static `web/dist` console assets &
    /// `/cc`/`/console` entries directly (`other=rust`, `panel=rust`, or Node disabled).
    pub fn should_serve_static_console_in_rust(&self, method: &str, path: &str) -> bool {
        if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
            return false;
        }
        if !self.other_owned_by_rust() {
            return false;
        }
        !crate::cp_routes::other_routes::should_skip_web_dist_path(path)
    }

    pub fn manifest(&self) -> &RouteManifest {
        &self.manifest
    }

    /// Called for every request that reaches the Node fallback (forwarded while a Node child is
    /// needed, answered 404 in zero-Node mode). Counts it and warns once per unregistered
    /// `(method, path)` (bounded), never changes where the request goes.
    pub fn observe_forward(&self, method: &str, path: &str) -> RouteClass {
        let class = self.manifest.classify(method, path);
        match class {
            RouteClass::Registered(_) => {
                self.registered.fetch_add(1, Ordering::Relaxed);
            }
            RouteClass::CatchAll => {
                self.catch_all.fetch_add(1, Ordering::Relaxed);
            }
            RouteClass::Unregistered => {
                self.unregistered.fetch_add(1, Ordering::Relaxed);
                let sample = format!("{method} {path}");
                let mut samples = self.samples.lock();
                if samples.len() < MAX_UNREGISTERED_SAMPLES && !samples.contains(&sample) {
                    warn!(route = %sample, "forwarded to Node but not in the route manifest");
                    samples.push(sample);
                }
            }
        }
        class
    }

    pub fn snapshot(&self) -> Value {
        let groups: BTreeMap<&str, &str> = self
            .manifest
            .groups()
            .into_iter()
            .map(|g| (g, self.owners.owner_of(g).as_str()))
            .collect();
        json!({
            "manifest_routes": self.manifest.entries().len(),
            "needs_node": self.needs_node(),
            "owners": groups,
            "forwarded": {
                "registered": self.registered.load(Ordering::Relaxed),
                "catch_all": self.catch_all.load(Ordering::Relaxed),
                "unregistered": self.unregistered.load(Ordering::Relaxed),
            },
            "unregistered_samples": self.samples.lock().clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(rows: &str) -> RouteManifest {
        RouteManifest::parse(&format!(r#"{{"schema":1,"routes":[{rows}]}}"#)).unwrap()
    }

    fn row(method: &str, path: &str, group: &str, status: &str) -> String {
        format!(
            r#"{{"method":"{method}","path":"{path}","aliases":[],"group":"{group}","status":"{status}"}}"#
        )
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn matches_literal_param_template_alias_ws_and_options() {
        let m = RouteManifest::parse(
            r#"{"schema":1,"routes":[
              {"method":"POST","path":"/v1/messages","aliases":["/messages"],"group":"inference","status":"gated"},
              {"method":"GET","path":"/api/panel/vms/:id","aliases":[],"group":"panel","status":"todo"},
              {"method":"POST","path":"/v1beta/models/{model}:generateContent","aliases":[],"group":"inference","status":"todo"},
              {"method":"WS","path":"/api/panel/vms/:id/shell","aliases":[],"group":"vm_cluster","status":"todo"},
              {"method":"OPTIONS","path":"*","aliases":[],"group":"other","status":"todo"}
            ]}"#,
        )
        .unwrap();
        assert!(matches!(
            m.classify("POST", "/v1/messages"),
            RouteClass::Registered(0)
        ));
        assert!(matches!(
            m.classify("POST", "/messages"),
            RouteClass::Registered(0)
        ));
        assert!(matches!(
            m.classify("GET", "/api/panel/vms/vm-1"),
            RouteClass::Registered(1)
        ));
        assert_eq!(
            m.classify("GET", "/api/panel/vms/"),
            RouteClass::Unregistered
        );
        assert!(matches!(
            m.classify("POST", "/v1beta/models/gemini-2.5-pro:generateContent"),
            RouteClass::Registered(2)
        ));
        assert_eq!(
            m.classify("POST", "/v1beta/models/:generateContent"),
            RouteClass::Unregistered,
            "an empty {{model}} hole is not a match"
        );
        assert!(matches!(
            m.classify("WS", "/api/panel/vms/vm-1/shell"),
            RouteClass::Registered(3)
        ));
        assert_eq!(
            m.classify("GET", "/api/panel/vms/vm-1/shell"),
            RouteClass::Unregistered
        );
        assert!(matches!(
            m.classify("OPTIONS", "/anything/at/all"),
            RouteClass::Registered(4)
        ));
        assert_eq!(
            m.classify("DELETE", "/v1/messages"),
            RouteClass::Unregistered
        );
    }

    #[test]
    fn catch_all_only_covers_get_and_loses_to_specific_rows() {
        let m = manifest(&format!(
            "{},{},{}",
            row("GET", "/**", "other", "todo"),
            row("GET", "/api/panel/x", "panel", "todo"),
            row("GET", "/api/panel/:id", "panel", "todo"),
        ));
        assert!(matches!(
            m.classify("GET", "/api/panel/x"),
            RouteClass::Registered(1)
        ));
        assert!(matches!(
            m.classify("GET", "/api/panel/y"),
            RouteClass::Registered(2)
        ));
        assert_eq!(
            m.classify("GET", "/assets/index-abc.js"),
            RouteClass::CatchAll
        );
        assert_eq!(m.classify("GET", "/"), RouteClass::CatchAll);
        assert_eq!(
            m.classify("POST", "/assets/index-abc.js"),
            RouteClass::Unregistered
        );
    }

    #[test]
    fn extensions_participate_in_matching_and_owner_resolution() {
        let base = r#"{"schema":1,"routes":[{"method":"GET","path":"/x/:id","group":"panel","status":"ported"}]}"#;
        let extra = r#"[{"schema":1,"routes":[{"method":"GET","path":"/x/info","aliases":["/info"],"group":"integration","status":"ported"}]}]"#;
        let empty = RouteManifest::parse_with_extensions(base, "[]").unwrap();
        assert_eq!(empty.classify("GET", "/x/info"), RouteClass::Registered(0));
        let m = RouteManifest::parse_with_extensions(base, extra).unwrap();
        assert_eq!(m.classify("GET", "/x/info"), RouteClass::Registered(1));
        assert_eq!(m.classify("GET", "/info"), RouteClass::Registered(1));
        let owners =
            OwnerConfig::from_vars(&m, vars(&[("KIN_ROUTE_OWNER_INTEGRATION", "node")])).unwrap();
        let ownership = RouteOwnership::new(m, owners);
        assert!(!ownership.should_serve_control_plane_http_in_rust("GET", "/info"));
        assert!(!ownership.should_serve_control_plane_http_in_rust("GET", "/x/123"));
        assert!(
            RouteManifest::parse_with_extensions(base, r#"[{"schema":2,"routes":[]}]"#).is_err()
        );
    }

    fn extension(path: &str, aliases: &[&str], group: &str) -> Value {
        json!({"schema": 1, "routes": [{
            "method": "GET", "path": path, "aliases": aliases, "group": group, "status": "ported"
        }]})
    }

    #[test]
    fn extensions_reject_equivalent_parameters_in_paths_and_aliases() {
        let vm = "/api/panel/vms/{model}";
        let first = extension("/extension/:id", &["/alias/{name}"], "panel");
        for extra in [
            json!([extension(vm, &[], "panel")]),
            json!([extension("/extension", &["/ok", vm], "panel")]),
            json!([first, extension("/extension/{name}", &[], "integration")]),
            json!([first, extension("/other", &["/alias/:key"], "integration")]),
        ] {
            assert!(
                matches!(
                    RouteManifest::parse_with_extensions(EMBEDDED_MANIFEST, &extra.to_string()),
                    Err(e) if e.contains("duplicate extension route")
                ),
                "{extra}"
            );
        }
    }

    #[test]
    fn extensions_require_a_dispatched_control_plane_group() {
        for group in ["extra", "inference", "other"] {
            let extra = json!([extension("/extension", &[], group)]);
            assert!(
                RouteManifest::parse_with_extensions(EMBEDDED_MANIFEST, &extra.to_string())
                    .is_err()
            );
        }
    }

    #[test]
    fn extensions_reject_dot_segments_in_paths_and_aliases() {
        for path in ["/x/./info", "/x/../info", "/x/**/.."] {
            for row in [
                extension(path, &[], "panel"),
                extension("/extension", &[path], "panel"),
            ] {
                let extra = json!([row]);
                assert!(
                    RouteManifest::parse_with_extensions(EMBEDDED_MANIFEST, &extra.to_string())
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn embedded_manifest_covers_every_route_it_lists() {
        let m = RouteManifest::embedded();
        let mut checked = 0;
        for entry in m.entries() {
            for pattern in std::iter::once(&entry.path).chain(entry.aliases.iter()) {
                if pattern == "*" {
                    continue;
                }
                // The same substitution scripts/ci/route-ownership/probe.py makes.
                let concrete: String = pattern
                    .replace("{model}", "gemini-2.5-pro")
                    .split('/')
                    .map(|s| if s.starts_with(':') { "probe1" } else { s })
                    .collect::<Vec<_>>()
                    .join("/")
                    .replace("**", "probe1");
                let class = m.classify(&entry.method, &concrete);
                if entry.path == CATCH_ALL_PATTERN {
                    assert_eq!(class, RouteClass::CatchAll, "{} {}", entry.method, pattern);
                } else {
                    let RouteClass::Registered(got) = class else {
                        panic!(
                            "{} {pattern} ({concrete}) classified as {class:?}",
                            entry.method
                        );
                    };
                    assert_eq!(m.entries()[got].method, entry.method, "{pattern}");
                }
                checked += 1;
            }
        }
        assert!(checked >= 512, "only {checked} patterns checked");
        assert_eq!(
            m.classify("POST", "/api/panel/definitely/not/a/route"),
            RouteClass::Unregistered
        );
    }

    #[test]
    fn owners_default_to_rust_and_fall_back_as_one_control_plane() {
        let m = RouteManifest::embedded();
        let none = OwnerConfig::from_vars(&m, vars(&[("HOME", "/x")])).unwrap();
        assert!(m.groups().iter().all(|g| none.owner_of(g) == Owner::Rust));
        assert!(
            m.groups()
                .iter()
                .all(|g| OwnerConfig::default().owner_of(g) == Owner::Rust)
        );
        let all_node = OwnerConfig::all_node(&m);
        assert!(
            m.groups()
                .iter()
                .all(|g| all_node.owner_of(g) == Owner::Node)
        );

        let node_cp = OwnerConfig::from_vars(&m, vars(&[("KIN_CONTROL_PLANE", "node")])).unwrap();
        assert!(m.groups().iter().all(|g| node_cp.owner_of(g)
            == if *g == "inference" {
                Owner::Rust
            } else {
                Owner::Node
            }));

        let narrowed =
            OwnerConfig::from_vars(&m, vars(&[("KIN_RUST_DATAPLANE_PLATFORMS", "anthropic")]))
                .unwrap();
        assert_eq!(narrowed.owner_of("inference"), Owner::Node);
        assert_eq!(narrowed.owner_of("panel"), Owner::Node);
        let narrowed_pinned = OwnerConfig::from_vars(
            &m,
            vars(&[
                ("KIN_RUST_DATAPLANE_MODE", "off"),
                ("KIN_ROUTE_OWNER_INFERENCE", "rust"),
            ]),
        )
        .unwrap();
        assert_eq!(narrowed_pinned.owner_of("inference"), Owner::Rust);
        assert_eq!(narrowed_pinned.owner_of("other"), Owner::Node);

        let cp = OwnerConfig::from_vars(&m, vars(&[("KIN_CONTROL_PLANE", "rust")])).unwrap();
        assert_eq!(cp.owner_of("panel"), Owner::Rust);
        assert_eq!(cp.owner_of("vm_cluster"), Owner::Rust);
        assert_eq!(
            cp.owner_of("inference"),
            Owner::Rust,
            "the default all-platform dataplane owns inference"
        );
        assert_eq!(cp.owner_of("other"), Owner::Rust);

        let mixed = OwnerConfig::from_vars(
            &m,
            vars(&[
                ("KIN_CONTROL_PLANE", "rust"),
                ("KIN_ROUTE_OWNER_VM_CLUSTER", "node"),
            ]),
        )
        .unwrap();
        assert_eq!(mixed.owner_of("panel"), Owner::Node);
        assert_eq!(mixed.owner_of("vm_cluster"), Owner::Node);
    }

    #[test]
    fn hosted_node_and_rust_control_plane_are_mutually_exclusive() {
        let manifest = RouteManifest::embedded();
        let mut cases = vec![
            vars(&[("KIN_RUST_DATAPLANE_MODE", "off")]),
            vars(&[("KIN_RUST_DATAPLANE_PLATFORMS", "anthropic")]),
        ];
        for group in manifest.groups() {
            let key = format!("KIN_ROUTE_OWNER_{}", group.to_ascii_uppercase());
            cases.push(vars(&[(&key, "node")]));
            cases.push(vars(&[("KIN_CONTROL_PLANE", "node"), (&key, "rust")]));
        }
        for env in cases {
            let owners = OwnerConfig::from_vars(&manifest, env.clone()).unwrap();
            let routes = RouteOwnership::new(RouteManifest::embedded(), owners);
            assert!(routes.needs_node(), "{env:?}");
            assert!(!routes.any_rust_mounted(), "{env:?}");
            for group in CONTROL_PLANE_GROUPS.iter().copied().chain(["other"]) {
                assert_eq!(routes.owner_of(group), Owner::Node, "{env:?}: {group}");
            }
        }
    }

    #[test]
    fn node_control_plane_warns_once_with_effective_platforms_and_recovery() {
        #[derive(Clone, Default)]
        struct Log(std::sync::Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish();
        let m = RouteManifest::embedded();
        // Parallel owner tests can hit the same warn! first without a subscriber. Keep both
        // interests registered so tracing checks the emitting thread instead of caching `never`.
        let _other_threads = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        let _guard = tracing::subscriber::set_default(subscriber);
        let warning = |env: &[(&str, &str)]| {
            OwnerConfig::from_vars(&m, vars(env)).unwrap();
            String::from_utf8(std::mem::take(&mut *log.0.lock())).unwrap()
        };
        assert!(warning(&[]).is_empty());
        let narrowed = warning(&[("KIN_RUST_DATAPLANE_PLATFORMS", "codex")]);
        assert!(narrowed.contains("KIN_RUST_DATAPLANE_PLATFORMS=codex"));
        assert!(!narrowed.contains("quota"));
        let node = warning(&[("KIN_CONTROL_PLANE", "node")]);
        assert!(node.contains("because of KIN_CONTROL_PLANE=node."));
        assert!(!node.contains("Overriding"));
        assert!(node.contains("scheduled quota probes"));
        let mixed = warning(&[
            ("KIN_CONTROL_PLANE", "node"),
            ("KIN_ROUTE_OWNER_GEMINI_HOST", "rust"),
            ("KIN_ROUTE_OWNER_OTHER", "rust"),
        ]);
        assert!(mixed.contains("Overriding KIN_ROUTE_OWNER_GEMINI_HOST=rust"));
        assert!(mixed.contains("KIN_ROUTE_OWNER_OTHER=rust"));
        let inference = warning(&[("KIN_ROUTE_OWNER_INFERENCE", "node")]);
        assert!(inference.contains("KIN_ROUTE_OWNER_INFERENCE=node"));
        assert!(inference.contains("scheduled quota probes"));
        let off = warning(&[
            ("KIN_RUST_DATAPLANE_MODE", "off"),
            ("KIN_ROUTE_OWNER_INFERENCE", "rust"),
        ]);
        assert!(off.contains("KIN_RUST_DATAPLANE_MODE=off"));
        assert!(!off.contains("KIN_ROUTE_OWNER_INFERENCE=rust"));
        assert!(!off.contains("quota"));
        let explicit = warning(&[
            ("KIN_CONTROL_PLANE", "rust"),
            ("KIN_ROUTE_OWNER_PANEL", "node"),
            ("KIN_RUST_DATAPLANE_MODE", "off"),
            ("KIN_RUST_DATAPLANE_PLATFORMS", "anthropic"),
        ]);
        assert!(explicit.contains("KIN_ROUTE_OWNER_PANEL=node"));
        assert!(explicit.contains("KIN_RUST_DATAPLANE_PLATFORMS=anthropic"));
        assert!(!explicit.contains("KIN_RUST_DATAPLANE_MODE=off"));
        assert!(explicit.contains("Overriding KIN_CONTROL_PLANE=rust"));
        assert!(explicit.contains("scheduled quota probes"));
        for output in [narrowed, node, mixed, inference, off, explicit] {
            assert_eq!(output.lines().count(), 1, "{output}");
            assert!(output.contains(
                "plugins, aggregated risk logs, live usage logs, computer specs, computer databases, \
                 Gemini onboarding progress and retries, editing dynamic risk rules, manually blocking devices and sessions, \
                 and API key scope previews return 404. Unblocking devices and sessions remains available."
            ));
            assert!(output.contains(
                "Without the Rust dataplane, Google AI Plan status reports supported=false and other Google AI Plan panel endpoints return 404."
            ));
            assert!(output.contains("To restore full Rust, remove"));
        }
    }

    #[test]
    fn bad_owner_values_and_unknown_groups_are_rejected() {
        let m = RouteManifest::embedded();
        let bad_value =
            OwnerConfig::from_vars(&m, vars(&[("KIN_CONTROL_PLANE", "both")])).unwrap_err();
        assert!(bad_value.contains("KIN_CONTROL_PLANE"), "{bad_value}");
        let bad_group =
            OwnerConfig::from_vars(&m, vars(&[("KIN_ROUTE_OWNER_PANNEL", "rust")])).unwrap_err();
        assert!(
            bad_group.contains("unknown route group `pannel`"),
            "{bad_group}"
        );
        let bad_group_value =
            OwnerConfig::from_vars(&m, vars(&[("KIN_ROUTE_OWNER_PANEL", "yes")])).unwrap_err();
        assert!(
            bad_group_value.contains("KIN_ROUTE_OWNER_PANEL"),
            "{bad_group_value}"
        );
        // Blank values are the same as unset (compose files pass empty strings).
        assert!(OwnerConfig::from_vars(&m, vars(&[("KIN_CONTROL_PLANE", " ")])).is_ok());
    }

    #[test]
    fn a_group_cannot_be_flipped_to_rust_while_routes_are_unported() {
        let rows = format!(
            "{},{}",
            row("GET", "/api/integration/v1/ping", "integration", "todo"),
            row("GET", "/api/panel/vms", "vm_cluster", "ported")
        );
        let m = manifest(&rows);
        let owners =
            OwnerConfig::from_vars(&m, vars(&[("KIN_ROUTE_OWNER_INTEGRATION", "rust")])).unwrap();
        let err = RouteOwnership::new(manifest(&rows), owners)
            .validate()
            .unwrap_err();
        assert!(err.contains("group `integration` is set to rust"), "{err}");
        assert!(err.contains("not ported"), "{err}");
        assert!(
            !err.contains("vm_cluster"),
            "only the requested group is named: {err}"
        );
        // The default (nothing requested) validates.
        assert!(RouteOwnership::embedded_default().validate().is_ok());
    }

    #[test]
    fn needs_node_follows_the_owners_of_unported_routes() {
        let rows = format!(
            "{},{}",
            row("GET", "/api/panel/a", "panel", "ported"),
            row("GET", "/v1/models", "inference", "gated")
        );
        let ported_only = manifest(&row("GET", "/api/panel/a", "panel", "ported"));
        assert!(!RouteOwnership::new(ported_only, OwnerConfig::default()).needs_node());

        let m = manifest(&rows);
        let rust_panel =
            OwnerConfig::from_vars(&m, vars(&[("KIN_ROUTE_OWNER_PANEL", "rust")])).unwrap();
        // inference defaults to rust (all dataplane platforms): Node is no longer needed for it.
        assert!(!RouteOwnership::new(manifest(&rows), rust_panel).needs_node());
        let all_rust = OwnerConfig::from_vars(
            &m,
            vars(&[
                ("KIN_ROUTE_OWNER_PANEL", "rust"),
                ("KIN_ROUTE_OWNER_INFERENCE", "rust"),
            ]),
        )
        .unwrap();
        let ownership = RouteOwnership::new(manifest(&rows), all_rust);
        ownership.validate().unwrap();
        assert!(
            !ownership.needs_node(),
            "every route is rust-served, no Node child needed"
        );

        assert!(RouteOwnership::embedded_default().needs_node());

        let embedded = RouteManifest::embedded();
        let zero_node = RouteOwnership::new(
            RouteManifest::embedded(),
            OwnerConfig::from_vars(&embedded, vars(&[("HOME", "/x")])).unwrap(),
        );
        zero_node.validate().unwrap();
        assert!(!zero_node.needs_node(), "no environment: zero-Node mode");
        assert!(zero_node.any_control_plane_rust());
        for (env, expect) in [
            (vec![("KIN_CONTROL_PLANE", "node")], true),
            (vec![("KIN_ROUTE_OWNER_BILLING_SHOP", "node")], true),
            (vec![("KIN_RUST_DATAPLANE_PLATFORMS", "anthropic")], true),
            (vec![("KIN_RUST_DATAPLANE_MODE", "off")], true),
            (
                vec![
                    ("KIN_RUST_DATAPLANE_MODE", "off"),
                    ("KIN_ROUTE_OWNER_INFERENCE", "rust"),
                ],
                true,
            ),
            (vec![("KIN_CONTROL_PLANE", "rust")], false),
        ] {
            let owners = OwnerConfig::from_vars(&embedded, vars(&env)).unwrap();
            assert_eq!(
                RouteOwnership::new(RouteManifest::embedded(), owners).needs_node(),
                expect,
                "{env:?}"
            );
        }
        let node_cp = RouteOwnership::new(
            RouteManifest::embedded(),
            OwnerConfig::from_vars(&embedded, vars(&[("KIN_CONTROL_PLANE", "node")])).unwrap(),
        );
        assert!(
            !node_cp.any_rust_mounted(),
            "KIN_CONTROL_PLANE=node restores the hosted-Node control plane"
        );
    }

    #[test]
    fn observe_forward_counts_each_class_and_samples_unregistered_once() {
        let o = RouteOwnership::new(
            manifest(&format!(
                "{},{}",
                row("GET", "/**", "other", "todo"),
                row("POST", "/api/panel/a", "panel", "todo")
            )),
            OwnerConfig::default(),
        );
        assert!(matches!(
            o.observe_forward("POST", "/api/panel/a"),
            RouteClass::Registered(_)
        ));
        assert_eq!(
            o.observe_forward("GET", "/assets/app.js"),
            RouteClass::CatchAll
        );
        for _ in 0..3 {
            assert_eq!(
                o.observe_forward("DELETE", "/api/panel/zzz"),
                RouteClass::Unregistered
            );
        }
        let snap = o.snapshot();
        assert_eq!(snap["forwarded"]["registered"], 1);
        assert_eq!(snap["forwarded"]["catch_all"], 1);
        assert_eq!(snap["forwarded"]["unregistered"], 3);
        assert_eq!(
            snap["unregistered_samples"],
            json!(["DELETE /api/panel/zzz"])
        );
        assert_eq!(snap["owners"]["panel"], "rust");
    }

    #[test]
    fn unregistered_samples_are_bounded() {
        let o = RouteOwnership::new(
            manifest(&row("GET", "/x", "panel", "todo")),
            OwnerConfig::default(),
        );
        for i in 0..(MAX_UNREGISTERED_SAMPLES + 20) {
            o.observe_forward("POST", &format!("/nope/{i}"));
        }
        let snap = o.snapshot();
        assert_eq!(
            snap["unregistered_samples"].as_array().unwrap().len(),
            MAX_UNREGISTERED_SAMPLES
        );
        assert_eq!(
            snap["forwarded"]["unregistered"],
            (MAX_UNREGISTERED_SAMPLES + 20) as u64
        );
    }

    #[test]
    fn afo_usage_is_served_by_rust_by_default_and_by_node_when_requested() {
        let m = RouteManifest::embedded();
        for path in ["/api/panel/afo/usage", "/api/integration/v1/afo/usage"] {
            assert!(
                matches!(m.classify("GET", path), RouteClass::Registered(_)),
                "{path} must be in the embedded manifest"
            );
        }
        let rust_owners = OwnerConfig::from_vars(&m, vars(&[])).unwrap();
        let rust = RouteOwnership::new(RouteManifest::embedded(), rust_owners);
        assert!(rust.should_serve_control_plane_http_in_rust("GET", "/api/panel/afo/usage"));
        let node_owners =
            OwnerConfig::from_vars(&m, vars(&[("KIN_CONTROL_PLANE", "node")])).unwrap();
        let node = RouteOwnership::new(RouteManifest::embedded(), node_owners);
        assert!(!node.should_serve_control_plane_http_in_rust("GET", "/api/panel/afo/usage"));
    }
}
