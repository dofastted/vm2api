use crate::dialer::{ProxyDialer, find_crlfcrlf};
use crate::error::ProxyError;
use crate::events::ProxyMetrics;
use compact_str::CompactString;
use parking_lot::Mutex;
use rustls_pki_types::ServerName;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;
use tokio_rustls::TlsConnector;
use url::Url;

pub const DNS_TYPE_A: u16 = 1;
pub const DNS_TYPE_CNAME: u16 = 5;
pub const DNS_TYPE_SOA: u16 = 6;
pub const DNS_TYPE_AAAA: u16 = 28;
pub const DNS_TYPE_OPT: u16 = 41;
pub const DNS_TYPE_ALL: u16 = 255;

pub const DNS_RCODE_NOERROR: u8 = 0;
pub const DNS_RCODE_FORMERR: u8 = 1;
pub const DNS_RCODE_SERVFAIL: u8 = 2;
pub const DNS_RCODE_NXDOMAIN: u8 = 3;

/// TTL clamping constants (exact parity with Go `worker/internal/egress/dns_cache.go`).
pub const DNS_CACHE_MAX_FRESH_MS: u64 = 10 * 60 * 1000;
pub const DNS_CACHE_STALE_FOR_MS: u64 = 60 * 60 * 1000;
pub const DNS_CACHE_STALE_TTL_SEC: u32 = 30;
pub const DNS_CACHE_MAX_NEGATIVE_MS: u64 = 60 * 1000;
pub const DNS_REFRESH_TIMEOUT_MS: u64 = 15_000;

/// Per-exit `domain_forward` association bounds (parity with Go `domain_forward.go`).
pub const DOMAIN_ASSOC_FLOOR_MS: u64 = 5 * 1000;
pub const DOMAIN_ASSOC_CAP_MS: u64 = 60 * 60 * 1000;

const MAX_NAME_JUMPS: usize = 32;
const MAX_DNS_WIRE_BYTES: usize = 65_535;
const MAX_DOH_REDIRECTS: usize = 10;

#[derive(Clone, Copy, Debug)]
pub struct DnsHeader {
    pub id: u16,
    pub qr: bool,
    pub opcode: u8,
    pub tc: bool,
    pub rd: bool,
    pub ra: bool,
    pub ad: bool,
    pub cd: bool,
    pub rcode: u8,
    pub qdcount: u16,
    pub ancount: u16,
    pub nscount: u16,
    pub arcount: u16,
}

#[derive(Clone, Debug)]
pub struct DnsQuestion {
    pub name_lower: String,
    pub qtype: u16,
    pub qclass: u16,
    pub wire_start: usize,
    pub wire_end: usize,
    pub name_wire_end: usize,
}

#[derive(Clone, Debug)]
pub struct DnsRecordMeta {
    pub owner_lower: String,
    pub rtype: u16,
    pub rclass: u16,
    pub ttl: u32,
    pub ttl_offset: usize,
    pub rdata_start: usize,
    pub rdata_len: usize,
}

#[derive(Clone, Debug)]
pub struct ParsedDnsMessage {
    pub header: DnsHeader,
    pub questions: Vec<DnsQuestion>,
    pub answers: Vec<DnsRecordMeta>,
    pub authorities: Vec<DnsRecordMeta>,
    pub additionals: Vec<DnsRecordMeta>,
}

/// Safe RFC 1035 wire parser with pointer-loop and bounds protection.
pub fn parse_dns_message(pkt: &[u8]) -> Result<ParsedDnsMessage, ProxyError> {
    if pkt.len() < 12 {
        return Err(ProxyError::Dns(format!(
            "DNS packet too short: {} bytes",
            pkt.len()
        )));
    }
    let id = u16::from_be_bytes([pkt[0], pkt[1]]);
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    let header = DnsHeader {
        id,
        qr: (flags & 0x8000) != 0,
        opcode: ((flags >> 11) & 0x0f) as u8,
        tc: (flags & 0x0200) != 0,
        rd: (flags & 0x0100) != 0,
        ra: (flags & 0x0080) != 0,
        ad: (flags & 0x0020) != 0,
        cd: (flags & 0x0010) != 0,
        rcode: (flags & 0x000f) as u8,
        qdcount: u16::from_be_bytes([pkt[4], pkt[5]]),
        ancount: u16::from_be_bytes([pkt[6], pkt[7]]),
        nscount: u16::from_be_bytes([pkt[8], pkt[9]]),
        arcount: u16::from_be_bytes([pkt[10], pkt[11]]),
    };

    let mut off = 12usize;
    let mut questions = Vec::with_capacity(usize::from(header.qdcount).min(16));
    for _ in 0..header.qdcount {
        let wire_start = off;
        let (name_lower, after_name) = decode_dns_name(pkt, off)?;
        if after_name + 4 > pkt.len() {
            return Err(ProxyError::Dns("truncated DNS question".to_owned()));
        }
        let qtype = u16::from_be_bytes([pkt[after_name], pkt[after_name + 1]]);
        let qclass = u16::from_be_bytes([pkt[after_name + 2], pkt[after_name + 3]]);
        off = after_name + 4;
        questions.push(DnsQuestion {
            name_lower,
            qtype,
            qclass,
            wire_start,
            wire_end: off,
            name_wire_end: after_name,
        });
    }

    let parse_rrs = |count: u16, cursor: &mut usize| -> Result<Vec<DnsRecordMeta>, ProxyError> {
        let mut out = Vec::with_capacity(usize::from(count).min(32));
        for _ in 0..count {
            let (owner_lower, after_name) = decode_dns_name(pkt, *cursor)?;
            if after_name + 10 > pkt.len() {
                return Err(ProxyError::Dns("truncated DNS resource record".to_owned()));
            }
            let rtype = u16::from_be_bytes([pkt[after_name], pkt[after_name + 1]]);
            let rclass = u16::from_be_bytes([pkt[after_name + 2], pkt[after_name + 3]]);
            let ttl_offset = after_name + 4;
            let ttl = u32::from_be_bytes([
                pkt[ttl_offset],
                pkt[ttl_offset + 1],
                pkt[ttl_offset + 2],
                pkt[ttl_offset + 3],
            ]);
            let rdata_len = usize::from(u16::from_be_bytes([
                pkt[after_name + 8],
                pkt[after_name + 9],
            ]));
            let rdata_start = after_name + 10;
            if rdata_start + rdata_len > pkt.len() {
                return Err(ProxyError::Dns("truncated DNS rdata".to_owned()));
            }
            *cursor = rdata_start + rdata_len;
            out.push(DnsRecordMeta {
                owner_lower,
                rtype,
                rclass,
                ttl,
                ttl_offset,
                rdata_start,
                rdata_len,
            });
        }
        Ok(out)
    };

    let answers = parse_rrs(header.ancount, &mut off)?;
    let authorities = parse_rrs(header.nscount, &mut off)?;
    let additionals = parse_rrs(header.arcount, &mut off)?;

    Ok(ParsedDnsMessage {
        header,
        questions,
        answers,
        authorities,
        additionals,
    })
}

