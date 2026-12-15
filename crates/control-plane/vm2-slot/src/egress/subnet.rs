//! Egress subnet allocation — port of `vm/subnet-pool.mjs`.
//!
//! Stateless and deterministic: the index is `sha1(id)` modulo the pool size,
//! linearly probed past whatever docker networks and host routes already hold.
//! A rebuilt network therefore lands on its previous subnet (same id → same
//! first choice), which is what keeps an exit's bridge stable.

use sha1::{Digest as _, Sha1};

use super::{EgressDocker, HostNet};
use crate::jscompat_local::json::{JsObject, JsValue};

pub const DEFAULT_SUBNET_POOL: &str = "100.64.0.0/10";
pub const DEFAULT_SUBNET_PREFIX: u32 = 28;
const MAX_PROBE: u64 = 4096;

/// A parsed IPv4 CIDR (`parseCidr`): network address, prefix, size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    pub network: u32,
    pub prefix: u32,
    pub size: u64,
}

fn mask_for(prefix: u32) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    }
}

/// `parseCidr(value)`: `a.b.c.d/n` (1–3 digit octets ≤ 255, n ≤ 32).
pub fn parse_cidr(value: &str) -> Option<Cidr> {
    let v = crate::jscompat_local::json::js_trim(value);
    let (addr, prefix) = v.split_once('/')?;
    if prefix.is_empty() || prefix.len() > 2 || !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let octets: Vec<&str> = addr.split('.').collect();
    if octets.len() != 4
        || !octets
            .iter()
            .all(|o| (1..=3).contains(&o.len()) && o.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let mut a: u32 = 0;
    for o in octets {
        let n: u32 = o.parse().ok()?;
        if n > 255 {
            return None;
        }
        a = (a << 8) | n;
    }
    let prefix: u32 = prefix.parse().ok()?;
    if prefix > 32 {
        return None;
    }
    Some(Cidr {
        network: a & mask_for(prefix),
        prefix,
        size: 1u64 << (32 - prefix),
    })
}

/// `formatIp(addr)`.
pub fn format_ip(addr: u32) -> String {
    let [a, b, c, d] = addr.to_be_bytes();
    format!("{a}.{b}.{c}.{d}")
}

pub fn format_cidr(network: u32, prefix: u32) -> String {
    format!("{}/{prefix}", format_ip(network))
}

/// `gatewayOf(subnet)`: first usable address; `""` for /31, /32 or garbage.
pub fn gateway_of(subnet: &str) -> String {
    match parse_cidr(subnet) {
        Some(c) if c.size >= 4 => format_ip(c.network.wrapping_add(1)),
        _ => String::new(),
    }
}

/// `overlaps(a, b)`.
pub fn overlaps(a: &Cidr, b: &Cidr) -> bool {
    let m = mask_for(a.prefix.min(b.prefix));
    a.network & m == b.network & m
}

/// `subnetAt(pool, prefix, index)`.
pub fn subnet_at(pool: &Cidr, prefix: u32, index: u64) -> u32 {
    let step = 1u64 << (32 - prefix);
    (u64::from(pool.network) + index * step) as u32
}

/// `hashIndex(id, total)`: first 4 bytes of sha1(id) (big endian) mod total.
pub fn hash_index(id: &str, total: u64) -> u64 {
    let d = Sha1::digest(id.as_bytes());
    u64::from(u32::from_be_bytes([d[0], d[1], d[2], d[3]])) % total.max(1)
}

/// `probeIndex(id, total, isTaken, maxProbe)`: `None` when every probed index is taken.
pub fn probe_index(
    id: &str,
    total: u64,
    is_taken: impl Fn(u64) -> bool,
    max_probe: u64,
) -> Option<u64> {
    let base = hash_index(id, total);
    let limit = max_probe.max(1).min(total);
    (0..limit)
        .map(|p| (base + p) % total)
        .find(|i| !is_taken(*i))
}

/// Allocation errors (`subnet_pool_exhausted`, invalid pool/prefix).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SubnetError {
    #[error("subnet_pool_exhausted: {used}/{total} allocated in {pool}")]
    Exhausted {
        used: usize,
        total: u64,
        pool: String,
    },
    #[error("invalid subnet pool: {0}")]
    InvalidPool(String),
    #[error("invalid subnet prefix /{prefix} for pool {pool}")]
    InvalidPrefix { prefix: u32, pool: String },
}

impl SubnetError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Exhausted { .. } => "subnet_pool_exhausted",
            _ => "subnet_pool_invalid",
        }
    }
}

/// `createSubnetAllocator({ pool, prefix, taken, maxProbe })`.
#[derive(Clone, Debug)]
pub struct SubnetAllocator {
    pool: Cidr,
    pub prefix: u32,
    pub total: u64,
    step: u64,
    used: std::collections::BTreeSet<u64>,
    max_probe: u64,
    label: String,
}

impl SubnetAllocator {
    pub fn new(pool: &str, prefix: u32, taken: &[Cidr]) -> Result<Self, SubnetError> {
        Self::with_probe(pool, prefix, taken, MAX_PROBE)
    }

