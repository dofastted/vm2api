//! Risk-control helpers for proxy `/24` exclusivity, datacenter ISP tiering,
//! same-`/24` cascade alerting, and legacy `official_full` -> `zero` persona switch guards.

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;

use serde_json::Value;

/// Default minimum account age (in days) treated as a "legacy" account for
/// `official_full` -> `zero` persona switch protection.
pub const LEGACY_ACCOUNT_MIN_AGE_DAYS: i64 = 3;
pub const LEGACY_ACCOUNT_MIN_AGE_MS: i64 = LEGACY_ACCOUNT_MIN_AGE_DAYS * 86_400_000;

/// High-risk datacenter / transit ISP substrings
/// (`geo_isp`, `geo_v6_isp`, `label`, `host`). Matched case-insensitively.
const HIGH_RISK_DC_ISP_PATTERNS: &[(&str, &str)] = &[
    ("cogent", "Cogent Communications"),
    ("dmit", "DMIT Cloud Services"),
    ("zenlayer", "Zenlayer"),
    (
        "global communication network",
        "Global Communication Network",
    ),
    ("oxylabs", "Oxylabs DC"),
    ("dc.oxylabs.io", "Oxylabs DC"),
    ("code200gtt", "CODE200GTT / Oxylabs DC"),
    ("pccw global", "PCCW Global"),
    ("m247", "M247 Datacenter"),
    ("datacamp", "Datacamp Limited"),
    ("choopa", "Vultr / Choopa"),
    ("vultr", "Vultr / Choopa"),
    ("hetzner", "Hetzner"),
    ("digitalocean", "DigitalOcean"),
    ("linode", "Linode / Akamai"),
    ("akamai connected cloud", "Akamai Connected Cloud"),
    ("ovh", "OVHcloud"),
    ("leaseweb", "Leaseweb"),
    ("psychz", "Psychz Networks"),
    ("quadranet", "QuadraNet"),
    ("contabo", "Contabo"),
    ("colocrossing", "ColoCrossing"),
];

/// Known residential / consumer broadband ISP patterns prioritized during allocation.
const RESIDENTIAL_ISP_PATTERNS: &[&str] = &[
    "at&t",
    "att ",
    "comcast",
    "xfinity",
    "verizon",
    "charter",
    "spectrum",
    "t-mobile",
    "cox communications",
    "frontier communications",
    "centurylink",
    "lumen",
    "optimum",
    "altice",
    "rogers",
    "bell canada",
    "telus",
    "ntt communications",
    "softbank",
    "kddi",
    "bt ",
    "virgin media",
    "sky broadband",
    "deutsche telekom",
    "orange ",
    "free sas",
    "telecom italia",
    "telefonica",
    "vodafone",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyIspTier {
    Residential,
    Unknown,
    DatacenterHighRisk,
}

impl ProxyIspTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Residential => "residential",
            Self::Unknown => "unknown",
            Self::DatacenterHighRisk => "datacenter_high_risk",
        }
    }

    /// Lower score is preferred during proxy allocation.
    pub fn alloc_rank(self) -> u8 {
        match self {
            Self::Residential => 0,
            Self::Unknown => 1,
            Self::DatacenterHighRisk => 2,
        }
    }
}

/// Extract the IPv4 `/24` CIDR prefix (e.g. `192.0.2.217` -> `192.0.2.0/24`).
/// Returns `None` for hostnames, IPv6, empty strings, or invalid IPv4 addresses.
pub fn ipv4_slash24(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let ip: Ipv4Addr = s.parse().ok()?;
    let [a, b, c, _] = ip.octets();
    Some(format!("{a}.{b}.{c}.0/24"))
}

/// Extract the effective exit `/24` from a proxy JSON row (`geo_ip` first, then `host`).
pub fn proxy_slash24(proxy: &Value) -> Option<String> {
    for key in ["geo_ip", "host"] {
        if let Some(s) = proxy.get(key).and_then(Value::as_str) {
            if let Some(cidr) = ipv4_slash24(s) {
                return Some(cidr);
            }
        }
    }
    None
}

