//! Exit reprovision planning — pure parts of `vm/egress-reprovision.mjs`
//! (`captureTopology` shape, `topologyFingerprint`, `rebuildTargets`,
//! `reprovisionPlan`, `reprovisionPlanLines`, `estimateOutageSeconds`,
//! `createNetworkArgs`, `planStillValid`).
//!
//! A reprovision rebuilds networks for the **same** proxy ids (only subnets
//! move), so it never changes a slot's exit; it is an explicit operator tool
//! (`scripts/egress-maintenance.mjs`), not part of the vm2d runtime. The
//! destructive orchestrator (`reprovision()` / `rollback()`) is not ported
//! here: it stays a Node ops script until the maintenance package needs it.

use sha2::{Digest as _, Sha256};

use super::NetworkCreate;
use super::residue::{CleanupEntry, Scan, cleanup_plan, is_protected_network, pick_ipv4};
use super::subnet::{Cidr, SubnetAllocator, SubnetError, gateway_of, parse_cidr};

pub use super::shared::DEFAULT_SHARED_PREFIX;

const FIELD: char = '\u{1}';

/// One captured network.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TopoNetwork {
    pub name: String,
    pub subnet: String,
    pub gateway: String,
    pub bridge: String,
    pub masquerade: bool,
    pub vm: String,
    pub proxy: String,
    /// `(container name, ipv4 without prefix)`.
    pub containers: Vec<(String, String)>,
}

/// One captured helper run dir.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TopoEgress {
    pub key: String,
    pub tcp: u32,
    pub dns: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Topology {
    pub networks: Vec<TopoNetwork>,
    pub egress: Vec<TopoEgress>,
    pub complete: bool,
}

/// A network of `captureTopology` from an inspect view.
pub fn topo_network(v: &super::NetworkView) -> TopoNetwork {
    let (subnet, gateway) = pick_ipv4(&v.ipam);
    TopoNetwork {
        name: v.name.clone(),
        subnet,
        gateway,
        bridge: v.bridge.clone(),
        masquerade: v.masquerade == "true",
        vm: v.label_vm.clone(),
        proxy: v.label_proxy.clone(),
        containers: v
            .containers
            .iter()
            .map(|(n, ip)| (n.clone(), ip.split('/').next().unwrap_or("").to_string()))
            .collect(),
    }
}

/// `topologyFingerprint(topology)`: first 32 hex of sha256 over the sorted shape.
pub fn topology_fingerprint(t: &Topology) -> String {
    let mut nets: Vec<String> = t
        .networks
        .iter()
        .map(|n| {
            let mut names: Vec<&str> = n.containers.iter().map(|(c, _)| c.as_str()).collect();
            names.sort_unstable();
            [n.name.as_str(), &n.subnet, &n.bridge, &names.join("|")].join(&FIELD.to_string())
        })
        .collect();
    nets.sort();
    let mut eg: Vec<String> = t
        .egress
        .iter()
        .map(|e| format!("{}{FIELD}{}{FIELD}{}", e.key, e.tcp, e.dns))
        .collect();
    eg.sort();
    nets.extend(eg);
    hex::encode(Sha256::digest(nets.join("\n").as_bytes()))[..32].to_string()
}

/// One network to build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildEntry {
    pub network: String,
    pub subnet: String,
    pub gateway: String,
    pub bridge: String,
    pub masquerade: bool,
    pub shared: bool,
    pub proxy_id: String,
    pub vm_id: String,
    pub containers: Vec<String>,
}

impl BuildEntry {
    /// `createNetworkArgs(entry)`.
    pub fn create(&self) -> NetworkCreate {
        NetworkCreate {
            name: self.network.clone(),
            subnet: Some(self.subnet.clone()),
            gateway: Some(self.gateway.clone()),
            bridge: Some(self.bridge.clone()),
            masquerade: self.masquerade,
            vm_label: Some(self.vm_id.clone()),
        }
    }
}

/// `reprovisionPlan(...)` output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub fingerprint: String,
    pub stop_containers: Vec<String>,
    pub teardown: Vec<CleanupEntry>,
    pub build: Vec<BuildEntry>,
}

/// Where target subnets come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// Fresh subnets from the pool (forward pass).
    Pool,
    /// The snapshot's own subnets (rollback).
    Snapshot,
}

