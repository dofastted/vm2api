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
    match docker.network_names().await {
        Ok(names) => {
            let mut views = Vec::new();
            let mut ok = true;
            for n in names.iter().filter(|n| network_owned(n)) {
                match docker.network_inspect(n).await {
                    Ok(Some(v)) => views.push(v),
                    Ok(None) => {}
                    Err(_) => ok = false,
                }
            }
            if !ok {
                scan.unavailable.push("network");
            }
            scan.networks = judge_networks(&views, live);
        }
        Err(_) => scan.unavailable.push("network"),
    }
    match scan_run_dirs(project_root, &scan.networks, live) {
        Some(items) => scan.rundirs = items,
        None => scan.unavailable.push("rundir"),
    }
    match docker.container_rows().await {
        Ok(rows) => scan.containers = judge_containers(&rows, &scan.networks, live),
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
    if !ipt_ok {
        scan.unavailable.push("iptables");
    }
    let r = host.ip(&super::args(&["-o", "link", "show"])).await;
    if r.ok {
        scan.bridges = judge_bridges(&r.stdout, &scan.networks);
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