/// Decode a compressed or uncompressed DNS name into lowercase FQDN with trailing `.` (or `.` for root).
pub fn decode_dns_name(pkt: &[u8], start: usize) -> Result<(String, usize), ProxyError> {
    let mut labels = String::new();
    let mut pos = start;
    let mut next_after_name = None;
    let mut jumps = 0usize;

    loop {
        if pos >= pkt.len() {
            return Err(ProxyError::Dns("DNS name out of bounds".to_owned()));
        }
        let len = pkt[pos];
        if len == 0 {
            if next_after_name.is_none() {
                next_after_name = Some(pos + 1);
            }
            break;
        }
        match len & 0xc0 {
            0x00 => {
                let l = usize::from(len);
                pos += 1;
                if pos + l > pkt.len() {
                    return Err(ProxyError::Dns("DNS label out of bounds".to_owned()));
                }
                if labels.len() + l + 1 > 255 {
                    return Err(ProxyError::Dns("DNS name exceeds 255 bytes".to_owned()));
                }
                for &b in &pkt[pos..pos + l] {
                    labels.push(char::from(b.to_ascii_lowercase()));
                }
                labels.push('.');
                pos += l;
            }
            0xc0 => {
                if pos + 1 >= pkt.len() {
                    return Err(ProxyError::Dns("truncated DNS pointer".to_owned()));
                }
                jumps += 1;
                if jumps > MAX_NAME_JUMPS {
                    return Err(ProxyError::Dns("DNS pointer loop detected".to_owned()));
                }
                let ptr = (usize::from(len & 0x3f) << 8) | usize::from(pkt[pos + 1]);
                if ptr >= pkt.len() {
                    return Err(ProxyError::Dns("DNS pointer out of bounds".to_owned()));
                }
                if next_after_name.is_none() {
                    next_after_name = Some(pos + 2);
                }
                pos = ptr;
            }
            _ => {
                return Err(ProxyError::Dns(format!(
                    "invalid DNS label type byte 0x{len:02x}"
                )));
            }
        }
    }

    if labels.is_empty() {
        labels.push('.');
    }
    Ok((labels, next_after_name.unwrap_or(pos + 1)))
}

/// Encode an uncompressed DNS domain name onto `out`.
pub fn encode_dns_name(name: &str, out: &mut Vec<u8>) -> Result<(), ProxyError> {
    let trimmed = name.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        out.push(0);
        return Ok(());
    }
    let mut total = 1usize;
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(ProxyError::Dns(format!("invalid DNS label in {name:?}")));
        }
        total += 1 + label.len();
        if total > 255 {
            return Err(ProxyError::Dns(format!("DNS name too long: {name:?}")));
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    Ok(())
}

