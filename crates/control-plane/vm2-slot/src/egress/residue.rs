//! Egress residue: what retired exits leave behind — port of
//! `vm/egress-residue.mjs` (scan, judgement, cleanup plan) and the gates of
//! `vm/egress-maintenance.mjs` (`collectLiveSet` / `sweepEgress`).
//!
//! Safety rules carried over: a network with any container attached is never
//! an orphan; the shared local bridge `kin-eg-px-local` is never residue; a
//! class that could not be read makes the host "unknown", not clean; and a
//! sweep refuses outright when the live set (proxies + slots) is incomplete,
//! because then every exit in use would look abandoned.

use super::helper::port_from_listen_spec;
use super::{ContainerRow, EgressDocker, HostNet, NetworkView};
use crate::jscompat_local::json::{self as jsjson, JsValue};
use crate::jscompat_local::path as jspath;
use crate::kind::str_or_empty;
use crate::naming::proxy_key;

pub const RESIDUE_KINDS: [&str; 5] = ["network", "rundir", "container", "iptables", "bridge"];
const CLEANUP_ORDER: [&str; 5] = ["container", "iptables", "network", "bridge", "rundir"];

/// Live proxies and slots (`collectLiveSet`); `complete = false` when a source was unreadable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveSet {
    pub proxy_ids: Vec<String>,
    pub vm_ids: Vec<String>,
    pub complete: bool,
    pub reason: String,
}

impl LiveSet {
    fn has_proxy(&self, id: &str) -> bool {
        self.proxy_ids.iter().any(|p| p == id)
    }
    fn has_vm(&self, id: &str) -> bool {
        self.vm_ids.iter().any(|p| p == id)
    }
    fn has_key(&self, key: &str) -> bool {
        self.proxy_ids.iter().any(|p| proxy_key(p) == key)
    }
}

/// One scanned resource.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResidueItem {
    pub kind: &'static str,
    pub name: String,
    pub orphan: bool,
    pub protected: bool,
    pub reason: String,
    pub subnet: String,
    pub bridge: String,
    pub containers: usize,
    pub vm: String,
    pub proxy: String,
    pub state: String,
    pub dir: String,
    pub ports: Vec<u32>,
    pub table: String,
    pub chain: String,
    pub rules: Vec<String>,
}

/// `scanResidue` output.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub networks: Vec<ResidueItem>,
    pub rundirs: Vec<ResidueItem>,
    pub containers: Vec<ResidueItem>,
    pub iptables: Vec<ResidueItem>,
    pub bridges: Vec<ResidueItem>,
    pub unavailable: Vec<&'static str>,
}

fn network_owned(name: &str) -> bool {
    // ^(?:kin-eg-.+|kin-.+-net)$
    (name.len() > "kin-eg-".len() && name.starts_with("kin-eg-"))
        || (name.starts_with("kin-") && name.ends_with("-net") && name.len() > "kin--net".len())
}

fn container_owned(name: &str) -> bool {
    // ^(?:kin-cp-egress-.+|kin-.+-egress|kin-egress-.+)$
    (name.starts_with("kin-cp-egress-") && name.len() > "kin-cp-egress-".len())
        || (name.starts_with("kin-")
            && name.ends_with("-egress")
            && name.len() > "kin--egress".len())
        || (name.starts_with("kin-egress-") && name.len() > "kin-egress-".len())
}