/// Match a proxy's ISP metadata (`geo_isp`, `geo_asn`, `label`, `host`) against the
/// high-risk datacenter/transit list. Returns the canonical matched label if flagged.
pub fn match_high_risk_datacenter_isp(
    geo_isp: Option<&str>,
    geo_asn: Option<&str>,
    label: Option<&str>,
    host: Option<&str>,
) -> Option<&'static str> {
    for raw in [geo_isp, geo_asn, label, host].into_iter().flatten() {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        for &(needle, canonical) in HIGH_RISK_DC_ISP_PATTERNS {
            if lower.contains(needle) {
                return Some(canonical);
            }
        }
    }
    None
}

/// Returns `true` if the ISP string looks like a consumer/residential broadband carrier.
/// Explicitly excludes entries that match `HIGH_RISK_DC_ISP_PATTERNS` (e.g. "AT&T Hosting").
pub fn is_residential_isp(geo_isp: Option<&str>) -> bool {
    let Some(isp) = geo_isp.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if match_high_risk_datacenter_isp(Some(isp), None, None, None).is_some() {
        return false;
    }
    let lower = isp.to_ascii_lowercase();
    RESIDENTIAL_ISP_PATTERNS
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Classify a proxy row into residential / unknown / datacenter_high_risk.
pub fn classify_proxy_isp_tier(
    geo_isp: Option<&str>,
    geo_asn: Option<&str>,
    label: Option<&str>,
    host: Option<&str>,
) -> (ProxyIspTier, Option<&'static str>) {
    if let Some(matched) = match_high_risk_datacenter_isp(geo_isp, geo_asn, label, host) {
        return (ProxyIspTier::DatacenterHighRisk, Some(matched));
    }
    if is_residential_isp(geo_isp) {
        return (ProxyIspTier::Residential, None);
    }
    (ProxyIspTier::Unknown, None)
}

/// Helper working directly on a serde JSON proxy object (`geo_isp`, `geo_asn`, `label`, `host`).
pub fn classify_proxy_value(proxy: &Value) -> (ProxyIspTier, Option<&'static str>) {
    let get_s = |k: &str| proxy.get(k).and_then(Value::as_str);
    classify_proxy_isp_tier(
        get_s("geo_isp"),
        get_s("geo_asn").or_else(|| get_s("asn")),
        get_s("label"),
        get_s("host"),
    )
}

/// Same-pool `/24` conflict descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubnetConflict {
    pub pool_id: String,
    pub pool_name: String,
    pub subnet: String,
    pub vm_id: String,
    pub peer_vm_id: String,
    pub proxy_id: Option<String>,
    pub peer_proxy_id: Option<String>,
}

/// Find whether `target_subnet` collides with any active peer Claude VM in the same pool.
pub fn find_same_pool_subnet_conflicts(
    pool_id: &str,
    pool_name: &str,
    vm_id: &str,
    target_subnet: &str,
    target_proxy_id: Option<&str>,
    peer_vm_subnets: &[(String, Option<String>, String)], // (peer_vm_id, peer_proxy_id, peer_subnet)
) -> Vec<SubnetConflict> {
    let mut out = Vec::new();
    for (peer_vm_id, peer_proxy_id, peer_subnet) in peer_vm_subnets {
        if peer_vm_id == vm_id {
            continue;
        }
        if peer_subnet == target_subnet {
            out.push(SubnetConflict {
                pool_id: pool_id.to_owned(),
                pool_name: pool_name.to_owned(),
                subnet: target_subnet.to_owned(),
                vm_id: vm_id.to_owned(),
                peer_vm_id: peer_vm_id.clone(),
                proxy_id: target_proxy_id.map(str::to_owned),
                peer_proxy_id: peer_proxy_id.clone(),
            });
        }
    }
    out
}