/// Build a `SERVFAIL` response mirroring header ID, OpCode, RD, and Questions.
pub fn build_servfail(query: &[u8]) -> Option<Vec<u8>> {
    let parsed = parse_dns_message(query).ok()?;
    let mut out = Vec::with_capacity(query.len().min(512));
    out.extend_from_slice(&parsed.header.id.to_be_bytes());
    let mut flags: u16 = 0x8000 // QR = 1
        | (u16::from(parsed.header.opcode & 0x0f) << 11)
        | 0x0080 // RA = 1
        | u16::from(DNS_RCODE_SERVFAIL);
    if parsed.header.rd {
        flags |= 0x0100;
    }
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&(parsed.questions.len() as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    for q in &parsed.questions {
        // Re-encode uncompressed name in case question used compression pointers.
        if encode_dns_name(&q.name_lower, &mut out).is_err() {
            return None;
        }
        out.extend_from_slice(&q.qtype.to_be_bytes());
        out.extend_from_slice(&q.qclass.to_be_bytes());
    }
    Some(out)
}

/// Evaluate `dns_empty_types` override (exact parity with Go `server.go:739-767`).
/// - All questions in `empty_types` -> `NOERROR` empty reply (`AD=0`, `RA=1`, preserving `RD`/`CD`).
/// - Mixed questions (some in `empty_types`, some not) -> `FORMERR` empty reply so no overridden
///   type leaks upstream.
pub fn maybe_empty_type_override(
    query: &[u8],
    empty_types: &[u16],
) -> Result<Option<Vec<u8>>, ProxyError> {
    if empty_types.is_empty() {
        return Ok(None);
    }
    let parsed = parse_dns_message(query)
        .map_err(|e| ProxyError::Dns(format!("decode DNS query for override: {e}")))?;
    if parsed.header.qr || parsed.header.opcode != 0 || parsed.questions.is_empty() {
        return Err(ProxyError::Dns(
            "DNS override requires a standard query with questions".to_owned(),
        ));
    }
    let blocked = parsed
        .questions
        .iter()
        .filter(|q| empty_types.contains(&q.qtype))
        .count();
    if blocked == 0 {
        return Ok(None);
    }
    let rcode = if blocked == parsed.questions.len() {
        DNS_RCODE_NOERROR
    } else {
        DNS_RCODE_FORMERR
    };
    let mut flags: u16 = 0x8000 | 0x0080 | u16::from(rcode); // QR=1, RA=1, AD=0
    if parsed.header.rd {
        flags |= 0x0100;
    }
    if parsed.header.cd {
        flags |= 0x0010;
    }
    let mut out = Vec::with_capacity(query.len().min(512));
    out.extend_from_slice(&parsed.header.id.to_be_bytes());
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&(parsed.questions.len() as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    // Copy raw question bytes when safe (single/uncompressed questions preserve caller casing).
    for q in &parsed.questions {
        if has_pointer(&query[q.wire_start..q.name_wire_end]) {
            encode_dns_name(&q.name_lower, &mut out)?;
            out.extend_from_slice(&q.qtype.to_be_bytes());
            out.extend_from_slice(&q.qclass.to_be_bytes());
        } else {
            out.extend_from_slice(&query[q.wire_start..q.wire_end]);
        }
    }
    Ok(Some(out))
}

fn has_pointer(name_wire: &[u8]) -> bool {
    let mut i = 0usize;
    while i < name_wire.len() {
        let b = name_wire[i];
        if b == 0 {
            return false;
        }
        if (b & 0xc0) == 0xc0 {
            return true;
        }
        i += 1 + usize::from(b);
    }
    false
}

/// Cache and cold-miss singleflight key inside one `ExitState`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DnsCacheKey {
    pub name_lower: CompactString,
    pub qtype: u16,
    pub qclass: u16,
    pub rd: bool,
    pub cd: bool,
    pub ad: bool,
    pub opt: bool,
    pub opt_size: u16,
    pub opt_flags: u32,
}

/// Extract cache key for a plain single-question standard query (parity with Go `dnsQueryKey`).
pub fn extract_query_key(query: &[u8]) -> Option<(ParsedDnsMessage, DnsCacheKey)> {
    let parsed = parse_dns_message(query).ok()?;
    if parsed.header.qr
        || parsed.header.opcode != 0
        || parsed.questions.len() != 1
        || !parsed.answers.is_empty()
        || !parsed.authorities.is_empty()
    {
        return None;
    }
    let q = &parsed.questions[0];
    let mut key = DnsCacheKey {
        name_lower: CompactString::from(q.name_lower.as_str()),
        qtype: q.qtype,
        qclass: q.qclass,
        rd: parsed.header.rd,
        cd: parsed.header.cd,
        ad: parsed.header.ad,
        opt: false,
        opt_size: 0,
        opt_flags: 0,
    };
    for add in &parsed.additionals {
        if add.rtype != DNS_TYPE_OPT || key.opt || add.rdata_len != 0 {
            return None;
        }
        key.opt = true;
        key.opt_size = add.rclass;
        key.opt_flags = add.ttl;
    }
    Some((parsed, key))
}

/// Stamp caller query ID and RD bit onto a DNS reply packet (and copy question casing if same length).
pub fn restamp_reply_for_query(
    reply: &[u8],
    query: &[u8],
    parsed_query: &ParsedDnsMessage,
) -> Vec<u8> {
    let mut out = reply.to_vec();
    if out.len() < 12 {
        return out;
    }
    out[0..2].copy_from_slice(&parsed_query.header.id.to_be_bytes());
    if parsed_query.header.rd {
        out[2] |= 0x01;
    } else {
        out[2] &= !0x01;
    }
    if let (Some(qq), Ok(pr)) = (parsed_query.questions.first(), parse_dns_message(&out)) {
        if let Some(rq) = pr.questions.first() {
            let q_slice = &query[qq.wire_start..qq.name_wire_end];
            let r_len = rq.name_wire_end - rq.wire_start;
            if q_slice.len() == r_len && !has_pointer(q_slice) {
                out[rq.wire_start..rq.name_wire_end].copy_from_slice(q_slice);
            }
        }
    }
    out
}

#[derive(Clone)]
struct CachedReply {
    wire: Vec<u8>,
    /// `(ttl_offset, original_ttl)` for every non-OPT RR so TTL clamping is O(rr_count)
    /// without re-serializing arbitrary record types.
    ttl_slots: Vec<(usize, u32)>,
    expires_ms: u64,
    stale_until_ms: u64,
    refreshing: bool,
    last_used_tick: u64,
}

struct LruCacheInner {
    max_entries: usize,
    tick: u64,
    entries: HashMap<DnsCacheKey, CachedReply>,
}

/// Per-exit bounded LRU DNS cache coordinated with a node-global entry cap.
/// **Never calls `clear()`** — strictly evicts expired entries first, then the single
/// least-recently-used entry.
pub struct DnsCache {
    inner: Mutex<LruCacheInner>,
    global_count: Arc<AtomicUsize>,
    global_max: usize,
}

impl DnsCache {
    pub fn new(max_entries: usize, global_count: Arc<AtomicUsize>, global_max: usize) -> Self {
        Self {
            inner: Mutex::new(LruCacheInner {
                max_entries: max_entries.max(1),
                tick: 0,
                entries: HashMap::new(),
            }),
            global_count,
            global_max: global_max.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Look up a cached reply. Returns `(wire_reply, is_stale)`.
    pub fn lookup(
        &self,
        key: &DnsCacheKey,
        query: &[u8],
        parsed_query: &ParsedDnsMessage,
        now_ms: u64,
    ) -> Option<(Vec<u8>, bool)> {
        let mut inner = self.inner.lock();
        inner.tick = inner.tick.wrapping_add(1);
        let tick = inner.tick;

        let expired = inner
            .entries
            .get(key)
            .is_some_and(|e| now_ms >= e.stale_until_ms);
        if expired {
            if inner.entries.remove(key).is_some() {
                self.global_count.fetch_sub(1, Ordering::Relaxed);
            }
            return None;
        }

        let entry = inner.entries.get_mut(key)?;
        entry.last_used_tick = tick;

        let (ttl, stale) = if now_ms < entry.expires_ms {
            let rem_sec = ((entry.expires_ms - now_ms) / 1000) as u32;
            (rem_sec.max(1), false)
        } else {
            (DNS_CACHE_STALE_TTL_SEC, true)
        };

        let mut wire = entry.wire.clone();
        let slots = entry.ttl_slots.clone();
        drop(inner);

        for (off, orig_ttl) in slots {
            let stamped = orig_ttl.min(ttl);
            if off + 4 <= wire.len() {
                wire[off..off + 4].copy_from_slice(&stamped.to_be_bytes());
            }
        }
        let wire = restamp_reply_for_query(&wire, query, parsed_query);
        Some((wire, stale))
    }

    pub fn begin_refresh(&self, key: &DnsCacheKey) -> bool {
        let mut inner = self.inner.lock();
        match inner.entries.get_mut(key) {
            Some(entry) if !entry.refreshing => {
                entry.refreshing = true;
                true
            }
            _ => false,
        }
    }

    pub fn end_refresh(&self, key: &DnsCacheKey) {
        let mut inner = self.inner.lock();
        if let Some(entry) = inner.entries.get_mut(key) {
            entry.refreshing = false;
        }
    }

    /// Store a validated upstream response if cacheable. Returns number of evictions performed.
    pub fn store(&self, key: DnsCacheKey, query_id: u16, reply: &[u8], now_ms: u64) -> u64 {
        let Ok(parsed) = parse_dns_message(reply) else {
            return 0;
        };
        if !parsed.header.qr
            || parsed.header.tc
            || parsed.header.opcode != 0
            || parsed.header.id != query_id
            || parsed.questions.len() != 1
        {
            return 0;
        }
        let q = &parsed.questions[0];
        if q.name_lower != key.name_lower.as_str() || q.qtype != key.qtype || q.qclass != key.qclass
        {
            return 0;
        }

        let (fresh_ms, stale_for_ms) =
            if parsed.header.rcode == DNS_RCODE_NOERROR && !parsed.answers.is_empty() {
                let Some(ttl) = min_rr_ttl(&parsed.answers) else {
                    return 0;
                };
                if ttl == 0 {
                    return 0;
                }
                let raw = u64::from(ttl).saturating_mul(1000);
                (raw.min(DNS_CACHE_MAX_FRESH_MS), DNS_CACHE_STALE_FOR_MS)
            } else if parsed.header.rcode == DNS_RCODE_NOERROR
                || parsed.header.rcode == DNS_RCODE_NXDOMAIN
            {
                let Some(ttl) = negative_soa_ttl(reply, &parsed.authorities) else {
                    return 0;
                };
                if ttl == 0 {
                    return 0;
                }
                let raw = u64::from(ttl).saturating_mul(1000);
                (raw.min(DNS_CACHE_MAX_NEGATIVE_MS), 0)
            } else {
                return 0;
            };

        let mut ttl_slots = Vec::with_capacity(
            parsed.answers.len() + parsed.authorities.len() + parsed.additionals.len(),
        );
        for rr in parsed
            .answers
            .iter()
            .chain(parsed.authorities.iter())
            .chain(parsed.additionals.iter())
        {
            if rr.rtype != DNS_TYPE_OPT {
                ttl_slots.push((rr.ttl_offset, rr.ttl));
            }
        }

        let mut inner = self.inner.lock();
        inner.tick = inner.tick.wrapping_add(1);
        let tick = inner.tick;
        let entry = CachedReply {
            wire: reply.to_vec(),
            ttl_slots,
            expires_ms: now_ms.saturating_add(fresh_ms),
            stale_until_ms: now_ms.saturating_add(fresh_ms.saturating_add(stale_for_ms)),
            refreshing: false,
            last_used_tick: tick,
        };

        if let Some(existing) = inner.entries.get_mut(&key) {
            *existing = entry;
            return 0;
        }

        let mut evicted = 0u64;
        // Evict expired entries first before touching live LRU entries.
        if inner.entries.len() >= inner.max_entries
            || self.global_count.load(Ordering::Relaxed) >= self.global_max
        {
            let before = inner.entries.len();
            inner.entries.retain(|_, e| now_ms < e.stale_until_ms);
            let removed = before - inner.entries.len();
            if removed > 0 {
                self.global_count.fetch_sub(removed, Ordering::Relaxed);
                evicted += removed as u64;
            }
        }

        // Evict strictly the single least-recently-used entry (never clear()!).
        while inner.entries.len() >= inner.max_entries {
            if let Some(oldest_key) = inner
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used_tick)
                .map(|(k, _)| k.clone())
            {
                inner.entries.remove(&oldest_key);
                self.global_count.fetch_sub(1, Ordering::Relaxed);
                evicted += 1;
            } else {
                break;
            }
        }

        // Enforce node-global cap across all exits.
        if self.global_count.load(Ordering::Relaxed) >= self.global_max {
            if let Some(oldest_key) = inner
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used_tick)
                .map(|(k, _)| k.clone())
            {
                inner.entries.remove(&oldest_key);
                self.global_count.fetch_sub(1, Ordering::Relaxed);
                evicted += 1;
            } else {
                // Global cap reached solely by other exits; skip storing cleanly.
                return evicted;
            }
        }

        inner.entries.insert(key, entry);
        self.global_count.fetch_add(1, Ordering::Relaxed);
        evicted
    }
}

impl Drop for DnsCache {
    fn drop(&mut self) {
        let count = self.inner.get_mut().entries.len();
        if count > 0 {
            self.global_count.fetch_sub(count, Ordering::Relaxed);
        }
    }
}

fn min_rr_ttl(rrs: &[DnsRecordMeta]) -> Option<u32> {
    rrs.iter()
        .filter(|rr| rr.rtype != DNS_TYPE_OPT)
        .map(|rr| rr.ttl)
        .min()
}

/// RFC 2308 negative TTL: `min(SOA RR TTL, SOA.MINIMUM)`.
fn negative_soa_ttl(pkt: &[u8], authorities: &[DnsRecordMeta]) -> Option<u32> {
    for rr in authorities {
        if rr.rtype != DNS_TYPE_SOA {
            continue;
        }
        let end = rr.rdata_start + rr.rdata_len;
        let Ok((_, after_mname)) = decode_dns_name(pkt, rr.rdata_start) else {
            continue;
        };
        let Ok((_, after_rname)) = decode_dns_name(pkt, after_mname) else {
            continue;
        };
        // SOA fixed fields: SERIAL(4), REFRESH(4), RETRY(4), EXPIRE(4), MINIMUM(4) = 20 bytes.
        if after_rname + 20 > end {
            continue;
        }
        let min_off = after_rname + 16;
        let soa_min = u32::from_be_bytes([
            pkt[min_off],
            pkt[min_off + 1],
            pkt[min_off + 2],
            pkt[min_off + 3],
        ]);
        return Some(rr.ttl.min(soa_min));
    }
    None
}

type FlightResult = Result<Vec<u8>, String>;

struct FlightSlot {
    notify: Notify,
    result: Mutex<Option<FlightResult>>,
}

/// Per-exit cold-miss singleflight keyed by `(qname_lower, qtype, qclass, flags)`.
#[derive(Default)]
pub struct DnsSingleflight {
    inflight: Mutex<HashMap<DnsCacheKey, Arc<FlightSlot>>>,
}

enum FlightRole {
    Leader(Arc<FlightSlot>),
    Follower(Arc<FlightSlot>),
}

struct LeaderGuard<'a> {
    owner: &'a DnsSingleflight,
    key: DnsCacheKey,
    slot: Arc<FlightSlot>,
    completed: bool,
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.owner.inflight.lock().remove(&self.key);
            let mut guard = self.slot.result.lock();
            if guard.is_none() {
                *guard = Some(Err("dns singleflight leader cancelled".to_owned()));
            }
            drop(guard);
            self.slot.notify.notify_waiters();
        }
    }
}