fn alnum_tail(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix)
        .is_some_and(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn is_chain(s: &str) -> bool {
    alnum_tail(s, "KEG")
}

fn is_bridge(s: &str) -> bool {
    alnum_tail(s, "keg")
}

/// `isProtectedNetwork(name)`: the folded local bridge.
pub fn is_protected_network(name: &str) -> bool {
    name == format!("kin-eg-{}", proxy_key(crate::naming::LOCAL_EGRESS_ID))
}

/// `pickIpv4Config(blob)` on parsed IPAM pairs: first IPv4 subnet.
pub fn pick_ipv4(ipam: &[(String, String)]) -> (String, String) {
    for (s, g) in ipam {
        let ok = s.split_once('/').is_some_and(|(a, p)| {
            !p.is_empty()
                && p.len() <= 2
                && p.bytes().all(|b| b.is_ascii_digit())
                && a.split('.').count() == 4
                && a.split('.')
                    .all(|o| (1..=3).contains(&o.len()) && o.bytes().all(|b| b.is_ascii_digit()))
        });
        if ok {
            return (s.clone(), g.clone());
        }
    }
    (String::new(), String::new())
}

/// `scanNetworks` judgement over inspected networks (names already filtered).
pub fn judge_networks(views: &[NetworkView], live: &LiveSet) -> Vec<ResidueItem> {
    views
        .iter()
        .filter(|v| !v.name.is_empty())
        .map(|v| {
            let (subnet, _) = pick_ipv4(&v.ipam);
            let containers = v.containers.len();
            let key = v.name.strip_prefix("kin-eg-");
            let protected = is_protected_network(&v.name);
            let owner_live = (!v.label_vm.is_empty() && live.has_vm(&v.label_vm))
                || (!v.label_proxy.is_empty() && live.has_proxy(&v.label_proxy))
                || key.is_some_and(|k| live.has_key(k));
            let reason = if protected {
                "protected: shared local bridge".to_string()
            } else if containers > 0 {
                format!("in use: {containers} container(s) attached")
            } else if owner_live {
                "owner still live".into()
            } else {
                "no container attached and owner not live".into()
            };
            ResidueItem {
                kind: "network",
                name: v.name.clone(),
                subnet,
                bridge: v.bridge.clone(),
                containers,
                vm: v.label_vm.clone(),
                proxy: v.label_proxy.clone(),
                protected,
                orphan: !protected && containers == 0 && !owner_live,
                reason,
                ..Default::default()
            }
        })
        .collect()
}

/// `scanRunDirs({ projectRoot, networks, live })`: `None` = unreadable tree.
pub fn scan_run_dirs(
    project_root: &str,
    networks: &[ResidueItem],
    live: &LiveSet,
) -> Option<Vec<ResidueItem>> {
    let base = jspath::join(&[project_root, "data", "run", "egress"]);
    let entries = match std::fs::read_dir(&base) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let have: Vec<&str> = networks
        .iter()
        .filter_map(|n| n.name.strip_prefix("kin-eg-"))
        .collect();
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    let mut out = Vec::new();
    for key in names {
        let dir = jspath::join(&[&base, &key]);
        let cfg = std::fs::read_to_string(jspath::join(&[&dir, "egress.json"]))
            .ok()
            .and_then(|t| jsjson::parse(&t).ok());
        let ports: Vec<u32> = ["listen_tcp", "listen_dns"]
            .iter()
            .map(|k| port_from_listen_spec(cfg.as_ref().and_then(|c| c.get(k))))
            .filter(|p| *p != 0)
            .collect();
        let network_present = have.contains(&key.as_str());
        let proxy = cfg
            .as_ref()
            .map(|c| str_or_empty(c.get("proxy_id")))
            .unwrap_or_default();
        let owner_live = live.has_key(&key) || (!proxy.is_empty() && live.has_proxy(&proxy));
        let reason = if cfg.is_none() {
            "no readable egress.json"
        } else if !network_present {
            "no matching docker network"
        } else if !owner_live {
            "owner not live"
        } else {
            "network present and owner live"
        };
        out.push(ResidueItem {
            kind: "rundir",
            name: key,
            dir,
            proxy,
            ports,
            orphan: cfg.is_none() || !network_present || !owner_live,
            reason: reason.into(),
            ..Default::default()
        });
    }
    Some(out)
}

/// `scanContainers` judgement.
pub fn judge_containers(
    rows: &[ContainerRow],
    networks: &[ResidueItem],
    live: &LiveSet,
) -> Vec<ResidueItem> {
    let names: Vec<&str> = networks.iter().map(|n| n.name.as_str()).collect();
    rows.iter()
        .filter(|r| !r.name.is_empty() && (r.label_egress == "1" || container_owned(&r.name)))
        .map(|r| {
            let owner_live = (!r.label_vm.is_empty() && live.has_vm(&r.label_vm))
                || (!r.label_proxy.is_empty() && live.has_proxy(&r.label_proxy));
            let slot_network = r
                .name
                .strip_suffix("-egress")
                .map(|b| format!("{b}-net"))
                .unwrap_or_default();
            let present = slot_network.is_empty() || names.contains(&slot_network.as_str());
            let reason = if owner_live {
                "owner still live".to_string()
            } else if !present {
                format!("slot network {slot_network} is gone")
            } else {
                "owner not live".into()
            };
            ResidueItem {
                kind: "container",
                name: r.name.clone(),
                state: r.state.clone(),
                proxy: r.label_proxy.clone(),
                vm: r.label_vm.clone(),
                orphan: !owner_live,
                reason,
                ..Default::default()
            }
        })
        .collect()
}

fn surviving_bridges(networks: &[ResidueItem]) -> Vec<String> {
    networks
        .iter()
        .filter(|n| !n.orphan && !n.bridge.is_empty())
        .map(|n| n.bridge.clone())
        .collect()
}

/// `scanIptablesChains` judgement over `iptables -t <table> -S` outputs.
pub fn judge_iptables(tables: &[(&str, &str)], networks: &[ResidueItem]) -> Vec<ResidueItem> {
    let expected = surviving_bridges(networks);
    let mut recs: Vec<ResidueItem> = Vec::new();
    for (table, text) in tables {
        for line in text.split('\n').map(str::trim).filter(|l| !l.is_empty()) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let chain = parts.iter().find(|p| is_chain(p));
            let bridge = parts.iter().find(|p| is_bridge(p));
            let tag = match (chain, bridge) {
                (Some(c), _) => &c[3..],
                (None, Some(b)) => &b[3..],
                (None, None) => continue,
            };
            let idx = match recs
                .iter()
                .position(|r| r.table == *table && r.name == format!("KEG{tag}"))
            {
                Some(i) => i,
                None => {
                    recs.push(ResidueItem {
                        kind: "iptables",
                        name: format!("KEG{tag}"),
                        table: (*table).to_string(),
                        bridge: format!("keg{tag}"),
                        ..Default::default()
                    });
                    recs.len() - 1
                }
            };
            if let Some(c) = chain {
                recs[idx].chain = (*c).to_string();
            }
            recs[idx].rules.push(line.to_string());
        }
    }
    for r in &mut recs {
        r.orphan = !expected.contains(&r.bridge);
        r.reason = if r.orphan {
            format!("bridge {} belongs to no network", r.bridge)
        } else {
            format!("bridge {} still has a network", r.bridge)
        };
    }
    recs
}

