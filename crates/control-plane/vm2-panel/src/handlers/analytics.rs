//! Read-only analytics endpoints for external control planes (`GET /api/panel/analytics/pool-mortality`,
//! also delegated from `GET /api/integration/v1/analytics/pool-mortality`).
//!
//! All request-rate denominators strictly use `upstream_200_reqs`, excluding local `refusal_guard`
//! 400 interceptions so mortality and refusal rates are never diluted.

use super::RequestMeta;
use crate::response::{json, make_error_body};
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get};
use http::StatusCode;
use serde::Serialize;
use serde_json::json as json_val;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use vm2_store::Store as Vm2Store;
use vm2_store::jscompat_local::try_iso_from_ms;

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;
const MAX_CUSTOM_WINDOW_MS: i64 = 90 * DAY_MS;
const REALTIME_BAN_THRESHOLD_MS: i64 = 10 * 60 * 1_000;
const DELAYED_DISCOVERY_THRESHOLD_MS: i64 = HOUR_MS;
const MIGRATION_THRESHOLD_MS: i64 = HOUR_MS;
const DEATH_LOOKBACK_MS: i64 = 30 * DAY_MS;
const MAX_POOL_IDS: usize = 100;
const MAX_POOL_ID_LEN: usize = 128;
const STATEMENT_TIMEOUT_SQL: &str = "SET LOCAL statement_timeout = '12000ms'";

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![(
        Method::Get,
        "/api/panel/analytics/pool-mortality",
        get(pool_mortality),
    )]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolMortalityQuery {
    pub window: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub from_rfc3339: String,
    pub to_rfc3339: String,
    pub pool_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryError {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PoolMortalityResponse {
    pub window: String,
    pub from: String,
    pub to: String,
    pub generated_at: String,
    pub pools: Vec<PoolMortalityPoolRow>,
    pub proxy_subnets: Vec<PoolMortalityProxySubnetRow>,
    pub email_domains: Vec<PoolMortalityEmailDomainRow>,
    pub subscription_plans: Vec<PoolMortalityPlanRow>,
    pub age_migrations: Vec<PoolMortalityAgeMigrationRow>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PoolMortalityPoolRow {
    pub pool_id: String,
    pub pool_name: String,
    pub system_prompt_mode: String,
    pub alive_accounts: i64,
    pub dead_accounts: i64,
    pub auth_dead_count: i64,
    pub refresh_revoked_count: i64,
    pub realtime_ban_count: i64,
    pub delayed_discovery_count: i64,
    pub other_death_count: i64,
    pub total_inbound_reqs: i64,
    pub upstream_200_reqs: i64,
    pub refusal_guard_400_reqs: i64,
    pub upstream_refusal_count: i64,
    pub total_cost_usd: f64,
    pub active_hours: f64,
    pub deaths_per_100_active_hours: f64,
    pub peak_concurrency_median: f64,
    pub peak_concurrency_max: i64,
    pub peak_rpm_max: f64,
    pub session_spill_busy_count: i64,
    pub cache_1h_write_reqs: i64,
    pub cache_1h_write_tokens: i64,
    pub cache_5m_write_tokens: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PoolMortalityProxySubnetRow {
    pub pool_id: String,
    pub pool_name: String,
    pub isp: String,
    pub subnet_24: String,
    pub total_accounts: i64,
    pub dead_accounts: i64,
    pub total_cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PoolMortalityEmailDomainRow {
    pub pool_id: String,
    pub pool_name: String,
    pub domain_group: String,
    pub total_accounts: i64,
    pub dead_accounts: i64,
    pub upstream_200_reqs: i64,
    pub total_cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PoolMortalityPlanRow {
    pub pool_id: String,
    pub pool_name: String,
    pub plan: String,
    pub total_accounts: i64,
    pub dead_accounts: i64,
    pub upstream_200_reqs: i64,
    pub total_cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PoolMortalityAgeMigrationRow {
    pub pool_id: String,
    pub pool_name: String,
    pub age_bucket: String,
    pub migration_source: String,
    pub total_accounts: i64,
    pub dead_accounts: i64,
    pub upstream_200_reqs: i64,
    pub total_cost_usd: f64,
}

#[derive(Debug, Clone)]
pub struct PoolMemberRecord {
    pub pool_id: String,
    pub pool_name: String,
    pub system_prompt_mode: String,
    pub vm_id: String,
    pub joined_pool_at: String,
    pub email: String,
    pub vm_created_at: String,
    pub plan: String,
    pub unschedulable_reason: String,
    pub geo_isp: String,
    pub geo_ip: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeathKind {
    RealtimeBan,
    DelayedDiscovery,
    Other,
}

#[derive(Debug, Clone, Default)]
pub struct VmUsageStats {
    pub total_inbound_reqs: i64,
    pub upstream_200_reqs: i64,
    pub refusal_guard_400_reqs: i64,
    pub upstream_refusal_count: i64,
    pub total_cost_usd: f64,
    pub cache_1h_write_reqs: i64,
    pub cache_1h_write_tokens: i64,
    pub cache_5m_write_tokens: i64,
}

#[derive(Debug, Clone, Default)]
pub struct VmAttemptStats {
    pub session_spill_busy_count: i64,
    pub peak_rpm_max: f64,
    pub peak_concurrency_max: i64,
    pub active_minutes: i64,
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Strictly parse an RFC3339 UTC/offset timestamp into epoch milliseconds (rejecting calendar
/// rollover such as `2026-02-30` and offset-less timestamps).
pub fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let b = s.as_bytes();
    if b.len() < 20 {
        return None;
    }
    let parse_digits = |start: usize, len: usize| -> Option<i64> {
        let slice = b.get(start..start + len)?;
        if !slice.iter().all(|c| c.is_ascii_digit()) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse::<i64>().ok()
    };
    let year = parse_digits(0, 4)?;
    if b.get(4) != Some(&b'-') {
        return None;
    }
    let month = parse_digits(5, 2)?;
    if b.get(7) != Some(&b'-') {
        return None;
    }
    let day = parse_digits(8, 2)?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    if !matches!(b.get(10), Some(b'T' | b't')) {
        return None;
    }
    let hour = parse_digits(11, 2)?;
    if b.get(13) != Some(&b':') {
        return None;
    }
    let minute = parse_digits(14, 2)?;
    if b.get(16) != Some(&b':') {
        return None;
    }
    let second = parse_digits(17, 2)?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut idx = 19;
    let mut millis = 0i64;
    if b.get(idx) == Some(&b'.') {
        idx += 1;
        let frac_start = idx;
        while idx < b.len() && b[idx].is_ascii_digit() {
            idx += 1;
        }
        let frac_len = idx - frac_start;
        if frac_len == 0 {
            return None;
        }
        let mut mul = 100i64;
        for &ch in &b[frac_start..idx.min(frac_start + 3)] {
            millis += i64::from(ch - b'0') * mul;
            mul /= 10;
        }
    }
    let offset_ms = match b.get(idx) {
        Some(b'Z' | b'z') => {
            idx += 1;
            0i64
        }
        Some(sign @ (b'+' | b'-')) => {
            let oh = parse_digits(idx + 1, 2)?;
            if b.get(idx + 3) != Some(&b':') {
                return None;
            }
            let om = parse_digits(idx + 4, 2)?;
            if oh > 23 || om > 59 {
                return None;
            }
            idx += 6;
            let total = (oh * 60 + om) * 60_000;
            if *sign == b'+' { total } else { -total }
        }
        _ => return None,
    };
    if idx != b.len() {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    secs.checked_mul(1_000)?
        .checked_add(millis)?
        .checked_sub(offset_ms)
}

fn format_rfc3339_secs(ms: i64) -> String {
    let whole_secs_ms = ms.div_euclid(1_000) * 1_000;
    let iso =
        try_iso_from_ms(whole_secs_ms).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned());
    if iso.len() >= 24 && iso.ends_with('Z') && iso.as_bytes()[19] == b'.' {
        format!("{}Z", &iso[..19])
    } else {
        iso
    }
}

fn format_iso_ms(ms: i64) -> String {
    try_iso_from_ms(ms).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

fn round4(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 10_000.0).round() / 10_000.0
}

pub fn parse_pool_mortality_query(
    search: &str,
    now_ms: i64,
) -> Result<PoolMortalityQuery, QueryError> {
    let mut window = String::new();
    let mut from_raw = String::new();
    let mut to_raw = String::new();
    let mut pool_ids_raw = String::new();

    for (k, v) in url::form_urlencoded::parse(search.trim_start_matches('?').as_bytes()) {
        match k.as_ref() {
            "window" => window = v.trim().to_ascii_lowercase(),
            "from" => from_raw = v.trim().to_owned(),
            "to" => to_raw = v.trim().to_owned(),
            "pool_ids" => pool_ids_raw = v.trim().to_owned(),
            _ => {}
        }
    }

    if window.is_empty() {
        window = "24h".to_owned();
    }

    let (from_ms, to_ms) = match window.as_str() {
        "6h" => (now_ms - 6 * HOUR_MS, now_ms),
        "24h" => (now_ms - 24 * HOUR_MS, now_ms),
        "7d" => (now_ms - 7 * DAY_MS, now_ms),
        "custom" => {
            let from_ms = parse_rfc3339_ms(&from_raw).ok_or_else(|| QueryError {
                code: "invalid_time_range",
                message: "custom window requires valid RFC3339 from and to timestamps".to_owned(),
            })?;
            let to_ms = parse_rfc3339_ms(&to_raw).ok_or_else(|| QueryError {
                code: "invalid_time_range",
                message: "custom window requires valid RFC3339 from and to timestamps".to_owned(),
            })?;
            if from_ms >= to_ms {
                return Err(QueryError {
                    code: "invalid_time_range",
                    message: "custom window requires from < to".to_owned(),
                });
            }
            if to_ms - from_ms > MAX_CUSTOM_WINDOW_MS {
                return Err(QueryError {
                    code: "window_too_large",
                    message: "custom window cannot exceed 90 days".to_owned(),
                });
            }
            (from_ms, to_ms)
        }
        _ => {
            return Err(QueryError {
                code: "invalid_window",
                message: "window must be one of 6h, 24h, 7d, custom".to_owned(),
            });
        }
    };

    let mut pool_ids = Vec::new();
    let mut seen = HashSet::new();
    if !pool_ids_raw.is_empty() {
        for part in pool_ids_raw.split(',') {
            let id = part.trim();
            if id.is_empty() {
                continue;
            }
            if id.len() > MAX_POOL_ID_LEN || id.chars().any(char::is_control) {
                return Err(QueryError {
                    code: "invalid_pool_id",
                    message: "pool_ids entries must be at most 128 printable characters".to_owned(),
                });
            }
            if seen.insert(id.to_owned()) {
                pool_ids.push(id.to_owned());
                if pool_ids.len() > MAX_POOL_IDS {
                    return Err(QueryError {
                        code: "too_many_pool_ids",
                        message: "pool_ids cannot contain more than 100 unique IDs".to_owned(),
                    });
                }
            }
        }
    }

    Ok(PoolMortalityQuery {
        window,
        from_ms,
        to_ms,
        from_rfc3339: format_rfc3339_secs(from_ms),
        to_rfc3339: format_rfc3339_secs(to_ms),
        pool_ids,
    })
}

pub fn classify_death_gap(first_dead_at: &str, last_ok_at: &str) -> DeathKind {
    let Some(dead_ms) = vm2_store::jscompat_local::parse_date_ms(first_dead_at.trim()) else {
        return DeathKind::Other;
    };
    let Some(ok_ms) = vm2_store::jscompat_local::parse_date_ms(last_ok_at.trim()) else {
        return DeathKind::Other;
    };
    let gap_ms = dead_ms - ok_ms;
    if (0..REALTIME_BAN_THRESHOLD_MS).contains(&gap_ms) {
        DeathKind::RealtimeBan
    } else if gap_ms >= DELAYED_DISCOVERY_THRESHOLD_MS {
        DeathKind::DelayedDiscovery
    } else {
        DeathKind::Other
    }
}

pub fn normalize_subnet_24(raw_ip: &str) -> String {
    let s = raw_ip.trim();
    if s.is_empty() {
        return "unknown".to_owned();
    }
    let ip: IpAddr = match s.parse() {
        Ok(ip) => ip,
        Err(_) => return "unknown".to_owned(),
    };
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            format!("{}.{}.{}.0/24", o[0], o[1], o[2])
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                let o = v4.octets();
                format!("{}.{}.{}.0/24", o[0], o[1], o[2])
            } else {
                let seg = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", seg[0], seg[1], seg[2], seg[3])
            }
        }
    }
}

pub fn normalize_email_domain_group(email: &str) -> String {
    let trimmed = email.trim();
    let Some((_, domain_raw)) = trimmed.rsplit_once('@') else {
        return "unknown".to_owned();
    };
    let d = domain_raw.trim().to_ascii_lowercase();
    if d.is_empty() {
        "unknown".to_owned()
    } else if d == "gmail.com" || d == "googlemail.com" {
        "gmail.com".to_owned()
    } else if d == "privaterelay.appleid.com" {
        "privaterelay.appleid.com".to_owned()
    } else if d == "outlook"
        || d.starts_with("outlook.")
        || d.starts_with("hotmail.")
        || d.starts_with("live.")
    {
        "outlook".to_owned()
    } else {
        "custom".to_owned()
    }
}

pub fn compute_age_bucket(vm_created_at: &str, now_ms: i64) -> &'static str {
    let Some(created_ms) = vm2_store::jscompat_local::parse_date_ms(vm_created_at.trim()) else {
        return "unknown";
    };
    let age_ms = (now_ms - created_ms).max(0);
    if age_ms < DAY_MS {
        "<24h"
    } else if age_ms < 7 * DAY_MS {
        "1-7d"
    } else if age_ms < 30 * DAY_MS {
        "7-30d"
    } else {
        ">30d"
    }
}

pub fn compute_migration_source(vm_created_at: &str, joined_pool_at: &str) -> &'static str {
    let Some(created_ms) = vm2_store::jscompat_local::parse_date_ms(vm_created_at.trim()) else {
        return "created_in_pool";
    };
    let Some(joined_ms) = vm2_store::jscompat_local::parse_date_ms(joined_pool_at.trim()) else {
        return "created_in_pool";
    };
    if joined_ms - created_ms > MIGRATION_THRESHOLD_MS {
        "migrated_cross_pool"
    } else {
        "created_in_pool"
    }
}

fn median_f64(values: &mut [i64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid] as f64
    } else {
        (values[mid - 1] as f64 + values[mid] as f64) / 2.0
    }
}

/// Pure aggregation combining compact per-VM counters into all 5 contract dimensions.
pub fn aggregate_pool_mortality(
    q: &PoolMortalityQuery,
    now_ms: i64,
    members: &[PoolMemberRecord],
    deaths: &HashMap<String, DeathKind>,
    usage_by_vm: &HashMap<String, VmUsageStats>,
    attempts_by_vm: &HashMap<String, VmAttemptStats>,
) -> PoolMortalityResponse {
    let mut pools_map: BTreeMap<String, (PoolMortalityPoolRow, Vec<i64>)> = BTreeMap::new();
    let mut subnet_map: BTreeMap<(String, String, String), PoolMortalityProxySubnetRow> =
        BTreeMap::new();
    let mut domain_map: BTreeMap<(String, String), PoolMortalityEmailDomainRow> = BTreeMap::new();
    let mut plan_map: BTreeMap<(String, String), PoolMortalityPlanRow> = BTreeMap::new();
    let mut age_map: BTreeMap<(String, String, String), PoolMortalityAgeMigrationRow> =
        BTreeMap::new();

    for m in members {
        let death = deaths.get(&m.vm_id).copied();
        let is_dead = death.is_some();
        let usage = usage_by_vm.get(&m.vm_id);
        let att = attempts_by_vm.get(&m.vm_id);
        let upstream_200 = usage.map_or(0, |u| u.upstream_200_reqs);
        let cost = usage.map_or(0.0, |u| u.total_cost_usd);

        let (pool, conc_samples) = pools_map.entry(m.pool_id.clone()).or_insert_with(|| {
            (
                PoolMortalityPoolRow {
                    pool_id: m.pool_id.clone(),
                    pool_name: if m.pool_name.is_empty() {
                        m.pool_id.clone()
                    } else {
                        m.pool_name.clone()
                    },
                    system_prompt_mode: if m.system_prompt_mode.is_empty() {
                        "passthrough".to_owned()
                    } else {
                        m.system_prompt_mode.clone()
                    },
                    alive_accounts: 0,
                    dead_accounts: 0,
                    auth_dead_count: 0,
                    refresh_revoked_count: 0,
                    realtime_ban_count: 0,
                    delayed_discovery_count: 0,
                    other_death_count: 0,
                    total_inbound_reqs: 0,
                    upstream_200_reqs: 0,
                    refusal_guard_400_reqs: 0,
                    upstream_refusal_count: 0,
                    total_cost_usd: 0.0,
                    active_hours: 0.0,
                    deaths_per_100_active_hours: 0.0,
                    peak_concurrency_median: 0.0,
                    peak_concurrency_max: 0,
                    peak_rpm_max: 0.0,
                    session_spill_busy_count: 0,
                    cache_1h_write_reqs: 0,
                    cache_1h_write_tokens: 0,
                    cache_5m_write_tokens: 0,
                },
                Vec::new(),
            )
        });

        match death {
            Some(kind) => {
                pool.dead_accounts += 1;
                pool.auth_dead_count += 1;
                match kind {
                    DeathKind::RealtimeBan => pool.realtime_ban_count += 1,
                    DeathKind::DelayedDiscovery => pool.delayed_discovery_count += 1,
                    DeathKind::Other => pool.other_death_count += 1,
                }
            }
            None => {
                if m.unschedulable_reason != "auth_dead" {
                    pool.alive_accounts += 1;
                }
            }
        }

        if let Some(u) = usage {
            pool.total_inbound_reqs += u.total_inbound_reqs;
            pool.upstream_200_reqs += u.upstream_200_reqs;
            pool.refusal_guard_400_reqs += u.refusal_guard_400_reqs;
            pool.upstream_refusal_count += u.upstream_refusal_count;
            pool.total_cost_usd += u.total_cost_usd;
            pool.cache_1h_write_reqs += u.cache_1h_write_reqs;
            pool.cache_1h_write_tokens += u.cache_1h_write_tokens;
            pool.cache_5m_write_tokens += u.cache_5m_write_tokens;
        }

        if let Some(a) = att {
            pool.session_spill_busy_count += a.session_spill_busy_count;
            pool.active_hours += (a.active_minutes as f64) / 60.0;
            if a.peak_rpm_max > pool.peak_rpm_max {
                pool.peak_rpm_max = a.peak_rpm_max;
            }
            if a.peak_concurrency_max > pool.peak_concurrency_max {
                pool.peak_concurrency_max = a.peak_concurrency_max;
            }
            if a.peak_concurrency_max > 0 {
                conc_samples.push(a.peak_concurrency_max);
            }
        }

        let pool_name = if m.pool_name.is_empty() {
            m.pool_id.clone()
        } else {
            m.pool_name.clone()
        };

        // Proxy ISP / /24 subnet dimension.
        let isp = if m.geo_isp.trim().is_empty() {
            "Unknown".to_owned()
        } else {
            m.geo_isp.trim().to_owned()
        };
        let subnet = normalize_subnet_24(&m.geo_ip);
        let s_row = subnet_map
            .entry((m.pool_id.clone(), isp.clone(), subnet.clone()))
            .or_insert_with(|| PoolMortalityProxySubnetRow {
                pool_id: m.pool_id.clone(),
                pool_name: pool_name.clone(),
                isp,
                subnet_24: subnet,
                total_accounts: 0,
                dead_accounts: 0,
                total_cost_usd: 0.0,
            });
        s_row.total_accounts += 1;
        if is_dead {
            s_row.dead_accounts += 1;
        }
        s_row.total_cost_usd += cost;

        // Email domain group dimension.
        let domain_group = normalize_email_domain_group(&m.email);
        let d_row = domain_map
            .entry((m.pool_id.clone(), domain_group.clone()))
            .or_insert_with(|| PoolMortalityEmailDomainRow {
                pool_id: m.pool_id.clone(),
                pool_name: pool_name.clone(),
                domain_group,
                total_accounts: 0,
                dead_accounts: 0,
                upstream_200_reqs: 0,
                total_cost_usd: 0.0,
            });
        d_row.total_accounts += 1;
        if is_dead {
            d_row.dead_accounts += 1;
        }
        d_row.upstream_200_reqs += upstream_200;
        d_row.total_cost_usd += cost;

        // Subscription plan dimension.
        let plan = if m.plan.trim().is_empty() {
            "unknown".to_owned()
        } else {
            m.plan.trim().to_ascii_lowercase()
        };
        let p_row = plan_map
            .entry((m.pool_id.clone(), plan.clone()))
            .or_insert_with(|| PoolMortalityPlanRow {
                pool_id: m.pool_id.clone(),
                pool_name: pool_name.clone(),
                plan,
                total_accounts: 0,
                dead_accounts: 0,
                upstream_200_reqs: 0,
                total_cost_usd: 0.0,
            });
        p_row.total_accounts += 1;
        if is_dead {
            p_row.dead_accounts += 1;
        }
        p_row.upstream_200_reqs += upstream_200;
        p_row.total_cost_usd += cost;

        // Account age bucket & migration source dimension.
        let age_bucket = compute_age_bucket(&m.vm_created_at, now_ms).to_owned();
        let migration_source =
            compute_migration_source(&m.vm_created_at, &m.joined_pool_at).to_owned();
        let a_row = age_map
            .entry((
                m.pool_id.clone(),
                age_bucket.clone(),
                migration_source.clone(),
            ))
            .or_insert_with(|| PoolMortalityAgeMigrationRow {
                pool_id: m.pool_id.clone(),
                pool_name,
                age_bucket,
                migration_source,
                total_accounts: 0,
                dead_accounts: 0,
                upstream_200_reqs: 0,
                total_cost_usd: 0.0,
            });
        a_row.total_accounts += 1;
        if is_dead {
            a_row.dead_accounts += 1;
        }
        a_row.upstream_200_reqs += upstream_200;
        a_row.total_cost_usd += cost;
    }

    let pools: Vec<PoolMortalityPoolRow> = pools_map
        .into_values()
        .map(|(mut row, mut samples)| {
            row.total_cost_usd = round4(row.total_cost_usd);
            row.active_hours = round4(row.active_hours);
            row.deaths_per_100_active_hours = if row.active_hours > 0.0 {
                round4((row.dead_accounts as f64) * 100.0 / row.active_hours)
            } else {
                0.0
            };
            row.peak_rpm_max = round4(row.peak_rpm_max);
            row.peak_concurrency_median = round4(median_f64(&mut samples));
            row
        })
        .collect();

    let proxy_subnets: Vec<PoolMortalityProxySubnetRow> = subnet_map
        .into_values()
        .map(|mut r| {
            r.total_cost_usd = round4(r.total_cost_usd);
            r
        })
        .collect();

    let email_domains: Vec<PoolMortalityEmailDomainRow> = domain_map
        .into_values()
        .map(|mut r| {
            r.total_cost_usd = round4(r.total_cost_usd);
            r
        })
        .collect();

    let subscription_plans: Vec<PoolMortalityPlanRow> = plan_map
        .into_values()
        .map(|mut r| {
            r.total_cost_usd = round4(r.total_cost_usd);
            r
        })
        .collect();

    let age_migrations: Vec<PoolMortalityAgeMigrationRow> = age_map
        .into_values()
        .map(|mut r| {
            r.total_cost_usd = round4(r.total_cost_usd);
            r
        })
        .collect();

    PoolMortalityResponse {
        window: q.window.clone(),
        from: q.from_rfc3339.clone(),
        to: q.to_rfc3339.clone(),
        generated_at: format_rfc3339_secs(now_ms),
        pools,
        proxy_subnets,
        email_domains,
        subscription_plans,
        age_migrations,
    }
}

async fn query_pool_mortality(
    store: &Vm2Store,
    q: &PoolMortalityQuery,
    now_ms: i64,
) -> Result<PoolMortalityResponse, (StatusCode, &'static str, String)> {
    let mut client = store.db().heavy().await.map_err(|e| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "analytics_unavailable",
            format!("database pool unavailable: {e}"),
        )
    })?;
    let tx = client.transaction().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "query_failed",
            format!("failed to start read transaction: {e}"),
        )
    })?;
    let _ = tx.batch_execute("SET TRANSACTION READ ONLY").await;
    tx.batch_execute(STATEMENT_TIMEOUT_SQL).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "query_failed",
            format!("failed to set statement_timeout: {e}"),
        )
    })?;

    let pool_filter: Option<&[String]> = if q.pool_ids.is_empty() {
        None
    } else {
        Some(&q.pool_ids)
    };

    const MEMBERS_SQL: &str = "
        WITH pooled AS (
          SELECT DISTINCT ON (sp.id, vm_key.vm_id)
            sp.id AS pool_id,
            sp.name AS pool_name,
            COALESCE(sp.system_prompt_mode, 'passthrough') AS system_prompt_mode,
            vm_key.vm_id AS vm_id,
            COALESCE(spm.created_at, '') AS joined_pool_at,
            COALESCE(v.email, '') AS email,
            COALESCE(v.created_at, '') AS vm_created_at,
            CASE WHEN v.id IS NOT NULL AND NULLIF(BTRIM(v.vm_json), '') IS NOT NULL THEN
              COALESCE(
                NULLIF(BTRIM(v.vm_json::jsonb->>'plan'), ''),
                NULLIF(BTRIM(v.vm_json::jsonb->>'subscription_tier'), ''),
                NULLIF(BTRIM(v.vm_json::jsonb->>'subscription_type'), ''),
                NULLIF(BTRIM(v.vm_json::jsonb->'claude'->>'subscription_type'), ''),
                NULLIF(BTRIM(v.vm_json::jsonb->'verified_subscription'->>'subscription_type'), ''),
                'unknown'
              )
            ELSE 'unknown' END AS plan,
            CASE WHEN v.id IS NOT NULL AND NULLIF(BTRIM(v.vm_json), '') IS NOT NULL THEN
              COALESCE(
                NULLIF(BTRIM(v.vm_json::jsonb->>'unschedulable_reason'), ''),
                NULLIF(BTRIM(v.vm_json::jsonb->'claude'->>'unschedulable_reason'), ''),
                ''
              )
            ELSE '' END AS unschedulable_reason,
            COALESCE(NULLIF(BTRIM(px.geo_isp), ''), 'Unknown') AS geo_isp,
            COALESCE(BTRIM(px.geo_ip), '') AS geo_ip
          FROM scheduler_pools sp
          JOIN scheduler_pool_members spm
            ON spm.pool_id = sp.id
           AND spm.node_type IN ('claude_vm', 'vm', 'account')
          LEFT JOIN accounts a
            ON ((spm.node_type = 'account' AND a.id = spm.node_id)
             OR (spm.node_type IN ('claude_vm', 'vm') AND a.vm_id = spm.node_id))
           AND a.deleted_at IS NULL
          CROSS JOIN LATERAL (
            SELECT CASE WHEN spm.node_type = 'account' THEN a.vm_id ELSE spm.node_id END AS vm_id
          ) vm_key
          LEFT JOIN vms v
            ON v.id = vm_key.vm_id
          LEFT JOIN proxies px
            ON px.id = v.proxy_id
          WHERE vm_key.vm_id IS NOT NULL AND BTRIM(vm_key.vm_id) <> ''
            AND ($1::text[] IS NULL OR sp.id = ANY($1))
          ORDER BY sp.id, vm_key.vm_id,
            CASE spm.node_type WHEN 'claude_vm' THEN 0 WHEN 'vm' THEN 1 ELSE 2 END,
            spm.created_at ASC
        ),
        extra_unpooled AS (
          SELECT DISTINCT
            '__unpooled_or_deleted__'::text AS pool_id,
            '未入池或已移除槽位'::text AS pool_name,
            'unknown'::text AS system_prompt_mode,
            cand.vm_id AS vm_id,
            ''::text AS joined_pool_at,
            COALESCE(v.email, '')::text AS email,
            COALESCE(v.created_at, '')::text AS vm_created_at,
            'unknown'::text AS plan,
            ''::text AS unschedulable_reason,
            COALESCE(NULLIF(BTRIM(px.geo_isp), ''), 'Unknown')::text AS geo_isp,
            COALESCE(BTRIM(px.geo_ip), '')::text AS geo_ip
          FROM (
            SELECT cl.slot_id AS vm_id
            FROM credential_lifecycles cl
            WHERE cl.slot_id IS NOT NULL AND BTRIM(cl.slot_id) <> ''
              AND (LOWER(COALESCE(cl.provider, '')) IN ('anthropic', 'claude') OR cl.slot_id LIKE 'cf-%')
              AND COALESCE(NULLIF(BTRIM(cl.ended_at), ''), cl.updated_at) >= $2
              AND COALESCE(NULLIF(BTRIM(cl.ended_at), ''), cl.updated_at) < $3
            UNION
            SELECT ul.vm_id AS vm_id
            FROM usage_logs ul
            WHERE ul.vm_id IS NOT NULL AND BTRIM(ul.vm_id) <> ''
              AND LOWER(COALESCE(ul.model, '')) LIKE 'claude%'
              AND ul.created_at >= $2
              AND ul.created_at < $3
          ) cand
          LEFT JOIN vms v ON v.id = cand.vm_id
          LEFT JOIN proxies px ON px.id = v.proxy_id
          WHERE $1::text[] IS NULL
            AND NOT EXISTS (SELECT 1 FROM pooled p WHERE p.vm_id = cand.vm_id)
        )
        SELECT * FROM pooled
        UNION ALL
        SELECT * FROM extra_unpooled";

    let map_pg_err = |e: tokio_postgres::Error| {
        let is_timeout = e.as_db_error().is_some_and(|d| d.code().code() == "57014");
        if is_timeout {
            (
                StatusCode::GATEWAY_TIMEOUT,
                "query_timeout",
                "pool-mortality query exceeded statement timeout".to_owned(),
            )
        } else {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "query_failed",
                format!("pool-mortality query failed: {e}"),
            )
        }
    };

    let from_iso = format_iso_ms(q.from_ms);
    let to_iso = format_iso_ms(q.to_ms);
    let lookback_iso = format_iso_ms(q.from_ms - DEATH_LOOKBACK_MS);

    let member_rows = tx
        .query(MEMBERS_SQL, &[&pool_filter, &from_iso, &to_iso])
        .await
        .map_err(map_pg_err)?;
    let mut members = Vec::with_capacity(member_rows.len());
    let mut vm_id_set = HashSet::new();
    let mut vm_ids = Vec::new();
    for r in &member_rows {
        let vm_id: String = r.get("vm_id");
        if vm_id_set.insert(vm_id.clone()) {
            vm_ids.push(vm_id.clone());
        }
        members.push(PoolMemberRecord {
            pool_id: r.get("pool_id"),
            pool_name: r.get("pool_name"),
            system_prompt_mode: r.get("system_prompt_mode"),
            vm_id,
            joined_pool_at: r.get("joined_pool_at"),
            email: r.get("email"),
            vm_created_at: r.get("vm_created_at"),
            plan: r.get("plan"),
            unschedulable_reason: r.get("unschedulable_reason"),
            geo_isp: r.get("geo_isp"),
            geo_ip: r.get("geo_ip"),
        });
    }

    if vm_ids.is_empty() {
        let _ = tx.rollback().await;
        return Ok(aggregate_pool_mortality(
            q,
            now_ms,
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        ));
    }

    const DEATHS_SQL: &str = "
        WITH raw_deaths AS (
          SELECT
            ra.vm_id,
            NULLIF(ra.account_id, '') AS account_id,
            ra.started_at AS dead_at,
            'inference'::text AS source
          FROM request_attempts ra
          WHERE ra.started_at >= $1
            AND ra.started_at < $2
            AND ra.vm_id = ANY($4)
            AND (
              ra.upstream_status = 401
              OR ra.terminal_state = 'auth_dead'
              OR ra.action = 'auth_dead'
            )
          UNION ALL
          SELECT
            cl.slot_id AS vm_id,
            NULLIF(cl.external_account_id, '') AS account_id,
            COALESCE(NULLIF(BTRIM(cl.ended_at), ''), cl.updated_at) AS dead_at,
            'lifecycle'::text AS source
          FROM credential_lifecycles cl
          WHERE cl.slot_id = ANY($4)
            AND COALESCE(NULLIF(BTRIM(cl.ended_at), ''), cl.updated_at) >= $1
            AND COALESCE(NULLIF(BTRIM(cl.ended_at), ''), cl.updated_at) < $2
            AND (
              LOWER(COALESCE(cl.status, '')) IN ('revoked', 'banned')
              OR LOWER(COALESCE(cl.end_reason, '')) IN ('oauth_revoked', 'invalid_grant', 'organization_disabled', 'auth_dead')
              OR COALESCE(cl.last_reason, '') ILIKE '%refresh grant was rejected%'
              OR COALESCE(cl.last_detail, '') ILIKE '%refresh grant was rejected%'
              OR COALESCE(cl.end_detail, '') ILIKE '%refresh grant was rejected%'
            )
        ),
        window_deaths AS (
          SELECT
            vm_id,
            MAX(account_id) AS account_id,
            MIN(dead_at) AS first_dead_at,
            BOOL_OR(source = 'lifecycle') AS has_refresh_revoked
          FROM raw_deaths
          GROUP BY vm_id
        )
        SELECT
          wd.vm_id,
          wd.first_dead_at,
          wd.has_refresh_revoked,
          COALESCE(
            (
              SELECT COALESCE(NULLIF(ra2.completed_at, ''), ra2.started_at)
              FROM request_attempts ra2
              WHERE wd.account_id IS NOT NULL
                AND ra2.account_id = wd.account_id
                AND ra2.upstream_status = 200
                AND ra2.started_at >= $3
                AND ra2.started_at < wd.first_dead_at
              ORDER BY ra2.started_at DESC
              LIMIT 1
            ),
            (
              SELECT COALESCE(NULLIF(ra3.completed_at, ''), ra3.started_at)
              FROM request_attempts ra3
              WHERE ra3.vm_id = wd.vm_id
                AND ra3.upstream_status = 200
                AND ra3.started_at >= $3
                AND ra3.started_at < wd.first_dead_at
              ORDER BY ra3.started_at DESC
              LIMIT 1
            ),
            ''
          ) AS last_ok_at
        FROM window_deaths wd";

    const USAGE_SQL: &str = "
        SELECT
          ul.vm_id,
          COUNT(*)::bigint AS total_inbound_reqs,
          COUNT(*) FILTER (
            WHERE ul.status = 200
              AND COALESCE(ul.intercept, '') <> 'refusal_guard'
              AND COALESCE(ul.error_code, '') <> 'refusal_guard'
              AND COALESCE(ul.via, '') <> 'refusal-guard'
          )::bigint AS upstream_200_reqs,
          COUNT(*) FILTER (
            WHERE ul.status = 400
              AND (
                COALESCE(ul.intercept, '') = 'refusal_guard'
                OR COALESCE(ul.error_code, '') = 'refusal_guard'
                OR COALESCE(ul.via, '') = 'refusal-guard'
              )
          )::bigint AS refusal_guard_400_reqs,
          COUNT(DISTINCT rel.request_id)::bigint AS upstream_refusal_count,
          COALESCE(
            SUM(COALESCE(ul.total_cost, ul.actual_cost, 0)) FILTER (
              WHERE ul.status = 200
                AND COALESCE(ul.intercept, '') <> 'refusal_guard'
                AND COALESCE(ul.error_code, '') <> 'refusal_guard'
                AND COALESCE(ul.via, '') <> 'refusal-guard'
            ),
            0
          )::double precision AS total_cost_usd,
          COUNT(*) FILTER (
            WHERE ul.status = 200
              AND COALESCE(ul.intercept, '') <> 'refusal_guard'
              AND COALESCE(ul.error_code, '') <> 'refusal_guard'
              AND COALESCE(ul.via, '') <> 'refusal-guard'
              AND COALESCE(ul.cache_creation_1h_tokens, 0) > 0
          )::bigint AS cache_1h_write_reqs,
          COALESCE(
            SUM(COALESCE(ul.cache_creation_1h_tokens, 0)) FILTER (
              WHERE ul.status = 200
                AND COALESCE(ul.intercept, '') <> 'refusal_guard'
                AND COALESCE(ul.error_code, '') <> 'refusal_guard'
                AND COALESCE(ul.via, '') <> 'refusal-guard'
            ),
            0
          )::bigint AS cache_1h_write_tokens,
          COALESCE(
            SUM(COALESCE(ul.cache_creation_5m_tokens, 0)) FILTER (
              WHERE ul.status = 200
                AND COALESCE(ul.intercept, '') <> 'refusal_guard'
                AND COALESCE(ul.error_code, '') <> 'refusal_guard'
                AND COALESCE(ul.via, '') <> 'refusal-guard'
            ),
            0
          )::bigint AS cache_5m_write_tokens
        FROM usage_logs ul
        LEFT JOIN refusal_evidence_logs rel ON rel.request_id = ul.request_id
        WHERE ul.created_at >= $1
          AND ul.created_at < $2
          AND ul.vm_id = ANY($3)
        GROUP BY ul.vm_id";

    const ATTEMPTS_SQL: &str = "
        WITH windowed AS (
          SELECT
            ra.vm_id,
            ra.selection_reason,
            ra.started_at,
            CASE
              WHEN NULLIF(ra.completed_at, '') IS NULL OR ra.completed_at <= ra.started_at
                THEN ra.started_at
              ELSE ra.completed_at
            END AS ended_at
          FROM request_attempts ra
          WHERE ra.started_at >= $1
            AND ra.started_at < $2
            AND ra.vm_id = ANY($3)
        ),
        spill AS (
          SELECT
            vm_id,
            COUNT(*) FILTER (WHERE selection_reason = 'session_spill_busy')::bigint AS session_spill_busy_count
          FROM windowed
          GROUP BY vm_id
        ),
        rpm AS (
          SELECT vm_id, MAX(cnt)::double precision AS peak_rpm_max, COUNT(*)::bigint AS active_minutes
          FROM (
            SELECT vm_id, LEFT(started_at, 16) AS minute_bucket, COUNT(*)::bigint AS cnt
            FROM windowed
            GROUP BY vm_id, LEFT(started_at, 16)
          ) m
          GROUP BY vm_id
        ),
        events AS (
          SELECT vm_id, started_at AS ts, 1::int AS kind, 1::int AS delta FROM windowed
          UNION ALL
          SELECT
            vm_id,
            ended_at AS ts,
            CASE WHEN ended_at <= started_at THEN 2::int ELSE 0::int END AS kind,
            -1::int AS delta
          FROM windowed
        ),
        conc_running AS (
          SELECT
            vm_id,
            SUM(delta) OVER (
              PARTITION BY vm_id
              ORDER BY ts ASC, kind ASC
              ROWS UNBOUNDED PRECEDING
            )::bigint AS conc
          FROM events
        ),
        conc AS (
          SELECT vm_id, GREATEST(MAX(conc), 0)::bigint AS peak_concurrency_max
          FROM conc_running
          GROUP BY vm_id
        )
        SELECT
          s.vm_id,
          s.session_spill_busy_count,
          COALESCE(r.peak_rpm_max, 0)::double precision AS peak_rpm_max,
          COALESCE(r.active_minutes, 0)::bigint AS active_minutes,
          COALESCE(c.peak_concurrency_max, 0)::bigint AS peak_concurrency_max
        FROM spill s
        LEFT JOIN rpm r ON r.vm_id = s.vm_id
        LEFT JOIN conc c ON c.vm_id = s.vm_id";

    let death_rows = tx
        .query(DEATHS_SQL, &[&from_iso, &to_iso, &lookback_iso, &vm_ids])
        .await
        .map_err(map_pg_err)?;
    let usage_rows = tx
        .query(USAGE_SQL, &[&from_iso, &to_iso, &vm_ids])
        .await
        .map_err(map_pg_err)?;
    let attempt_rows = tx
        .query(ATTEMPTS_SQL, &[&from_iso, &to_iso, &vm_ids])
        .await
        .map_err(map_pg_err)?;

    let _ = tx.rollback().await;

    let mut deaths = HashMap::with_capacity(death_rows.len());
    let mut refresh_revoked_vms = HashSet::new();
    for r in &death_rows {
        let vm_id: String = r.get("vm_id");
        let first_dead_at: String = r.get("first_dead_at");
        let last_ok_at: String = r.get("last_ok_at");
        let has_rr: bool = r.get("has_refresh_revoked");
        if has_rr {
            refresh_revoked_vms.insert(vm_id.clone());
        }
        deaths.insert(vm_id, classify_death_gap(&first_dead_at, &last_ok_at));
    }

    let mut usage_by_vm = HashMap::with_capacity(usage_rows.len());
    for r in &usage_rows {
        let vm_id: String = r.get("vm_id");
        usage_by_vm.insert(
            vm_id,
            VmUsageStats {
                total_inbound_reqs: r.get("total_inbound_reqs"),
                upstream_200_reqs: r.get("upstream_200_reqs"),
                refusal_guard_400_reqs: r.get("refusal_guard_400_reqs"),
                upstream_refusal_count: r.get("upstream_refusal_count"),
                total_cost_usd: r.get("total_cost_usd"),
                cache_1h_write_reqs: r.get("cache_1h_write_reqs"),
                cache_1h_write_tokens: r.get("cache_1h_write_tokens"),
                cache_5m_write_tokens: r.get("cache_5m_write_tokens"),
            },
        );
    }

    let mut attempts_by_vm = HashMap::with_capacity(attempt_rows.len());
    for r in &attempt_rows {
        let vm_id: String = r.get("vm_id");
        attempts_by_vm.insert(
            vm_id,
            VmAttemptStats {
                session_spill_busy_count: r.get("session_spill_busy_count"),
                peak_rpm_max: r.get("peak_rpm_max"),
                peak_concurrency_max: r.get("peak_concurrency_max"),
                active_minutes: r.get("active_minutes"),
            },
        );
    }

    let mut resp = aggregate_pool_mortality(
        q,
        now_ms,
        &members,
        &deaths,
        &usage_by_vm,
        &attempts_by_vm,
    );
    for pool_row in &mut resp.pools {
        let rr_count = members
            .iter()
            .filter(|m| m.pool_id == pool_row.pool_id && refresh_revoked_vms.contains(&m.vm_id))
            .count() as i64;
        pool_row.refresh_revoked_count = rr_count;
    }
    Ok(resp)
}