/// Check an entire pool's active Claude VM member set for duplicate `/24` subnets.
pub fn audit_pool_member_subnets(
    pool_id: &str,
    pool_name: &str,
    vm_subnets: &HashMap<String, (Option<String>, String)>, // vm_id -> (proxy_id, /24)
    active_member_ids: &[String],
) -> Vec<SubnetConflict> {
    let mut by_subnet: HashMap<&str, Vec<(&str, Option<&str>)>> = HashMap::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for vm_id in active_member_ids {
        if !seen.insert(vm_id.as_str()) {
            continue;
        }
        if let Some((proxy_id, subnet)) = vm_subnets.get(vm_id) {
            by_subnet
                .entry(subnet.as_str())
                .or_default()
                .push((vm_id.as_str(), proxy_id.as_deref()));
        }
    }
    let mut conflicts = Vec::new();
    for (subnet, entries) in by_subnet {
        if entries.len() < 2 {
            continue;
        }
        let (first_vm, first_proxy) = entries[0];
        for &(peer_vm, peer_proxy) in &entries[1..] {
            conflicts.push(SubnetConflict {
                pool_id: pool_id.to_owned(),
                pool_name: pool_name.to_owned(),
                subnet: subnet.to_owned(),
                vm_id: peer_vm.to_owned(),
                peer_vm_id: first_vm.to_owned(),
                proxy_id: peer_proxy.map(str::to_owned),
                peer_proxy_id: first_proxy.map(str::to_owned),
            });
        }
    }
    conflicts
}

/// Default minimum distinct A-class banned accounts within 24h on the same `/24` before
/// auto-pausing surviving peers.
pub const SUBNET_CASCADE_DEFAULT_MIN_BANS: usize = 2;

/// Same-`/24` cascade risk alert emitted when a live VM hits real-time `auth_dead`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubnetCascadeAlert {
    pub event_type: &'static str,
    pub severity: &'static str,
    pub dead_vm_id: String,
    pub dead_proxy_id: Option<String>,
    pub subnet: String,
    pub affected_vm_ids: Vec<String>,
    pub auto_paused: bool,
    pub mark_pending_rebind: bool,
}

/// Scan all live Claude VMs sharing the dead VM's `/24` subnet and construct a cascade alert.
/// Returns `None` if no surviving peers share the `/24`.
pub fn build_subnet_cascade_alert(
    dead_vm_id: &str,
    dead_proxy_id: Option<&str>,
    dead_subnet: &str,
    live_peers: &[(String, String)], // (vm_id, /24)
    auto_pause: bool,
) -> Option<SubnetCascadeAlert> {
    let mut affected: Vec<String> = live_peers
        .iter()
        .filter(|(vm_id, subnet)| vm_id != dead_vm_id && subnet == dead_subnet)
        .map(|(vm_id, _)| vm_id.clone())
        .collect();
    affected.sort();
    affected.dedup();
    if affected.is_empty() {
        return None;
    }
    Some(SubnetCascadeAlert {
        event_type: "subnet_cascade_risk",
        severity: "critical",
        dead_vm_id: dead_vm_id.to_owned(),
        dead_proxy_id: dead_proxy_id.map(str::to_owned),
        subnet: dead_subnet.to_owned(),
        affected_vm_ids: affected,
        auto_paused: auto_pause,
        mark_pending_rebind: auto_pause,
    })
}

/// Policy-gated wrapper over [`build_subnet_cascade_alert`]: only sets `auto_paused = true` when
/// `distinct_bans_24h >= min_bans_in_24h` (typically 2), `dry_run` is false, and the platform
/// `FleetBreaker` has not tripped.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_subnet_cascade_alert(
    dead_vm_id: &str,
    dead_proxy_id: Option<&str>,
    dead_subnet: &str,
    live_peers: &[(String, String)],
    distinct_bans_24h: usize,
    min_bans_in_24h: usize,
    dry_run: bool,
    fleet_breaker_tripped: bool,
) -> Option<SubnetCascadeAlert> {
    let threshold = min_bans_in_24h.max(1);
    let auto_pause = !dry_run && !fleet_breaker_tripped && distinct_bans_24h >= threshold;
    build_subnet_cascade_alert(
        dead_vm_id,
        dead_proxy_id,
        dead_subnet,
        live_peers,
        auto_pause,
    )
}