/// `scanBridges` judgement over `ip -o link show`.
pub fn judge_bridges(text: &str, networks: &[ResidueItem]) -> Vec<ResidueItem> {
    let expected = surviving_bridges(networks);
    let mut out = Vec::new();
    for line in text.split('\n').map(str::trim).filter(|l| !l.is_empty()) {
        // ^\d+:\s*([^:@\s]+)
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || line.as_bytes().get(digits) != Some(&b':') {
            continue;
        }
        let rest = line[digits + 1..].trim_start();
        let dev: String = rest
            .chars()
            .take_while(|c| *c != ':' && *c != '@' && !c.is_whitespace())
            .collect();
        if dev.is_empty() || !is_bridge(&dev) {
            continue;
        }
        let orphan = !expected.contains(&dev);
        out.push(ResidueItem {
            kind: "bridge",
            name: dev,
            orphan,
            reason: if orphan {
                "no surviving docker network claims this bridge".into()
            } else {
                "claimed by a live network".into()
            },
            ..Default::default()
        });
    }
    out
}

/// `scanResidue(...)`: networks first (the rest are judged against them).
pub async fn scan_residue<D: EgressDocker, H: HostNet>(
    project_root: &str,
    docker: &D,
    host: &H,
    live: &LiveSet,
) -> Scan {
    let mut scan = Scan::default();
    let mut network_ok = false;
    match docker.network_entries().await {
        Ok(entries) => {
            let mut views = Vec::new();
            let mut ok = !entries.iter().any(|(_, n)| n.trim().is_empty());
            for (listed_id, n) in entries.iter().filter(|(_, n)| network_owned(n)) {
                match docker.network_inspect(n).await {
                    Ok(Some(v))
                        if v.name == *n
                            && (listed_id.is_empty() || v.id == *listed_id)
                            && !v.bridge.trim().is_empty() =>
                    {
                        views.push(v);
                    }
                    // P1-2 (P1-B): A listed owned network (`kin-eg-*` OR `kin-<id>-net`) returning
                    // None, Err, a mismatched Name or immutable Id, or an empty bridge leaves
                    // network inventory incomplete; mark `ok = false` so dependent bridges,
                    // iptables chains, containers, and rundirs are NEVER classified as orphaned!
                    Ok(Some(_)) | Ok(None) | Err(_) => ok = false,
                }
            }
            if !ok {
                scan.unavailable.push("network");
            } else {
                network_ok = true;
            }
            scan.networks = judge_networks(&views, live);
        }
        Err(_) => scan.unavailable.push("network"),
    }
    // P1-B: `rundir`, `container`, `iptables`, and `bridge` orphan classification all depend on
    // a COMPLETE Docker network inventory! When Docker network listing/inspection failed
    // (`!network_ok`), NEVER classify live bridges, firewall chains, containers, or rundirs as
    // orphaned against an empty/partial network set.
    match scan_run_dirs(project_root, &scan.networks, live) {
        Some(mut items) => {
            if !network_ok {
                for it in &mut items {
                    it.orphan = false;
                }
            }
            scan.rundirs = items;
        }
        None => scan.unavailable.push("rundir"),
    }
    match docker.container_rows().await {
        Ok(rows) => {
            let mut items = judge_containers(&rows, &scan.networks, live);
            if !network_ok {
                for it in &mut items {
                    it.orphan = false;
                }
            }
            scan.containers = items;
        }
        Err(_) => scan.unavailable.push("container"),
    }
    let mut tables = Vec::new();
    let mut ipt_ok = true;
    for t in ["nat", "filter"] {
        let r = host.iptables(&super::args(&["-t", t, "-S"])).await;
        if r.ok {
            tables.push((t, r.stdout));
        } else {
            ipt_ok = false;
        }
    }
    let refs: Vec<(&str, &str)> = tables.iter().map(|(t, s)| (*t, s.as_str())).collect();
    scan.iptables = judge_iptables(&refs, &scan.networks);
    if !network_ok {
        for it in &mut scan.iptables {
            it.orphan = false;
        }
    }
    if !ipt_ok {
        scan.unavailable.push("iptables");
    }
    let r = host.ip(&super::args(&["-o", "link", "show"])).await;
    if r.ok {
        scan.bridges = judge_bridges(&r.stdout, &scan.networks);
        if !network_ok {
            for it in &mut scan.bridges {
                it.orphan = false;
            }
        }
    } else {
        scan.unavailable.push("bridge");
    }
    scan
}