impl DnsSingleflight {
    pub fn new() -> Self {
        Self::default()
    }

    /// Run `f` once for concurrent callers sharing `key`.
    /// Returns `(result, was_coalesced)`.
    pub async fn execute<F, Fut>(
        &self,
        key: DnsCacheKey,
        f: F,
    ) -> (Result<Vec<u8>, ProxyError>, bool)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<u8>, ProxyError>>,
    {
        let role = {
            let mut map = self.inflight.lock();
            if let Some(existing) = map.get(&key) {
                FlightRole::Follower(Arc::clone(existing))
            } else {
                let slot = Arc::new(FlightSlot {
                    notify: Notify::new(),
                    result: Mutex::new(None),
                });
                map.insert(key.clone(), Arc::clone(&slot));
                FlightRole::Leader(slot)
            }
        };

        match role {
            FlightRole::Leader(slot) => {
                let mut guard = LeaderGuard {
                    owner: self,
                    key,
                    slot,
                    completed: false,
                };
                let res = f().await;
                let shared = match &res {
                    Ok(bytes) => Ok(bytes.clone()),
                    Err(e) => Err(e.to_string()),
                };
                self.inflight.lock().remove(&guard.key);
                *guard.slot.result.lock() = Some(shared);
                guard.completed = true;
                guard.slot.notify.notify_waiters();
                (res, false)
            }
            FlightRole::Follower(slot) => loop {
                let notified = slot.notify.notified();
                if let Some(res) = slot.result.lock().clone() {
                    return (res.map_err(ProxyError::Dns), true);
                }
                notified.await;
            },
        }
    }
}

