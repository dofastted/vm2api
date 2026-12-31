//! Route ownership manifest (`contracts/routes.json`).
//!
//! Every route group is owned by Rust: a request no handler answers gets a 404.
//! - [`RouteOwnership::observe_forward`] classifies a request that reached that fallback as
//!   registered, covered by the static-file catch-all, or unregistered (a path nobody wrote down);
//! - [`OwnerConfig`] checks `KIN_CONTROL_PLANE` / `KIN_ROUTE_OWNER_<GROUP>`, whose only value is
//!   `rust` (`node` is refused earlier by `cli_ops::node_preflight`);
//! - [`RouteOwnership::validate`] refuses a manifest with routes Rust cannot serve.
//!
//! The embedded copy under `assets/` is byte-identical to `contracts/routes.json`
//! (`tools/ci/check-contracts.mjs` fails on drift).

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

/// The ownership settings an operator may still carry. Every group is Rust, so there is nothing to
/// store: reading them only rejects a mistyped group or value.
pub struct OwnerConfig;

impl OwnerConfig {
    pub fn from_vars<I: IntoIterator<Item = (String, String)>>(
        manifest: &RouteManifest,
        vars: I,
    ) -> Result<(), String> {
        let known = manifest.groups();
        for (key, value) in vars {
            let group = key.strip_prefix("KIN_ROUTE_OWNER_");
            if (key != "KIN_CONTROL_PLANE" && group.is_none()) || value.trim().is_empty() {
                continue;
            }
            if let Some(group) = group.map(str::to_ascii_lowercase)
                && !known.contains(group.as_str())
            {
                return Err(format!(
                    "{key}: unknown route group `{group}` (known: {})",
                    known.iter().copied().collect::<Vec<_>>().join(", ")
                ));
            }
            if !value.trim().eq_ignore_ascii_case("rust") {
                return Err(format!("{key} must be `rust`, got `{value}`"));
            }
        }
        Ok(())
    }

    pub fn from_env(manifest: &RouteManifest) -> Result<(), String> {
        Self::from_vars(manifest, std::env::vars())
    }
}

pub struct RouteOwnership {
    manifest: RouteManifest,
    registered: AtomicU64,
    catch_all: AtomicU64,
    unregistered: AtomicU64,
    samples: Mutex<Vec<String>>,
}

impl RouteOwnership {
    pub fn new(manifest: RouteManifest) -> Self {
        Self {
            manifest,
            registered: AtomicU64::new(0),
            catch_all: AtomicU64::new(0),
            unregistered: AtomicU64::new(0),
            samples: Mutex::new(Vec::new()),
        }
    }

    /// Embedded manifest without reading the environment: the library default of `GatewayHttpState::new`.
    /// The `kin-gateway` binary always installs [`Self::from_env`] instead.
    pub fn embedded_default() -> Self {
        Self::new(RouteManifest::embedded())
    }

    /// Embedded manifest after checking the operator's `KIN_CONTROL_PLANE` / `KIN_ROUTE_OWNER_*`.
    /// Fails on a bad setting, or when a route cannot be served by Rust.
    pub fn from_env() -> Result<Self, String> {
        let manifest = RouteManifest::embedded();
        OwnerConfig::from_env(&manifest)?;
        let me = Self::new(manifest);
        me.validate()?;
        Ok(me)
    }