fn kind_items<'a>(scan: &'a Scan, kind: &str) -> &'a [ResidueItem] {
    match kind {
        "network" => &scan.networks,
        "rundir" => &scan.rundirs,
        "container" => &scan.containers,
        "iptables" => &scan.iptables,
        _ => &scan.bridges,
    }
}

/// `residueItems(scan, { orphansOnly })`.
pub fn residue_items(scan: &Scan, orphans_only: bool) -> Vec<&ResidueItem> {
    RESIDUE_KINDS
        .iter()
        .flat_map(|k| kind_items(scan, k))
        .filter(|i| !orphans_only || (i.orphan && !i.protected))
        .collect()
}

/// `isClean(scan)`: every class readable and no orphan.
pub fn is_clean(scan: &Scan) -> bool {
    scan.unavailable.is_empty() && residue_items(scan, true).is_empty()
}

/// One cleanup action (`cleanupPlan` entry).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupEntry {
    pub kind: &'static str,
    pub name: String,
    pub steps: Vec<Vec<String>>,
}

fn iptables_steps(item: &ResidueItem) -> Vec<Vec<String>> {
    let mut steps = Vec::new();
    let mut declared = false;
    for rule in &item.rules {
        let parts: Vec<&str> = rule.split_whitespace().collect();
        if parts.first() == Some(&"-N") {
            declared = true;
            continue;
        }
        if parts.first() != Some(&"-A") {
            continue;
        }
        if parts.get(1).is_some_and(|c| is_chain(c)) {
            continue;
        }
        let mut s = vec!["-t".to_string(), item.table.clone(), "-D".to_string()];
        s.extend(parts[1..].iter().map(|p| (*p).to_string()));
        steps.push(s);
    }
    let chain = if item.chain.is_empty() {
        &item.name
    } else {
        &item.chain
    };
    if (declared || !item.chain.is_empty()) && is_chain(chain) {
        steps.push(vec![
            "-t".into(),
            item.table.clone(),
            "-F".into(),
            chain.clone(),
        ]);
        steps.push(vec![
            "-t".into(),
            item.table.clone(),
            "-X".into(),
            chain.clone(),
        ]);
    }
    steps
}