/// Guard outcome when switching a legacy `official_full` account to `zero` / `zero_inject`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyPersonaSwitchCheck {
    pub vm_id: String,
    pub age_days: Option<i64>,
    pub previous_persona: String,
    pub target_persona: String,
    pub blocked: bool,
    pub confirmed_override: bool,
    pub message: String,
}

/// Evaluates whether moving a VM to `zero` / `zero_inject` crosses the legacy-account guardrail.
///
/// Legacy threshold: account age >= `LEGACY_ACCOUNT_MIN_AGE_DAYS` (3 days) and previously
/// running under an official preset (`official`, `official_full`, `official_303`, or inherited
/// `official_full`). Returns `Some(check)` whenever the guard triggers (either blocked or
/// explicitly confirmed override so callers can log/warn).
pub fn check_legacy_persona_zero_switch(
    vm_id: &str,
    created_at_ms: Option<i64>,
    now_ms: i64,
    previous_persona: &str,
    target_is_zero: bool,
    confirmed: bool,
) -> Option<LegacyPersonaSwitchCheck> {
    if !target_is_zero {
        return None;
    }
    let prev = previous_persona.trim().to_ascii_lowercase();
    let prev_is_official = prev.is_empty()
        || matches!(
            prev.as_str(),
            "official" | "official_full" | "official_303" | "inherit_global"
        );
    if !prev_is_official {
        return None;
    }
    let created = created_at_ms?;
    let age_ms = now_ms.saturating_sub(created);
    if age_ms < LEGACY_ACCOUNT_MIN_AGE_MS {
        return None;
    }
    let age_days = age_ms / 86_400_000;
    let display_prev = if prev.is_empty() {
        "official_full"
    } else {
        prev.as_str()
    };
    Some(LegacyPersonaSwitchCheck {
        vm_id: vm_id.to_owned(),
        age_days: Some(age_days),
        previous_persona: display_prev.to_owned(),
        target_persona: "zero".to_owned(),
        blocked: !confirmed,
        confirmed_override: confirmed,
        message: if confirmed {
            format!(
                "已二次确认：存量老号 {vm_id}（号龄约 {age_days} 天，原人设 {display_prev}）正在切入 zero（零注入），历史数据显示老号跨人设切池死亡率极高（7/7）"
            )
        } else {
            format!(
                "已阻断高危操作：存量老号 {vm_id}（号龄约 {age_days} 天，原人设 {display_prev}）禁止直接切入 zero（零注入）。历史 7/7 老号跨人设切池全部死亡。若确需执行，请显式传入 confirm_legacy_persona_switch: true 二次确认。"
            )
        },
    })
}