    /// Refuse a manifest with a route Rust cannot serve: every one must be `ported` (or `gated`
    /// behind a dataplane platform).
    pub fn validate(&self) -> Result<(), String> {
        let mut problems: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for entry in self.manifest.entries() {
            if !entry.status.rust_can_serve() {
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

    /// True when `POST /admin/models/refresh` (in the `other` group) should be handled by Rust.
    pub fn should_serve_other_admin_in_rust(&self, method: &str, path: &str) -> bool {
        method.eq_ignore_ascii_case("POST") && path == "/admin/models/refresh"
    }

    /// True when a catch-all `GET`/`HEAD` request (`GET /**`) that did not match any static file
    /// or API/inference route should receive Rust's 404 instead of forwarding to Node.
    pub fn should_serve_catchall_in_rust(&self, method: &str, path: &str) -> bool {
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
        match self.manifest.classify(method, path) {
            RouteClass::Registered(idx) => {
                let entry = &self.manifest.entries()[idx];
                CONTROL_PLANE_GROUPS.contains(&entry.group.as_str())
                    && entry.status.rust_can_serve()
            }
            RouteClass::CatchAll | RouteClass::Unregistered => false,
        }
    }

    /// True when a WebSocket upgrade `path` belongs to a control-plane group assigned to `rust`
    /// and its manifest `WS` entry is `ported`.
    pub fn should_serve_control_plane_ws_in_rust(&self, path: &str) -> bool {
        match self.manifest.classify("WS", path) {
            RouteClass::Registered(idx) => {
                let entry = &self.manifest.entries()[idx];
                CONTROL_PLANE_GROUPS.contains(&entry.group.as_str())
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
        !crate::cp_routes::other_routes::should_skip_web_dist_path(path)
    }

    pub fn manifest(&self) -> &RouteManifest {
        &self.manifest
    }

    /// Called for every request that no Rust handler answered. Counts it and warns once per
    /// unregistered `(method, path)` (bounded), never changes the answer.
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
                    warn!(route = %sample, "unanswered request is not in the route manifest");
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
            .map(|g| (g, "rust"))
            .collect();
        json!({
            "manifest_routes": self.manifest.entries().len(),
            // Constant; `tools/ci/route-ownership/probe.py` reads it.
            "needs_node": false,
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
        let ownership = RouteOwnership::new(m);
        assert!(ownership.should_serve_control_plane_http_in_rust("GET", "/info"));
        assert!(ownership.should_serve_control_plane_http_in_rust("GET", "/x/123"));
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
                // The same substitution tools/ci/route-ownership/probe.py makes.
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
    fn siwc_slot_enablement_is_owned_by_the_gateway_control_plane() {
        let ownership = RouteOwnership::embedded_default();
        let path = "/api/panel/vms/vm-siwc/siwc/enabled";
        assert!(ownership.should_serve_control_plane_http_in_rust("POST", path));
        assert!(!ownership.should_serve_control_plane_http_in_rust("GET", path));
        assert!(matches!(
            ownership.manifest().classify("POST", path),
            RouteClass::Registered(_)
        ));
    }

    #[test]
    fn ownership_settings_accept_only_rust() {
        let m = RouteManifest::embedded();
        for env in [
            vars(&[("HOME", "/x")]),
            vars(&[("KIN_CONTROL_PLANE", "Rust ")]),
            vars(&[("KIN_ROUTE_OWNER_INFERENCE", "rust")]),
        ] {
            assert!(OwnerConfig::from_vars(&m, env.clone()).is_ok(), "{env:?}");
        }
        for key in ["KIN_CONTROL_PLANE", "KIN_ROUTE_OWNER_PANEL"] {
            let err = OwnerConfig::from_vars(&m, vars(&[(key, "node")])).unwrap_err();
            assert!(err.contains(key), "{err}");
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
        OwnerConfig::from_vars(&m, vars(&[("KIN_ROUTE_OWNER_INTEGRATION", "rust")])).unwrap();
        let err = RouteOwnership::new(m).validate().unwrap_err();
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
    fn remediation_and_mortality_routes_reach_the_panel() {
        let o = RouteOwnership::embedded_default();
        for (method, path) in [
            ("POST", "/api/panel/remediation/recover"),
            ("GET", "/api/panel/analytics/pool-mortality"),
        ] {
            assert!(
                o.should_serve_control_plane_http_in_rust(method, path),
                "{method} {path}"
            );
        }
    }

    #[test]
    fn observe_forward_counts_each_class_and_samples_unregistered_once() {
        let o = RouteOwnership::new(manifest(&format!(
            "{},{}",
            row("GET", "/**", "other", "todo"),
            row("POST", "/api/panel/a", "panel", "todo")
        )));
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
        let o = RouteOwnership::new(manifest(&row("GET", "/x", "panel", "todo")));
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
}