/// `cleanupPlan(scan, { orphansOnly })`, in dependency order.
pub fn cleanup_plan(scan: &Scan, orphans_only: bool) -> Vec<CleanupEntry> {
    // P1-B: Never emit orphan deletions when ANY dependent inventory source failed to load.
    if orphans_only && !scan.unavailable.is_empty() {
        return Vec::new();
    }
    let items = residue_items(scan, orphans_only);
    let mut plan = Vec::new();
    for kind in CLEANUP_ORDER {
        for item in items.iter().filter(|i| i.kind == kind) {
            let steps: Vec<Vec<String>> = match kind {
                "container" => vec![super::args(&["rm", "-f", &item.name])],
                "iptables" => iptables_steps(item),
                "network" => vec![super::args(&["network", "rm", &item.name])],
                "bridge" => vec![super::args(&["link", "delete", &item.name])],
                _ => vec![vec![item.dir.clone()]],
            };
            if steps.is_empty() {
                continue;
            }
            plan.push(CleanupEntry {
                kind: item.kind,
                name: item.name.clone(),
                steps,
            });
        }
    }
    plan
}

/// `cleanupPlanLines(plan)`.
pub fn cleanup_plan_lines(plan: &[CleanupEntry]) -> Vec<String> {
    plan.iter()
        .flat_map(|e| {
            e.steps.iter().map(move |s| {
                let cmd = match e.kind {
                    "container" | "network" => format!("docker {}", s.join(" ")),
                    "iptables" => format!("iptables {}", s.join(" ")),
                    "bridge" => format!("ip {}", s.join(" ")),
                    _ => format!("rm -rf {}", s[0]),
                };
                format!("{} {}  {cmd}", e.kind, e.name)
            })
        })
        .collect()
}

/// `sweepEgress` gate: refuse on an incomplete live set unless forced.
pub fn sweep_refusal(live: &LiveSet, force: bool) -> Option<String> {
    (!live.complete && !force).then(|| {
        format!(
            "live set is incomplete ({}); every exit would look orphaned",
            if live.reason.is_empty() {
                "unknown"
            } else {
                &live.reason
            }
        )
    })
}

/// For callers that have the live set as JS values.
pub fn live_set_from(
    proxies: &[JsValue],
    vms: &[JsValue],
    complete: bool,
    reason: &str,
) -> LiveSet {
    LiveSet {
        proxy_ids: proxies
            .iter()
            .map(|p| str_or_empty(p.get("id")))
            .filter(|s| !s.is_empty())
            .collect(),
        vm_ids: vms
            .iter()
            .map(|v| str_or_empty(v.get("id")))
            .filter(|s| !s.is_empty())
            .collect(),
        complete,
        reason: reason.to_string(),
    }
}

#[cfg(test)]
mod p1_b_tests {
    use super::*;
    use crate::docker_api::{
        ContainerDetails, DockerApi, DockerError, ExecOutput, ExecRequest, MemoryDocker,
        NetworkInfo, UpdateRequest,
    };
    use crate::egress::{CmdOut, EgressContainerState, NetworkCreate};
    use crate::spec::ContainerSpec;

    struct StubDocker {
        inner: MemoryDocker,
        fail_names: bool,
        fail_inspect: bool,
        names: Vec<String>,
        views: Vec<NetworkView>,
    }

    impl DockerApi for StubDocker {
        async fn inspect(&self, name: &str) -> Result<ContainerDetails, DockerError> {
            self.inner.inspect(name).await
        }
        async fn start(&self, name: &str) -> Result<(), DockerError> {
            self.inner.start(name).await
        }
        async fn stop(&self, name: &str, timeout_secs: u32) -> Result<(), DockerError> {
            self.inner.stop(name, timeout_secs).await
        }
        async fn remove(&self, name: &str, force: bool) -> Result<(), DockerError> {
            self.inner.remove(name, force).await
        }
        async fn create(&self, spec: &ContainerSpec) -> Result<String, DockerError> {
            self.inner.create(spec).await
        }
        async fn update(&self, name: &str, req: &UpdateRequest) -> Result<(), DockerError> {
            self.inner.update(name, req).await
        }
        async fn image_id(&self, image: &str) -> Result<Option<String>, DockerError> {
            self.inner.image_id(image).await
        }
        async fn exec(&self, name: &str, req: &ExecRequest) -> Result<ExecOutput, DockerError> {
            self.inner.exec(name, req).await
        }
        async fn networks(&self) -> Result<Vec<NetworkInfo>, DockerError> {
            self.inner.networks().await
        }
    }