struct DomainSlot {
    names: HashMap<CompactString, u64>,
    last_used_tick: u64,
}

struct DomainTableInner {
    max_ips: usize,
    tick: u64,
    by_ip: HashMap<IpAddr, DomainSlot>,
}

/// Outcome of looking up an observed `IP -> hostname` mapping for `domain_forward`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DomainRewrite {
    Literal(String),
    Unique(String),
    Ambiguous {
        dest: String,
        ip: IpAddr,
        port: u16,
        candidates: Vec<CompactString>,
    },
}

/// Per-exit bounded LRU observed DNS `IP -> hostname` table for `domain_forward`.
///
/// Lifts Go's shared-mode ban by living strictly inside each `ExitState`.
/// Unique mappings rewrite directly; shared/ambiguous IPs return all observed
/// candidate hostnames so the TCP path can disambiguate via TLS SNI / HTTP Host
/// or fall back cleanly to the literal IP instead of failing closed with RST.
pub struct DomainTable {
    inner: Mutex<DomainTableInner>,
}

impl DomainTable {
    pub fn new(max_ips: usize) -> Self {
        Self {
            inner: Mutex::new(DomainTableInner {
                max_ips: max_ips.max(1),
                tick: 0,
                by_ip: HashMap::new(),
            }),
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().by_ip.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn observe(&self, reply: &[u8], now_ms: u64) {
        let Ok(parsed) = parse_dns_message(reply) else {
            return;
        };
        if !parsed.header.qr || parsed.header.rcode != DNS_RCODE_NOERROR {
            return;
        }

        let mut cnames: HashMap<String, String> = HashMap::new();
        let mut addrs: HashMap<String, Vec<(IpAddr, u32)>> = HashMap::new();

        for ans in &parsed.answers {
            let owner = normalize_domain_name(&ans.owner_lower);
            if owner.is_empty() {
                continue;
            }
            match ans.rtype {
                DNS_TYPE_CNAME => {
                    if let Ok((target, _)) = decode_dns_name(reply, ans.rdata_start) {
                        let norm = normalize_domain_name(&target);
                        if !norm.is_empty() {
                            cnames.insert(owner, norm);
                        }
                    }
                }
                DNS_TYPE_A if ans.rdata_len == 4 => {
                    let s = ans.rdata_start;
                    let ip = IpAddr::V4(Ipv4Addr::new(
                        reply[s],
                        reply[s + 1],
                        reply[s + 2],
                        reply[s + 3],
                    ));
                    if !ip.is_unspecified() {
                        addrs.entry(owner).or_default().push((ip, ans.ttl));
                    }
                }
                DNS_TYPE_AAAA if ans.rdata_len == 16 => {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&reply[ans.rdata_start..ans.rdata_start + 16]);
                    let ip = IpAddr::V6(Ipv6Addr::from(octets));
                    if !ip.is_unspecified() {
                        addrs.entry(owner).or_default().push((ip, ans.ttl));
                    }
                }
                _ => {}
            }
        }

        let mut inner = self.inner.lock();

        for q in &parsed.questions {
            if q.qtype != DNS_TYPE_A && q.qtype != DNS_TYPE_AAAA && q.qtype != DNS_TYPE_ALL {
                continue;
            }
            let qname = normalize_domain_name(&q.name_lower);
            if qname.is_empty() || qname.parse::<IpAddr>().is_ok() {
                continue;
            }
            let mut seen = HashSet::new();
            seen.insert(qname.clone());
            let mut cur = qname.clone();
            let mut found = Vec::new();
            for _ in 0..8 {
                if let Some(list) = addrs.get(&cur) {
                    found.extend_from_slice(list);
                }
                match cnames.get(&cur) {
                    Some(next) if seen.insert(next.clone()) => cur = next.clone(),
                    _ => break,
                }
            }
            for (ip, ttl) in found {
                let assoc_ms = u64::from(ttl)
                    .saturating_mul(1000)
                    .clamp(DOMAIN_ASSOC_FLOOR_MS, DOMAIN_ASSOC_CAP_MS);
                let expires_ms = now_ms.saturating_add(assoc_ms);
                inner.add_ip(ip, CompactString::from(qname.as_str()), expires_ms, now_ms);
            }
        }
    }

    /// Resolve `ip:port` against this exit's observed DNS associations.
    /// Lazily prunes only the matched `ip` slot (O(1) hot path; full-table prune runs only on capacity).
    /// - 0 names or non-IP -> `DomainRewrite::Literal(dest)`
    /// - 1 name -> `DomainRewrite::Unique(hostname:port)`
    /// - >=2 distinct fresh names -> `DomainRewrite::Ambiguous { candidates, .. }`
    pub fn resolve(&self, dest: &str, now_ms: u64) -> DomainRewrite {
        let Ok((host, port)) = crate::config::split_host_port(dest) else {
            return DomainRewrite::Literal(dest.to_owned());
        };
        let Ok(ip) = host.parse::<IpAddr>() else {
            return DomainRewrite::Literal(dest.to_owned());
        };
        let ip = crate::config::unmap_ip(ip);

        let mut inner = self.inner.lock();
        inner.tick = inner.tick.wrapping_add(1);
        let tick = inner.tick;

        let Some(slot) = inner.by_ip.get_mut(&ip) else {
            return DomainRewrite::Literal(dest.to_owned());
        };
        slot.names.retain(|_, exp| *exp > now_ms);
        if slot.names.is_empty() {
            inner.by_ip.remove(&ip);
            return DomainRewrite::Literal(dest.to_owned());
        }
        slot.last_used_tick = tick;
        match slot.names.len() {
            0 => DomainRewrite::Literal(dest.to_owned()),
            1 => {
                let name = slot.names.keys().next().expect("len == 1");
                DomainRewrite::Unique(crate::config::format_host_port(name, port))
            }
            _ => DomainRewrite::Ambiguous {
                dest: dest.to_owned(),
                ip,
                port,
                candidates: slot.names.keys().cloned().collect(),
            },
        }
    }

    /// Rewrite `ip:port` to `hostname:port` when uniquely associated within this exit.
    /// Returns `Err(ProxyError::AmbiguousDomain)` when >=2 distinct fresh names map to the IP.
    pub fn rewrite(&self, dest: &str, now_ms: u64) -> Result<String, ProxyError> {
        match self.resolve(dest, now_ms) {
            DomainRewrite::Literal(d) | DomainRewrite::Unique(d) => Ok(d),
            DomainRewrite::Ambiguous { dest, ip, .. } => Err(ProxyError::AmbiguousDomain {
                dest,
                ip: ip.to_string(),
            }),
        }
    }
}

impl DomainTableInner {
    fn add_ip(&mut self, ip: IpAddr, name: CompactString, expires_ms: u64, now_ms: u64) {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if !self.by_ip.contains_key(&ip) && self.by_ip.len() >= self.max_ips {
            prune_domain_table(&mut self.by_ip, now_ms);
            if self.by_ip.len() >= self.max_ips {
                if let Some(evict_ip) = self
                    .by_ip
                    .iter()
                    .min_by_key(|(_, s)| s.last_used_tick)
                    .map(|(k, _)| *k)
                {
                    self.by_ip.remove(&evict_ip);
                }
            }
        }
        let slot = self.by_ip.entry(ip).or_insert_with(|| DomainSlot {
            names: HashMap::new(),
            last_used_tick: tick,
        });
        slot.names.retain(|_, exp| *exp > now_ms);
        slot.last_used_tick = tick;
        let entry = slot.names.entry(name).or_insert(expires_ms);
        if expires_ms > *entry {
            *entry = expires_ms;
        }
    }
}

fn prune_domain_table(by_ip: &mut HashMap<IpAddr, DomainSlot>, now_ms: u64) {
    by_ip.retain(|_, slot| {
        slot.names.retain(|_, exp| *exp > now_ms);
        !slot.names.is_empty()
    });
}

fn normalize_domain_name(name: &str) -> String {
    let s = name.trim().to_ascii_lowercase();
    let s = s.trim_end_matches('.');
    if s.is_empty() || s.len() > 253 {
        return String::new();
    }
    s.to_owned()
}

/// Resolve a raw DNS query through `dialer` using the exit's sticky preferred upstream
/// chain (DoH via `rustls` + DNS-over-TCP fallback; NEVER direct plaintext UDP).
pub async fn resolve_upstream_chain(
    dialer: &ProxyDialer,
    tls_config: &Arc<rustls::ClientConfig>,
    upstreams: &[String],
    preferred: &AtomicUsize,
    query: &[u8],
    attempt_timeout: Duration,
    metrics: Option<&ProxyMetrics>,
) -> Result<Vec<u8>, ProxyError> {
    if upstreams.is_empty() {
        return Err(ProxyError::Dns("no DNS upstreams configured".to_owned()));
    }
    let n = upstreams.len();
    let start = preferred.load(Ordering::Relaxed) % n;
    let mut errors = Vec::new();

    for i in 0..n {
        let idx = (start + i) % n;
        let upstream = &upstreams[idx];
        let res = tokio::time::timeout(attempt_timeout, async {
            if upstream.starts_with("https://") || upstream.starts_with("http://") {
                resolve_doh(
                    dialer,
                    tls_config,
                    upstream,
                    query,
                    attempt_timeout,
                    metrics,
                )
                .await
            } else {
                resolve_dns_tcp(dialer, upstream, query, attempt_timeout, metrics).await
            }
        })
        .await;

        match res {
            Ok(Ok(reply)) => {
                if idx != start {
                    preferred.store(idx, Ordering::Relaxed);
                }
                return Ok(reply);
            }
            Ok(Err(ProxyError::TlsVerifyFailed(msg))) => {
                // Fail closed immediately on suspected TLS MITM — NEVER silently
                // downgrade to plaintext DNS-over-TCP fallback upstreams!
                return Err(ProxyError::TlsVerifyFailed(msg));
            }
            Ok(Err(ProxyError::AuthFailed(msg))) => {
                return Err(ProxyError::AuthFailed(msg));
            }
            Ok(Err(e)) => {
                errors.push(format!("{upstream}: {e}"));
            }
            Err(_) => {
                errors.push(format!("{upstream}: timeout"));
            }
        }
    }

    Err(ProxyError::Dns(errors.join("; ")))
}

async fn resolve_dns_tcp(
    dialer: &ProxyDialer,
    upstream: &str,
    query: &[u8],
    timeout: Duration,
    metrics: Option<&ProxyMetrics>,
) -> Result<Vec<u8>, ProxyError> {
    if query.is_empty() || query.len() > MAX_DNS_WIRE_BYTES {
        return Err(ProxyError::Dns(format!(
            "invalid DNS query length {}",
            query.len()
        )));
    }
    let mut tunnel = dialer.dial(upstream, Some(timeout), metrics).await?;
    let mut frame = Vec::with_capacity(2 + query.len());
    frame.extend_from_slice(&(query.len() as u16).to_be_bytes());
    frame.extend_from_slice(query);
    tunnel
        .write_all(&frame)
        .await
        .map_err(|e| ProxyError::Dns(format!("write dns tcp frame: {e}")))?;

    let mut hdr = [0u8; 2];
    tunnel
        .read_exact(&mut hdr)
        .await
        .map_err(|e| ProxyError::Dns(format!("read dns tcp header: {e}")))?;
    let size = usize::from(u16::from_be_bytes(hdr));
    if !(12..=MAX_DNS_WIRE_BYTES).contains(&size) {
        return Err(ProxyError::Dns(format!("bad dns tcp length {size}")));
    }
    let mut body = vec![0u8; size];
    tunnel
        .read_exact(&mut body)
        .await
        .map_err(|e| ProxyError::Dns(format!("read dns tcp body: {e}")))?;
    Ok(body)
}

async fn resolve_doh(
    dialer: &ProxyDialer,
    tls_config: &Arc<rustls::ClientConfig>,
    initial_url: &str,
    query: &[u8],
    timeout: Duration,
    metrics: Option<&ProxyMetrics>,
) -> Result<Vec<u8>, ProxyError> {
    let mut current = Url::parse(initial_url)
        .map_err(|e| ProxyError::Dns(format!("invalid DoH URL {initial_url:?}: {e}")))?;

    for hops in 0..=MAX_DOH_REDIRECTS {
        if current.scheme() != "https" {
            return Err(ProxyError::Dns(if hops == 0 {
                format!(
                    "refusing plaintext/non-HTTPS DoH upstream scheme {:?}; https:// required",
                    current.scheme()
                )
            } else {
                "refusing DoH redirect to non-HTTPS URL".to_owned()
            }));
        }
        let host = current
            .host_str()
            .ok_or_else(|| ProxyError::Dns("DoH URL missing host".to_owned()))?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        let default_port = 443u16;
        let port = current.port().unwrap_or(default_port);
        let target = crate::config::format_host_port(&host, port);
        let path_and_query = match current.query() {
            Some(q) => format!("{}?{q}", current.path()),
            None => current.path().to_owned(),
        };
        let host_header = if port == default_port {
            host.clone()
        } else {
            target.clone()
        };

        let tunnel = dialer.dial(&target, Some(timeout), metrics).await?;
        let server_name = ServerName::try_from(host.clone())
            .map_err(|e| ProxyError::Dns(format!("invalid DoH TLS server name {host:?}: {e}")))?;
        let connector = TlsConnector::from(Arc::clone(tls_config));
        let mut tls_stream = connector
            .connect(server_name, tunnel)
            .await
            .map_err(|e| classify_tls_io_error(e, &host))?;
        let resp = send_doh_http1(&mut tls_stream, &host_header, &path_and_query, query).await?;

        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            if hops >= MAX_DOH_REDIRECTS {
                return Err(ProxyError::Dns("stopped after 10 redirects".to_owned()));
            }
            let loc = resp.location.ok_or_else(|| {
                ProxyError::Dns("DoH redirect missing Location header".to_owned())
            })?;
            let next = current
                .join(&loc)
                .map_err(|e| ProxyError::Dns(format!("invalid DoH redirect {loc:?}: {e}")))?;
            if next.scheme() != "https" {
                return Err(ProxyError::Dns(
                    "refusing DoH redirect to non-HTTPS URL".to_owned(),
                ));
            }
            current = next;
            continue;
        }

        if resp.status != 200 {
            return Err(ProxyError::Dns(format!("doh status {}", resp.status)));
        }
        if resp.body.len() < 12 {
            return Err(ProxyError::Dns(format!(
                "doh short reply {}",
                resp.body.len()
            )));
        }
        return Ok(resp.body);
    }