fn proxy_of(n: &TopoNetwork) -> String {
    if !n.proxy.is_empty() {
        n.proxy.clone()
    } else {
        n.name.strip_prefix("kin-eg-").unwrap_or("").to_string()
    }
}

/// `reprovisionPlan({ topology, scan, target, pool, prefix, taken })`. `taken`
/// is `collectTakenSubnets` (live docker + routes) at planning time.
pub fn reprovision_plan(
    topology: &Topology,
    scan: Option<&Scan>,
    target: Target,
    pool: &str,
    prefix: u32,
    taken: &[Cidr],
    reserved: &[Cidr],
) -> Result<Plan, SubnetError> {
    let teardown = scan.map(|s| cleanup_plan(s, false)).unwrap_or_default();
    let mut stop: Vec<String> = Vec::new();
    for n in &topology.networks {
        for (c, _) in &n.containers {
            if !stop.contains(c) {
                stop.push(c.clone());
            }
        }
    }
    let entry = |n: &TopoNetwork, subnet: String| BuildEntry {
        network: n.name.clone(),
        gateway: gateway_of(&subnet),
        subnet,
        bridge: n.bridge.clone(),
        masquerade: n.masquerade,
        shared: is_protected_network(&n.name),
        proxy_id: proxy_of(n),
        vm_id: n.vm.clone(),
        containers: n.containers.iter().map(|(c, _)| c.clone()).collect(),
    };
    let build = match target {
        Target::Snapshot => topology
            .networks
            .iter()
            .map(|n| entry(n, n.subnet.clone()))
            .collect(),
        Target::Pool => {
            let doomed: Vec<Cidr> = topology
                .networks
                .iter()
                .filter_map(|n| parse_cidr(&n.subnet))
                .collect();
            let mut base: Vec<Cidr> = taken
                .iter()
                .filter(|c| {
                    !doomed
                        .iter()
                        .any(|d| d.network == c.network && d.prefix == c.prefix)
                })
                .copied()
                .collect();
            base.extend_from_slice(reserved);
            let mut shared_alloc = SubnetAllocator::new(pool, DEFAULT_SHARED_PREFIX, &base)?;
            let mut out = Vec::new();
            for n in topology
                .networks
                .iter()
                .filter(|n| is_protected_network(&n.name))
            {
                out.push(entry(n, shared_alloc.allocate(&n.name)?));
            }
            let mut vm_taken = base.clone();
            vm_taken.extend(out.iter().filter_map(|b| parse_cidr(&b.subnet)));
            let mut vm_alloc = SubnetAllocator::new(pool, prefix, &vm_taken)?;
            for n in topology
                .networks
                .iter()
                .filter(|n| !is_protected_network(&n.name))
            {
                out.push(entry(n, vm_alloc.allocate(&n.name)?));
            }
            out
        }
    };
    Ok(Plan {
        fingerprint: topology_fingerprint(topology),
        stop_containers: stop,
        teardown,
        build,
    })
}

/// `reprovisionPlanLines(plan)`.
pub fn reprovision_plan_lines(plan: &Plan) -> Vec<String> {
    let mut out: Vec<String> = plan
        .stop_containers
        .iter()
        .map(|c| format!("stop       docker stop {c}"))
        .collect();
    for t in &plan.teardown {
        for s in &t.steps {
            out.push(match t.kind {
                "container" | "network" => format!("teardown   docker {}", s.join(" ")),
                "iptables" => format!("teardown   iptables {}", s.join(" ")),
                "bridge" => format!("teardown   ip {}", s.join(" ")),
                _ => format!("teardown   rm -rf {}", s[0]),
            });
        }
    }
    for b in &plan.build {
        out.push(format!(
            "build      docker network create --subnet {} --gateway {} {}",
            b.subnet, b.gateway, b.network
        ));
    }
    for b in &plan.build {
        for c in &b.containers {
            out.push(format!("start      docker start {c}"));
        }
    }
    out
}

/// `estimateOutageSeconds(plan)` (4 s per container, 1 s per network).
pub fn estimate_outage_seconds(plan: &Plan) -> usize {
    plan.stop_containers.len() * 4 + plan.build.len()
}

/// `planStillValid(plan, topology)`.
pub fn plan_still_valid(plan: &Plan, now: &Topology) -> bool {
    plan.fingerprint == topology_fingerprint(now)
}