    impl EgressDocker for StubDocker {
        async fn network_inspect(&self, name: &str) -> Result<Option<NetworkView>, DockerError> {
            if self.fail_inspect {
                return Err(DockerError::Unreachable("simulated inspect failure".into()));
            }
            Ok(self
                .views
                .iter()
                .find(|v| v.name == name)
                .or_else(|| self.views.iter().find(|v| v.name.is_empty()))
                .cloned())
        }
        async fn network_subnets(&self) -> Result<Vec<String>, DockerError> {
            Ok(Vec::new())
        }
        async fn network_names(&self) -> Result<Vec<String>, DockerError> {
            if self.fail_names {
                return Err(DockerError::Unreachable("simulated list failure".into()));
            }
            Ok(self.names.clone())
        }
        async fn network_create(&self, _req: &NetworkCreate) -> Result<bool, DockerError> {
            Ok(true)
        }
        async fn network_remove(&self, _name: &str) -> Result<(), DockerError> {
            Ok(())
        }
        async fn network_connect(
            &self,
            _network: &str,
            _container: &str,
        ) -> Result<(), DockerError> {
            Ok(())
        }
        async fn egress_container(
            &self,
            _name: &str,
        ) -> Result<Option<EgressContainerState>, DockerError> {
            Ok(None)
        }
        async fn run_egress_container(&self, _argv: &[String]) -> Result<(), DockerError> {
            Ok(())
        }
        async fn kill(&self, _name: &str, _signal: &str) -> Result<(), DockerError> {
            Ok(())
        }
        async fn container_image(&self, _name: &str) -> Result<Option<String>, DockerError> {
            Ok(None)
        }
        async fn container_rows(&self) -> Result<Vec<ContainerRow>, DockerError> {
            Ok(Vec::new())
        }
    }

    struct StubHostNet;
    impl HostNet for StubHostNet {
        async fn iptables(&self, args: &[String]) -> CmdOut {
            if args.iter().any(|a| a == "nat") {
                CmdOut::ok("-N KEGlive123\n-A POSTROUTING -j KEGlive123\n")
            } else {
                CmdOut::ok("")
            }
        }
        async fn ip(&self, _args: &[String]) -> CmdOut {
            CmdOut::ok("42: keglive123: <NO-CARRIER,BROADCAST,MULTICAST,UP> mtu 1500\n")
        }
    }