    Err(ProxyError::Dns("stopped after 10 redirects".to_owned()))
}

struct DohHttpResponse {
    status: u16,
    location: Option<String>,
    body: Vec<u8>,
}

async fn send_doh_http1<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    host_header: &str,
    path_and_query: &str,
    query: &[u8],
) -> Result<DohHttpResponse, ProxyError> {
    let head = format!(
        "POST {path_and_query} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/dns-message\r\nAccept: application/dns-message\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        query.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|e| ProxyError::Dns(format!("write doh header: {e}")))?;
    stream
        .write_all(query)
        .await
        .map_err(|e| ProxyError::Dns(format!("write doh body: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| ProxyError::Dns(format!("flush doh request: {e}")))?;

    let mut raw = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if raw.len() >= 16 * 1024 {
            return Err(ProxyError::Dns(
                "doh response header exceeds 16 KiB".to_owned(),
            ));
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| ProxyError::Dns(format!("read doh response: {e}")))?;
        if n == 0 {
            return Err(ProxyError::Dns("doh unexpected EOF in headers".to_owned()));
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_crlfcrlf(&raw) {
            break pos + 4;
        }
    };

    let header_str = String::from_utf8_lossy(&raw[..head_end]);
    let mut lines = header_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| ProxyError::Dns(format!("bad doh status line {status_line:?}")))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut location: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse().ok();
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            } else if key.eq_ignore_ascii_case("location") {
                location = Some(val.to_owned());
            }
        }
    }

    let mut tail = raw[head_end..].to_vec();
    let body = if chunked {
        while tail.len() < MAX_DNS_WIRE_BYTES + 4096 {
            if let Some(decoded) = try_decode_chunked(&tail, MAX_DNS_WIRE_BYTES)? {
                return Ok(DohHttpResponse {
                    status,
                    location,
                    body: decoded,
                });
            }
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| ProxyError::Dns(format!("read doh chunked body: {e}")))?;
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&chunk[..n]);
        }
        try_decode_chunked(&tail, MAX_DNS_WIRE_BYTES)?
            .ok_or_else(|| ProxyError::Dns("incomplete doh chunked body".to_owned()))?
    } else if let Some(cl) = content_length {
        if cl > MAX_DNS_WIRE_BYTES {
            return Err(ProxyError::Dns(format!("doh reply too large: {cl}")));
        }
        while tail.len() < cl {
            let need = (cl - tail.len()).min(chunk.len());
            let n = stream
                .read(&mut chunk[..need])
                .await
                .map_err(|e| ProxyError::Dns(format!("read doh body: {e}")))?;
            if n == 0 {
                return Err(ProxyError::Dns("doh truncated body".to_owned()));
            }
            tail.extend_from_slice(&chunk[..n]);
        }
        tail.truncate(cl);
        tail
    } else {
        while tail.len() < MAX_DNS_WIRE_BYTES {
            let need = (MAX_DNS_WIRE_BYTES - tail.len()).min(chunk.len());
            let n = stream
                .read(&mut chunk[..need])
                .await
                .map_err(|e| ProxyError::Dns(format!("read doh body: {e}")))?;
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&chunk[..n]);
        }
        tail
    };

    Ok(DohHttpResponse {
        status,
        location,
        body,
    })
}