    pub fn with_probe(
        pool: &str,
        prefix: u32,
        taken: &[Cidr],
        max_probe: u64,
    ) -> Result<Self, SubnetError> {
        let p = parse_cidr(pool).ok_or_else(|| SubnetError::InvalidPool(pool.to_string()))?;
        if prefix < p.prefix || prefix > 30 {
            return Err(SubnetError::InvalidPrefix {
                prefix,
                pool: pool.to_string(),
            });
        }
        let mut a = Self {
            pool: p,
            prefix,
            total: 1u64 << (prefix - p.prefix),
            step: 1u64 << (32 - prefix),
            used: Default::default(),
            max_probe,
            label: format_cidr(p.network, p.prefix),
        };
        for c in taken {
            a.mark(c);
        }
        Ok(a)
    }

    fn mark(&mut self, c: &Cidr) {
        if !overlaps(c, &self.pool) {
            return;
        }
        let pool_start = u64::from(self.pool.network);
        let pool_end = pool_start + self.pool.size - 1;
        let start = u64::from(c.network).max(pool_start);
        let end = (u64::from(c.network) + c.size - 1).min(pool_end);
        let first = (start - pool_start) / self.step;
        let last = ((end - pool_start) / self.step).min(self.total - 1);
        for i in first..=last {
            self.used.insert(i);
        }
    }

    pub fn pool_label(&self) -> &str {
        &self.label
    }

    pub fn used(&self) -> usize {
        self.used.len()
    }

    /// `reserve(value)`.
    pub fn reserve(&mut self, value: &str) {
        if let Some(c) = parse_cidr(value) {
            self.mark(&c);
        }
    }

    /// `isTaken(value)`.
    pub fn is_taken(&self, value: &str) -> bool {
        let Some(c) = parse_cidr(value) else {
            return false;
        };
        if !overlaps(&c, &self.pool) {
            return false;
        }
        let start = u64::from(c.network).max(u64::from(self.pool.network));
        self.used
            .contains(&((start - u64::from(self.pool.network)) / self.step))
    }

    /// `allocate(id)`: deterministic subnet for `id`, marked used before returning.
    pub fn allocate(&mut self, id: &str) -> Result<String, SubnetError> {
        let used = &self.used;
        let index = probe_index(id, self.total, |i| used.contains(&i), self.max_probe).ok_or_else(
            || SubnetError::Exhausted {
                used: self.used.len(),
                total: self.total,
                pool: self.label.clone(),
            },
        )?;
        self.used.insert(index);
        Ok(format_cidr(
            subnet_at(&self.pool, self.prefix, index),
            self.prefix,
        ))
    }
}

/// `parseRouteSubnets(text)`: first token of each `ip route` line (bare address = /32).
pub fn parse_route_subnets(text: &str) -> Vec<Cidr> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        let token = line.split_whitespace().next().unwrap_or("");
        if token.is_empty() || token == "default" {
            continue;
        }
        let t = if token.contains('/') {
            token.to_string()
        } else {
            format!("{token}/32")
        };
        if let Some(c) = parse_cidr(&t) {
            out.push(c);
        }
    }
    out
}

/// `collectTakenSubnets({ runDocker, runIp })`: every docker network's IPv4
/// subnets plus host routes. A failed listing contributes nothing (as in Node).
pub async fn collect_taken_subnets<D: EgressDocker, H: HostNet>(docker: &D, host: &H) -> Vec<Cidr> {
    let mut out: Vec<Cidr> = match docker.network_subnets().await {
        Ok(list) => list.iter().filter_map(|s| parse_cidr(s)).collect(),
        Err(_) => Vec::new(),
    };
    let r = host.ip(&super::args(&["route"])).await;
    if r.ok {
        out.extend(parse_route_subnets(&r.stdout));
    }
    out
}

/// `subnetPoolConfig()` from `proxy_pool_config` (`egress_subnet_pool`, `egress_subnet_prefix`).
pub fn subnet_pool_config(config: Option<&JsObject>) -> (String, u32) {
    let fallback = (DEFAULT_SUBNET_POOL.to_string(), DEFAULT_SUBNET_PREFIX);
    let Some(cfg) = config else {
        return fallback;
    };
    let pool = crate::kind::trimmed(cfg.get("egress_subnet_pool"));
    let prefix = crate::proxy_pool::js_number(cfg.get("egress_subnet_prefix"));
    let Some(pc) = parse_cidr(&pool) else {
        return fallback;
    };
    let ok = prefix.fract() == 0.0 && prefix >= f64::from(pc.prefix) && prefix <= 30.0;
    (
        pool,
        if ok {
            prefix as u32
        } else {
            DEFAULT_SUBNET_PREFIX
        },
    )
}

/// For callers that only have a JS value.
pub fn subnet_pool_config_value(config: &JsValue) -> (String, u32) {
    subnet_pool_config(config.as_object())
}