async fn pool_mortality(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let now_ms = state.now();
    let q = match parse_pool_mortality_query(&meta.search, now_ms) {
        Ok(q) => q,
        Err(e) => {
            return json(
                StatusCode::BAD_REQUEST,
                &make_error_body("invalid_request_error", e.code, &e.message),
            );
        }
    };

    let Some(store) = state
        .usage
        .as_ref()
        .map(|u| u.store.clone())
        .or_else(|| state.data.as_ref().map(|d| d.store.clone()))
    else {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            &make_error_body(
                "service_unavailable",
                "analytics_unavailable",
                "Analytics database store is not wired",
            ),
        );
    };

    match query_pool_mortality(&store, &q, now_ms).await {
        Ok(data) => json(StatusCode::OK, &json_val!({ "ok": true, "data": data })),
        Err((status, code, msg)) => {
            tracing::warn!(code, error = %msg, "pool-mortality analytics query failed");
            json(status, &make_error_body("analytics_error", code, &msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_now() -> i64 {
        parse_rfc3339_ms("2026-12-24T04:00:00Z").expect("fixed_now")
    }

    #[test]
    fn validates_windows_rfc3339_and_pool_ids() {
        let now = fixed_now();

        let dft = parse_pool_mortality_query("", now).expect("default 24h");
        assert_eq!(dft.window, "24h");
        assert_eq!(dft.from_rfc3339, "2026-12-23T04:00:00Z");
        assert_eq!(dft.to_rfc3339, "2026-12-24T04:00:00Z");
        assert!(dft.pool_ids.is_empty());

        let w6 = parse_pool_mortality_query("?window=6h", now).expect("6h");
        assert_eq!(w6.from_rfc3339, "2026-12-23T22:00:00Z");

        let w7 = parse_pool_mortality_query("?window=7d&pool_ids=p2,p1,p2,,p3", now).expect("7d");
        assert_eq!(w7.from_rfc3339, "2026-12-17T04:00:00Z");
        assert_eq!(w7.pool_ids, vec!["p2", "p1", "p3"]);

        let custom = parse_pool_mortality_query(
            "?window=custom&from=2026-12-20T08:00:00%2B08:00&to=2026-12-22T12:30:00Z",
            now,
        )
        .expect("custom");
        assert_eq!(custom.from_rfc3339, "2026-12-20T00:00:00Z");
        assert_eq!(custom.to_rfc3339, "2026-12-22T12:30:00Z");

        assert_eq!(
            parse_pool_mortality_query("?window=30d", now)
                .unwrap_err()
                .code,
            "invalid_window"
        );
        assert_eq!(
            parse_pool_mortality_query("?window=custom", now)
                .unwrap_err()
                .code,
            "invalid_time_range"
        );
        // Reject calendar rollover and offset-less strings.
        assert_eq!(
            parse_pool_mortality_query(
                "?window=custom&from=2026-02-30T00:00:00Z&to=2026-03-01T00:00:00Z",
                now
            )
            .unwrap_err()
            .code,
            "invalid_time_range"
        );
        assert_eq!(
            parse_pool_mortality_query(
                "?window=custom&from=2026-12-20T00:00:00&to=2026-12-21T00:00:00Z",
                now
            )
            .unwrap_err()
            .code,
            "invalid_time_range"
        );
        // Reject from >= to.
        assert_eq!(
            parse_pool_mortality_query(
                "?window=custom&from=2026-12-22T00:00:00Z&to=2026-12-22T00:00:00Z",
                now
            )
            .unwrap_err()
            .code,
            "invalid_time_range"
        );
        // Reject > 90 day span.
        assert_eq!(
            parse_pool_mortality_query(
                "?window=custom&from=2026-09-01T00:00:00Z&to=2026-12-24T00:00:00Z",
                now
            )
            .unwrap_err()
            .code,
            "window_too_large"
        );
        // Reject > 100 pool IDs.
        let many = (0..101)
            .map(|i| format!("p{i}"))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            parse_pool_mortality_query(&format!("?pool_ids={many}"), now)
                .unwrap_err()
                .code,
            "too_many_pool_ids"
        );
    }

    #[test]
    fn empty_dataset_returns_contract_arrays() {
        let now = fixed_now();
        let q = parse_pool_mortality_query("?window=24h", now).unwrap();
        let resp = aggregate_pool_mortality(
            &q,
            now,
            &[],
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        let val = serde_json::to_value(&resp).unwrap();
        assert_eq!(val["window"], "24h");
        assert_eq!(val["from"], "2026-12-23T04:00:00Z");
        assert_eq!(val["to"], "2026-12-24T04:00:00Z");
        assert_eq!(val["generated_at"], "2026-12-24T04:00:00Z");
        assert_eq!(val["pools"], json_val!([]));
        assert_eq!(val["proxy_subnets"], json_val!([]));
        assert_eq!(val["email_domains"], json_val!([]));
        assert_eq!(val["subscription_plans"], json_val!([]));
        assert_eq!(val["age_migrations"], json_val!([]));
    }

    #[test]
    fn aggregates_all_dimensions_with_upstream_200_counts() {
        let now = fixed_now();
        let q = parse_pool_mortality_query("?window=24h", now).unwrap();
        let members = vec![
            PoolMemberRecord {
                pool_id: "pool_a".into(),
                pool_name: "Zero Inject".into(),
                system_prompt_mode: "passthrough".into(),
                vm_id: "vm-1".into(),
                joined_pool_at: "2026-12-20T04:00:00Z".into(),
                email: "alice@gmail.com".into(),
                vm_created_at: "2026-12-20T03:30:00Z".into(), // age 4d, created_in_pool
                plan: "max_20x".into(),
                unschedulable_reason: String::new(),
                geo_isp: "Cogent".into(),
                geo_ip: "38.142.88.19".into(),
            },
            PoolMemberRecord {
                pool_id: "pool_a".into(),
                pool_name: "Zero Inject".into(),
                system_prompt_mode: "passthrough".into(),
                vm_id: "vm-2".into(),
                joined_pool_at: "2026-12-20T04:00:00Z".into(),
                email: "bob@hotmail.co.uk".into(),
                vm_created_at: "2026-12-10T04:00:00Z".into(), // age 14d, migrated_cross_pool
                plan: "max_20x".into(),
                unschedulable_reason: String::new(),
                geo_isp: "Cogent".into(),
                geo_ip: "38.142.88.42".into(),
            },
            PoolMemberRecord {
                pool_id: "pool_a".into(),
                pool_name: "Zero Inject".into(),
                system_prompt_mode: "passthrough".into(),
                vm_id: "vm-3".into(),
                joined_pool_at: "2026-12-24T00:00:00Z".into(),
                email: "carol@privaterelay.appleid.com".into(),
                vm_created_at: "2026-12-24T00:00:00Z".into(), // age 4h, created_in_pool
                plan: "pro".into(),
                unschedulable_reason: "auth_dead".into(), // excluded from alive_accounts
                geo_isp: String::new(),
                geo_ip: "not-an-ip".into(),
            },
        ];

        let mut deaths = HashMap::new();
        deaths.insert(
            "vm-1".to_owned(),
            classify_death_gap("2026-12-24T01:00:00Z", "2026-12-24T00:55:00Z"),
        ); // 5m -> realtime
        deaths.insert(
            "vm-2".to_owned(),
            classify_death_gap("2026-12-24T01:00:00Z", "2026-12-23T23:00:00Z"),
        ); // 2h -> delayed

        let mut usage = HashMap::new();
        usage.insert(
            "vm-1".to_owned(),
            VmUsageStats {
                total_inbound_reqs: 1200,
                upstream_200_reqs: 1000,
                refusal_guard_400_reqs: 200,
                upstream_refusal_count: 3,
                total_cost_usd: 100.12345,
                cache_1h_write_reqs: 150,
                cache_1h_write_tokens: 5000,
                cache_5m_write_tokens: 15000,
            },
        );
        usage.insert(
            "vm-2".to_owned(),
            VmUsageStats {
                total_inbound_reqs: 550,
                upstream_200_reqs: 500,
                refusal_guard_400_reqs: 50,
                upstream_refusal_count: 1,
                total_cost_usd: 49.87655,
                cache_1h_write_reqs: 50,
                cache_1h_write_tokens: 1000,
                cache_5m_write_tokens: 4000,
            },
        );

        let mut attempts = HashMap::new();
        attempts.insert(
            "vm-1".to_owned(),
            VmAttemptStats {
                session_spill_busy_count: 10,
                peak_rpm_max: 12.0,
                peak_concurrency_max: 4,
                active_minutes: 120,
            },
        );
        attempts.insert(
            "vm-2".to_owned(),
            VmAttemptStats {
                session_spill_busy_count: 5,
                peak_rpm_max: 18.5,
                peak_concurrency_max: 2,
                active_minutes: 60,
            },
        );

        let res = aggregate_pool_mortality(&q, now, &members, &deaths, &usage, &attempts);
        assert_eq!(res.pools.len(), 1);
        let p = &res.pools[0];
        assert_eq!(p.alive_accounts, 0);
        assert_eq!(p.dead_accounts, 2);
        assert_eq!(p.auth_dead_count, 2);
        assert_eq!(p.realtime_ban_count, 1);
        assert_eq!(p.delayed_discovery_count, 1);
        assert_eq!(p.other_death_count, 0);
        assert_eq!(p.total_inbound_reqs, 1750);
        assert_eq!(p.upstream_200_reqs, 1500);
        assert_eq!(p.refusal_guard_400_reqs, 250);
        assert_eq!(p.upstream_refusal_count, 4);
        assert_eq!(p.total_cost_usd, 150.0);
        assert_eq!(p.peak_concurrency_median, 3.0);
        assert_eq!(p.peak_concurrency_max, 4);
        assert_eq!(p.peak_rpm_max, 18.5);
        assert_eq!(p.session_spill_busy_count, 15);
        assert_eq!(p.cache_1h_write_reqs, 200);
        assert_eq!(p.cache_1h_write_tokens, 6000);
        assert_eq!(p.cache_5m_write_tokens, 19000);

        // Proxy subnet collapses both Cogent /24 IPs together and handles invalid IP cleanly.
        assert_eq!(res.proxy_subnets.len(), 2);
        let cogent = res
            .proxy_subnets
            .iter()
            .find(|s| s.subnet_24 == "38.142.88.0/24")
            .unwrap();
        assert_eq!(cogent.total_accounts, 2);
        assert_eq!(cogent.dead_accounts, 2);
        assert_eq!(cogent.total_cost_usd, 150.0);
        let unknown_px = res
            .proxy_subnets
            .iter()
            .find(|s| s.subnet_24 == "unknown")
            .unwrap();
        assert_eq!(unknown_px.isp, "Unknown");

        // Email domain grouping.
        assert_eq!(res.email_domains.len(), 3);
        assert!(
            res.email_domains
                .iter()
                .any(|d| d.domain_group == "gmail.com" && d.upstream_200_reqs == 1000)
        );
        assert!(
            res.email_domains
                .iter()
                .any(|d| d.domain_group == "outlook" && d.upstream_200_reqs == 500)
        );
        assert!(
            res.email_domains
                .iter()
                .any(|d| d.domain_group == "privaterelay.appleid.com" && d.dead_accounts == 0)
        );

        // Subscription plans.
        assert_eq!(res.subscription_plans.len(), 2);
        let max_plan = res
            .subscription_plans
            .iter()
            .find(|x| x.plan == "max_20x")
            .unwrap();
        assert_eq!(max_plan.total_accounts, 2);
        assert_eq!(max_plan.dead_accounts, 2);
        assert_eq!(max_plan.upstream_200_reqs, 1500);

        // Age & migration cohorts.
        assert_eq!(res.age_migrations.len(), 3);
        assert!(
            res.age_migrations
                .iter()
                .any(|a| a.age_bucket == "1-7d" && a.migration_source == "created_in_pool")
        );
        assert!(
            res.age_migrations
                .iter()
                .any(|a| a.age_bucket == "7-30d" && a.migration_source == "migrated_cross_pool")
        );
        assert!(
            res.age_migrations
                .iter()
                .any(|a| a.age_bucket == "<24h" && a.migration_source == "created_in_pool")
        );
    }

    #[test]
    fn normalizers_handle_edge_cases() {
        assert_eq!(
            classify_death_gap("2026-12-24T01:00:00Z", "2026-12-24T00:30:00Z"),
            DeathKind::Other
        ); // 30m between 10m and 1h
        assert_eq!(
            classify_death_gap("2026-12-24T01:00:00Z", ""),
            DeathKind::Other
        );
        assert_eq!(normalize_subnet_24("::ffff:38.142.88.7"), "38.142.88.0/24");
        assert_eq!(
            normalize_subnet_24("2001:db8:abcd:1234::1"),
            "2001:db8:abcd:1234::/64"
        );
        assert_eq!(
            normalize_email_domain_group("user@googlemail.com"),
            "gmail.com"
        );
        assert_eq!(normalize_email_domain_group("user@corp.example"), "custom");
        assert_eq!(normalize_email_domain_group("missing-at"), "unknown");
    }
}