/// Parse an RFC3339 / ISO-8601 timestamp string or epoch ms number into epoch ms.
pub fn parse_timestamp_ms(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if let Some(n) = v.as_i64() {
        return (n > 0).then_some(n);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f > 0.0 {
            return Some(f as i64);
        }
    }
    let s = v.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    crate::lifecycle::parse_iso_ms(s).or_else(|| s.parse::<i64>().ok().filter(|&n| n > 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ipv4_slash24_extracts_valid_prefix_only() {
        assert_eq!(ipv4_slash24("192.0.2.217").as_deref(), Some("192.0.2.0/24"));
        assert_eq!(ipv4_slash24("192.0.2.218").as_deref(), Some("192.0.2.0/24"));
        assert_eq!(
            ipv4_slash24("198.51.100.132").as_deref(),
            Some("198.51.100.0/24")
        );
        assert_eq!(ipv4_slash24("dc.oxylabs.io"), None);
        assert_eq!(ipv4_slash24("2001:db8::1"), None);
        assert_eq!(ipv4_slash24(""), None);
    }

    #[test]
    fn classifies_high_risk_datacenter_vs_residential_isps() {
        for (isp, label, host, expected) in [
            (
                Some("Cogent Communications"),
                None,
                None,
                "Cogent Communications",
            ),
            (
                Some("DMIT Cloud Services"),
                None,
                None,
                "DMIT Cloud Services",
            ),
            (Some("Zenlayer Inc"), None, None, "Zenlayer"),
            (
                Some("Global Communication Network"),
                None,
                None,
                "Global Communication Network",
            ),
            (
                Some("CODE200GTT"),
                None,
                Some("dc.oxylabs.io"),
                "CODE200GTT / Oxylabs DC",
            ),
            (Some("PCCW Global"), None, None, "PCCW Global"),
        ] {
            let (tier, matched) = classify_proxy_isp_tier(isp, None, label, host);
            assert_eq!(tier, ProxyIspTier::DatacenterHighRisk, "for {isp:?}");
            assert_eq!(matched, Some(expected));
        }

        let (att_tier, att_match) =
            classify_proxy_isp_tier(Some("AT&T Enterprises, LLC"), None, None, None);
        assert_eq!(att_tier, ProxyIspTier::Residential);
        assert_eq!(att_match, None);

        let (unk_tier, _) = classify_proxy_isp_tier(Some("Some Local Fiber LLC"), None, None, None);
        assert_eq!(unk_tier, ProxyIspTier::Unknown);

        assert!(
            ProxyIspTier::Residential.alloc_rank() < ProxyIspTier::Unknown.alloc_rank()
                && ProxyIspTier::Unknown.alloc_rank()
                    < ProxyIspTier::DatacenterHighRisk.alloc_rank()
        );
    }

    #[test]
    fn detects_same_pool_subnet_conflicts_and_audits_pool() {
        let peers = vec![
            (
                "cf-0001".to_owned(),
                Some("px-a1".to_owned()),
                "192.0.2.0/24".to_owned(),
            ),
            (
                "cf-other".to_owned(),
                Some("px-att".to_owned()),
                "198.18.0.0/24".to_owned(),
            ),
        ];
        let conflicts = find_same_pool_subnet_conflicts(
            "pool_zero",
            "零注入池",
            "cf-0002",
            "192.0.2.0/24",
            Some("px-a2"),
            &peers,
        );
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].peer_vm_id, "cf-0001");
        assert_eq!(conflicts[0].subnet, "192.0.2.0/24");

        // Self-binding the same VM does not conflict with itself.
        let self_check = find_same_pool_subnet_conflicts(
            "pool_zero",
            "零注入池",
            "cf-0001",
            "192.0.2.0/24",
            Some("px-a1"),
            &peers,
        );
        assert!(self_check.is_empty());

        let mut map = HashMap::new();
        map.insert(
            "cf-0003".to_owned(),
            (Some("px-b1".to_owned()), "198.51.100.0/24".to_owned()),
        );
        map.insert(
            "cf-0004".to_owned(),
            (Some("px-b2".to_owned()), "198.51.100.0/24".to_owned()),
        );
        let audit = audit_pool_member_subnets(
            "pool_zero",
            "零注入池",
            &map,
            &["cf-0003".to_owned(), "cf-0004".to_owned()],
        );
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].subnet, "198.51.100.0/24");
    }

    #[test]
    fn builds_subnet_cascade_alert_for_surviving_peers() {
        let peers = vec![
            ("cf-0001".to_owned(), "192.0.2.0/24".to_owned()),
            ("cf-0002".to_owned(), "192.0.2.0/24".to_owned()),
            ("cf-safe".to_owned(), "198.18.0.0/24".to_owned()),
        ];
        let alert =
            build_subnet_cascade_alert("cf-0001", Some("px-a1"), "192.0.2.0/24", &peers, true)
                .expect("should emit cascade alert");
        assert_eq!(alert.event_type, "subnet_cascade_risk");
        assert_eq!(alert.severity, "critical");
        assert_eq!(alert.affected_vm_ids, vec!["cf-0002".to_owned()]);
        assert!(alert.auto_paused);
        assert!(alert.mark_pending_rebind);

        assert!(
            build_subnet_cascade_alert("cf-safe", None, "198.18.0.0/24", &peers, false).is_none()
        );

        // Policy-gated evaluation: requires >=2 bans in 24h, not dry_run, and FleetBreaker clear.
        let single_ban = evaluate_subnet_cascade_alert(
            "cf-0001",
            Some("px-a1"),
            "192.0.2.0/24",
            &peers,
            1,
            SUBNET_CASCADE_DEFAULT_MIN_BANS,
            false,
            false,
        )
        .expect("single ban still emits alert");
        assert!(!single_ban.auto_paused);

        let breaker_suppressed = evaluate_subnet_cascade_alert(
            "cf-0001",
            Some("px-a1"),
            "192.0.2.0/24",
            &peers,
            2,
            SUBNET_CASCADE_DEFAULT_MIN_BANS,
            false,
            true,
        )
        .expect("breaker-suppressed alert still emitted");
        assert!(!breaker_suppressed.auto_paused);

        let dry_run_alert = evaluate_subnet_cascade_alert(
            "cf-0001",
            Some("px-a1"),
            "192.0.2.0/24",
            &peers,
            2,
            SUBNET_CASCADE_DEFAULT_MIN_BANS,
            true,
            false,
        )
        .expect("dry_run alert still emitted");
        assert!(!dry_run_alert.auto_paused);

        let enforced = evaluate_subnet_cascade_alert(
            "cf-0001",
            Some("px-a1"),
            "192.0.2.0/24",
            &peers,
            2,
            SUBNET_CASCADE_DEFAULT_MIN_BANS,
            false,
            false,
        )
        .expect("enforced alert emitted");
        assert!(enforced.auto_paused);
    }

    #[test]
    fn blocks_legacy_official_account_switching_to_zero_without_confirmation() {
        let now_ms = 1_766_520_000_000_i64;
        let old_created = Some(now_ms - 10 * 86_400_000);
        let fresh_created = Some(now_ms - 2 * 3_600_000);

        let blocked = check_legacy_persona_zero_switch(
            "cf-old",
            old_created,
            now_ms,
            "official_full",
            true,
            false,
        )
        .expect("old official -> zero must trigger guard");
        assert!(blocked.blocked);
        assert!(!blocked.confirmed_override);
        assert_eq!(blocked.age_days, Some(10));

        let confirmed = check_legacy_persona_zero_switch(
            "cf-old",
            old_created,
            now_ms,
            "official_full",
            true,
            true,
        )
        .expect("confirmed override should still surface warning");
        assert!(!confirmed.blocked);
        assert!(confirmed.confirmed_override);

        // Fresh account (<3 days) is allowed.
        assert!(
            check_legacy_persona_zero_switch(
                "cf-new",
                fresh_created,
                now_ms,
                "official_full",
                true,
                false,
            )
            .is_none()
        );

        // Already-zero account stays allowed.
        assert!(
            check_legacy_persona_zero_switch("cf-zero", old_created, now_ms, "zero", true, false)
                .is_none()
        );

        // Switching to official_full is allowed.
        assert!(
            check_legacy_persona_zero_switch(
                "cf-old",
                old_created,
                now_ms,
                "official_full",
                false,
                false,
            )
            .is_none()
        );

        // Timestamp helper (2026-12-14T03:30:00Z)
        assert_eq!(
            parse_timestamp_ms(Some(&json!("2026-12-14T03:30:00Z"))),
            Some(1_797_219_000_000)
        );
    }
}