fn try_decode_chunked(buf: &[u8], max_bytes: usize) -> Result<Option<Vec<u8>>, ProxyError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let Some(rel) = buf[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let line = std::str::from_utf8(&buf[pos..pos + rel])
            .map_err(|_| ProxyError::Dns("invalid chunk size line".to_owned()))?;
        let hex_part = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| ProxyError::Dns(format!("bad chunk size {hex_part:?}")))?;
        pos += rel + 2;
        if size == 0 {
            return Ok(Some(out));
        }
        if out.len().saturating_add(size) > max_bytes {
            return Err(ProxyError::Dns(
                "doh chunked body exceeds 64 KiB".to_owned(),
            ));
        }
        if pos + size + 2 > buf.len() {
            return Ok(None);
        }
        out.extend_from_slice(&buf[pos..pos + size]);
        pos += size + 2;
    }
}

/// Determine maximum UDP DNS response size advertised by `query`
/// (512 bytes for plain RFC 1035, or `max(512, OPT.rclass)` per RFC 6891 §6.2.3).
pub fn udp_max_payload_size(query: &[u8]) -> usize {
    let Ok(parsed) = parse_dns_message(query) else {
        return 512;
    };
    parsed
        .additionals
        .iter()
        .find(|rr| rr.rtype == DNS_TYPE_OPT)
        .map(|opt| usize::from(opt.rclass).max(512))
        .unwrap_or(512)
}