    #[tokio::test]
    async fn p1_b_incomplete_docker_inventory_never_marks_bridges_or_chains_orphan() {
        let tmp = std::env::temp_dir().join(format!("vm2-p1b-residue-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let rundir = tmp.join("data/run/egress/px-live");
        std::fs::create_dir_all(&rundir).unwrap();

        let live = LiveSet {
            proxy_ids: vec!["px-live".to_string()],
            vm_ids: Vec::new(),
            complete: true,
            reason: String::new(),
        };

        // 1. Docker network_names() fails -> unavailable contains "network", ZERO orphans, empty plan.
        let d_list_fail = StubDocker {
            inner: MemoryDocker::new(),
            fail_names: true,
            fail_inspect: false,
            names: Vec::new(),
            views: Vec::new(),
        };
        let scan1 = scan_residue(tmp.to_str().unwrap(), &d_list_fail, &StubHostNet, &live).await;
        assert!(scan1.unavailable.contains(&"network"));
        assert!(
            residue_items(&scan1, true).is_empty(),
            "incomplete Docker network list must NOT mark bridges/iptables/rundirs as orphan: {scan1:?}"
        );
        assert!(cleanup_plan(&scan1, true).is_empty());

        // 2. Docker network_inspect() fails -> unavailable contains "network", ZERO orphans, empty plan.
        let d_insp_fail = StubDocker {
            inner: MemoryDocker::new(),
            fail_names: false,
            fail_inspect: true,
            names: vec!["kin-eg-px-live".into()],
            views: Vec::new(),
        };
        let scan2 = scan_residue(tmp.to_str().unwrap(), &d_insp_fail, &StubHostNet, &live).await;
        assert!(scan2.unavailable.contains(&"network"));
        assert!(!scan2.iptables.is_empty());
        assert!(!scan2.bridges.is_empty());
        assert!(
            residue_items(&scan2, true).is_empty(),
            "incomplete Docker network inspect must NOT mark bridges/iptables/rundirs as orphan: {scan2:?}"
        );
        assert!(cleanup_plan(&scan2, true).is_empty());

        // 2b. P1-2 (P1-B): Listed network whose `network_inspect` returns `Ok(None)` MUST ALSO
        // mark inventory incomplete (`unavailable` contains `"network"`) and emit ZERO orphans!
        let d_missing_insp = StubDocker {
            inner: MemoryDocker::new(),
            fail_names: false,
            fail_inspect: false,
            names: vec!["kin-eg-px-live".into()],
            views: Vec::new(), // inspect returns Ok(None)!
        };
        let scan2b =
            scan_residue(tmp.to_str().unwrap(), &d_missing_insp, &StubHostNet, &live).await;
        assert!(
            scan2b.unavailable.contains(&"network"),
            "listed network returning Ok(None) must mark network inventory unavailable"
        );
        assert!(residue_items(&scan2b, true).is_empty());
        assert!(cleanup_plan(&scan2b, true).is_empty());

        // 2c. P1-2 (Round 6): Empty-name row in `network_names` (e.g. `[{}]`) MUST mark network
        // inventory unavailable and emit ZERO orphans!
        let d_empty_name_list = StubDocker {
            inner: MemoryDocker::new(),
            fail_names: false,
            fail_inspect: false,
            names: vec![String::new()],
            views: Vec::new(),
        };
        let scan2c = scan_residue(
            tmp.to_str().unwrap(),
            &d_empty_name_list,
            &StubHostNet,
            &live,
        )
        .await;
        assert!(
            scan2c.unavailable.contains(&"network"),
            "unnamed row in network_names must mark network inventory unavailable"
        );
        assert!(residue_items(&scan2c, true).is_empty());
        assert!(cleanup_plan(&scan2c, true).is_empty());

        // 2d. P1-2 (Round 6): Empty-name NetworkView returned from `network_inspect` (e.g. `{}`)
        // MUST mark network inventory unavailable instead of being silently dropped by judge_networks!
        let d_empty_view = StubDocker {
            inner: MemoryDocker::new(),
            fail_names: false,
            fail_inspect: false,
            names: vec!["kin-eg-px-live".into()],
            views: vec![NetworkView::default()], // empty `name`!
        };
        let scan2d = scan_residue(tmp.to_str().unwrap(), &d_empty_view, &StubHostNet, &live).await;
        assert!(
            scan2d.unavailable.contains(&"network"),
            "empty-name NetworkView must mark network inventory unavailable"
        );
        assert!(residue_items(&scan2d, true).is_empty());
        assert!(cleanup_plan(&scan2d, true).is_empty());

        // 2e. P1-2 (Round 7): Owned `kin-eg-px-live` returning `{Id, Name}` without bridge MUST
        // populate `unavailable` and NEVER put `keglive123` or `KEGlive123` in the cleanup plan!
        let d_missing_bridge = StubDocker {
            inner: MemoryDocker::new(),
            fail_names: false,
            fail_inspect: false,
            names: vec!["kin-eg-px-live".into()],
            views: vec![NetworkView {
                name: "kin-eg-px-live".into(),
                bridge: String::new(), // missing bridge!
                label_proxy: "px-live".into(),
                ..Default::default()
            }],
        };
        let scan2e = scan_residue(
            tmp.to_str().unwrap(),
            &d_missing_bridge,
            &StubHostNet,
            &live,
        )
        .await;
        assert!(
            scan2e.unavailable.contains(&"network"),
            "owned kin-eg-* network missing bridge must mark network inventory unavailable"
        );
        assert!(residue_items(&scan2e, true).is_empty());
        assert!(cleanup_plan(&scan2e, true).is_empty());

        // 2f. P1-2 (Round 7): List-vs-inspect identity mismatch (inspect returns a different
        // network Name than the listed `kin-eg-px-live`) MUST populate `unavailable` and NEVER
        // put `keglive123` or `KEGlive123` in the cleanup plan!
        struct MismatchViewDocker(MemoryDocker);
        impl DockerApi for MismatchViewDocker {
            async fn inspect(&self, name: &str) -> Result<ContainerDetails, DockerError> {
                self.0.inspect(name).await
            }
            async fn start(&self, name: &str) -> Result<(), DockerError> {
                self.0.start(name).await
            }
            async fn stop(&self, name: &str, timeout_secs: u32) -> Result<(), DockerError> {
                self.0.stop(name, timeout_secs).await
            }
            async fn remove(&self, name: &str, force: bool) -> Result<(), DockerError> {
                self.0.remove(name, force).await
            }
            async fn create(&self, spec: &ContainerSpec) -> Result<String, DockerError> {
                self.0.create(spec).await
            }
            async fn update(&self, name: &str, req: &UpdateRequest) -> Result<(), DockerError> {
                self.0.update(name, req).await
            }
            async fn image_id(&self, image: &str) -> Result<Option<String>, DockerError> {
                self.0.image_id(image).await
            }
            async fn exec(&self, name: &str, req: &ExecRequest) -> Result<ExecOutput, DockerError> {
                self.0.exec(name, req).await
            }
            async fn networks(&self) -> Result<Vec<NetworkInfo>, DockerError> {
                self.0.networks().await
            }
        }
        impl EgressDocker for MismatchViewDocker {
            async fn network_inspect(
                &self,
                _name: &str,
            ) -> Result<Option<NetworkView>, DockerError> {
                Ok(Some(NetworkView {
                    name: "kin-eg-different".into(),
                    bridge: "kegdiff123".into(),
                    ..Default::default()
                }))
            }
            async fn network_subnets(&self) -> Result<Vec<String>, DockerError> {
                Ok(Vec::new())
            }
            async fn network_names(&self) -> Result<Vec<String>, DockerError> {
                Ok(vec!["kin-eg-px-live".into()])
            }
            async fn network_create(&self, _req: &NetworkCreate) -> Result<bool, DockerError> {
                Ok(true)
            }
            async fn network_remove(&self, _name: &str) -> Result<(), DockerError> {
                Ok(())
            }
            async fn network_connect(
                &self,
                _network: &str,
                _container: &str,
            ) -> Result<(), DockerError> {
                Ok(())
            }
            async fn egress_container(
                &self,
                _name: &str,
            ) -> Result<Option<EgressContainerState>, DockerError> {
                Ok(None)
            }
            async fn run_egress_container(&self, _argv: &[String]) -> Result<(), DockerError> {
                Ok(())
            }
            async fn kill(&self, _name: &str, _signal: &str) -> Result<(), DockerError> {
                Ok(())
            }
            async fn container_image(&self, _name: &str) -> Result<Option<String>, DockerError> {
                Ok(None)
            }
            async fn container_rows(&self) -> Result<Vec<ContainerRow>, DockerError> {
                Ok(Vec::new())
            }
        }
        let d_mismatch = MismatchViewDocker(MemoryDocker::new());
        let scan2f = scan_residue(tmp.to_str().unwrap(), &d_mismatch, &StubHostNet, &live).await;
        assert!(
            scan2f.unavailable.contains(&"network"),
            "list-vs-inspect identity mismatch must mark network inventory unavailable"
        );
        assert!(residue_items(&scan2f, true).is_empty());
        assert!(cleanup_plan(&scan2f, true).is_empty());

        // 2g. P1-2: Owned per-slot `kin-<id>-net` network returning empty bridge MUST also mark
        // `unavailable: ["network"]` so live `keglive123` bridge/chains are NOT classified as orphaned!
        let d_slot_net_no_bridge = StubDocker {
            inner: MemoryDocker::new(),
            fail_names: false,
            fail_inspect: false,
            names: vec!["kin-vm-live-net".into()],
            views: vec![NetworkView {
                id: "net-slot-live-1".into(),
                name: "kin-vm-live-net".into(),
                bridge: String::new(),
                label_vm: "vm-live".into(),
                ..Default::default()
            }],
        };
        let scan2g = scan_residue(
            tmp.to_str().unwrap(),
            &d_slot_net_no_bridge,
            &StubHostNet,
            &live,
        )
        .await;
        assert!(
            scan2g.unavailable.contains(&"network"),
            "owned kin-<id>-net without bridge must mark network inventory unavailable"
        );
        assert!(residue_items(&scan2g, true).is_empty());
        assert!(cleanup_plan(&scan2g, true).is_empty());

        // 3. Complete Docker scan with an unreferenced rundir under canonical `data/run/egress` DOES report it.
        let orphan_rundir = tmp.join("data/run/egress/px-orphan");
        std::fs::create_dir_all(&orphan_rundir).unwrap();
        let d_ok = StubDocker {
            inner: MemoryDocker::new(),
            fail_names: false,
            fail_inspect: false,
            names: vec!["kin-eg-px-live".into()],
            views: vec![NetworkView {
                name: "kin-eg-px-live".into(),
                bridge: "keglive123".into(),
                label_proxy: "px-live".into(),
                ..Default::default()
            }],
        };
        let scan3 = scan_residue(tmp.to_str().unwrap(), &d_ok, &StubHostNet, &live).await;
        assert!(scan3.unavailable.is_empty());
        assert!(scan3.rundirs.iter().any(|r| r.name == "px-orphan"
            && r.orphan
            && r.dir == orphan_rundir.to_string_lossy()));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
