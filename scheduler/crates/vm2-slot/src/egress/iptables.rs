//! iptables rules of an exit — port of `iptablesPlan` / `sharedIptablesPlan`
//! (`vm/egress.mjs:366-450`) and `applyIptables` / `removeIptables` (:920-955).
//!
//! The rule text is part of the exit contract: a running slot's bridge is
//! steered by exactly these rows, and teardown deletes them by exact match.

use super::HostNet;

/// Inputs of a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanInput<'a> {
    pub chain: &'a str,
    pub bridge: &'a str,
    pub subnet: &'a str,
    pub tcp_port: u32,
    pub dns_port: u32,
}

/// `{ add, del }` argument lists (each without the leading `iptables`).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct IptablesPlan {
    pub add: Vec<Vec<String>>,
    pub del: Vec<Vec<String>>,
}

fn v(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| (*s).to_string()).collect()
}

fn cat(a: &[&str], b: &[String]) -> Vec<String> {
    let mut out = v(a);
    out.extend(b.iter().cloned());
    out
}

/// `iptablesPlan({ chain, bridge, subnet, tcpPort, dnsPort })`.
pub fn iptables_plan(i: &PlanInput<'_>) -> IptablesPlan {
    let tcp = i.tcp_port.to_string();
    let dns = i.dns_port.to_string();
    let (bridge, subnet, chain) = (i.bridge, i.subnet, i.chain);
    let both = format!("{tcp},{dns}");
    let input_rules: [Vec<String>; 2] = [
        v(&[
            "-i",
            bridge,
            "-s",
            subnet,
            "-d",
            subnet,
            "-p",
            "tcp",
            "-m",
            "multiport",
            "--dports",
            &both,
            "-j",
            "ACCEPT",
        ]),
        v(&[
            "-i", bridge, "-s", subnet, "-d", subnet, "-p", "udp", "--dport", &dns, "-j", "ACCEPT",
        ]),
    ];
    let mut add = vec![
        v(&[
            "-t", "filter", "-C", "FORWARD", "-i", bridge, "!", "-d", subnet, "-j", "DROP",
        ]),
        v(&[
            "-t", "filter", "-I", "FORWARD", "1", "-i", bridge, "!", "-d", subnet, "-j", "DROP",
        ]),
        v(&["-t", "nat", "-N", chain]),
        v(&["-t", "nat", "-C", "PREROUTING", "-i", bridge, "-j", chain]),
        v(&["-t", "nat", "-A", "PREROUTING", "-i", bridge, "-j", chain]),
        v(&["-t", "nat", "-F", chain]),
        v(&["-t", "nat", "-A", chain, "-d", subnet, "-j", "RETURN"]),
        v(&[
            "-t",
            "nat",
            "-A",
            chain,
            "-p",
            "tcp",
            "--dport",
            "53",
            "-j",
            "REDIRECT",
            "--to-ports",
            &dns,
        ]),
        v(&[
            "-t",
            "nat",
            "-A",
            chain,
            "-p",
            "udp",
            "--dport",
            "53",
            "-j",
            "REDIRECT",
            "--to-ports",
            &dns,
        ]),
        v(&[
            "-t",
            "nat",
            "-A",
            chain,
            "-p",
            "tcp",
            "-j",
            "REDIRECT",
            "--to-ports",
            &tcp,
        ]),
    ];
    for rule in &input_rules {
        add.push(cat(&["-t", "filter", "-C", "INPUT"], rule));
        add.push(cat(&["-t", "filter", "-I", "INPUT", "1"], rule));
    }
    let mut del = vec![
        v(&["-t", "nat", "-D", "PREROUTING", "-i", bridge, "-j", chain]),
        v(&["-t", "nat", "-F", chain]),
        v(&["-t", "nat", "-X", chain]),
        v(&[
            "-t", "filter", "-D", "FORWARD", "-i", bridge, "!", "-d", subnet, "-j", "DROP",
        ]),
    ];
    for rule in &input_rules {
        del.push(cat(&["-t", "filter", "-D", "INPUT"], rule));
    }
    IptablesPlan { add, del }
}

/// `sharedIptablesPlan(...)`: the per-VM plan plus the bridge-internal isolation drop.
pub fn shared_iptables_plan(i: &PlanInput<'_>) -> IptablesPlan {
    let base = iptables_plan(i);
    let iso = ["-i", i.bridge, "-o", i.bridge, "-j", "DROP"];
    let mut add = vec![
        cat(&["-t", "filter", "-C", "FORWARD"], &v(&iso)),
        cat(&["-t", "filter", "-I", "FORWARD", "1"], &v(&iso)),
    ];
    add.extend(base.add);
    let mut del = base.del;
    del.push(cat(&["-t", "filter", "-D", "FORWARD"], &v(&iso)));
    IptablesPlan { add, del }
}

fn has(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn matches_ci(hay: &str, needles: &[&str]) -> bool {
    let h = hay.to_lowercase();
    needles.iter().any(|n| h.contains(&n.to_lowercase()))
}

/// `applyIptables(plan, runIptables)`: `-N` ignoring "exists"; a `-C` that
/// succeeds skips the next (insert) rule; any other failure that is not
/// "already/exist" stops with the error.
pub async fn apply_iptables<H: HostNet>(plan: &IptablesPlan, run: &H) -> Result<(), String> {
    let add = &plan.add;
    let mut i = 0;
    while i < add.len() {
        let args = &add[i];
        if has(args, "-N") {
            let _ = run.iptables(args).await;
            i += 1;
            continue;
        }
        if has(args, "-C") {
            if run.iptables(args).await.ok {
                i += 1;
            }
            i += 1;
            continue;
        }
        let r = run.iptables(args).await;
        if !r.ok && !matches_ci(&r.stderr, &["already", "exist"]) {
            return Err(if r.stderr.is_empty() {
                format!("iptables {} failed", args.join(" "))
            } else {
                r.stderr
            });
        }
        i += 1;
    }
    Ok(())
}

/// `removeIptables(plan, runIptables)`: every delete, results ignored.
pub async fn remove_iptables<H: HostNet>(plan: &IptablesPlan, run: &H) {
    for args in &plan.del {
        let _ = run.iptables(args).await;
    }
}