/// If a UDP DNS response exceeds `max_len`, emit a minimal RFC 1035 truncated reply
/// with `TC=1` (`0x0200`) and zero answer/authority/additional sections so the client
/// retries cleanly over DNS-over-TCP.
pub fn truncate_dns_udp(reply: Vec<u8>, max_len: usize) -> Vec<u8> {
    let cap = max_len.max(512);
    if reply.len() <= cap || reply.len() < 12 {
        return reply;
    }
    let Ok(parsed) = parse_dns_message(&reply) else {
        let mut out = reply[..12].to_vec();
        out[2] |= 0x02; // TC = 1
        out[6..12].fill(0);
        return out;
    };
    let mut out = Vec::with_capacity(cap.min(512));
    out.extend_from_slice(&reply[0..4]);
    out[2] |= 0x02; // TC = 1
    out.extend_from_slice(&(parsed.questions.len() as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    for q in &parsed.questions {
        let before = out.len();
        if encode_dns_name(&q.name_lower, &mut out).is_err() {
            out.truncate(before);
            break;
        }
        out.extend_from_slice(&q.qtype.to_be_bytes());
        out.extend_from_slice(&q.qclass.to_be_bytes());
        if out.len() > cap {
            out.truncate(before);
            out[4..6].copy_from_slice(&0u16.to_be_bytes());
            break;
        }
    }
    out
}

/// Classify `rustls` handshake errors so certificate / MITM failures surface as
/// `ProxyError::TlsVerifyFailed` (driving immediate `QUARANTINED`).
pub fn classify_tls_io_error(err: std::io::Error, host: &str) -> ProxyError {
    let is_cert_err = err
        .get_ref()
        .and_then(|e| e.downcast_ref::<rustls::Error>())
        .is_some_and(|re| {
            matches!(
                re,
                rustls::Error::InvalidCertificate(_)
                    | rustls::Error::NoCertificatesPresented
                    | rustls::Error::UnsupportedNameType
            )
        });
    if is_cert_err {
        ProxyError::TlsVerifyFailed(format!("TLS certificate check failed for {host}: {err}"))
    } else {
        ProxyError::Protocol(format!("TLS handshake failed for {host}: {err}"))
    }
}
