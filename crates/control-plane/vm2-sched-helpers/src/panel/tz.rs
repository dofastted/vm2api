//! Report time zones: `reportTimezone`, `zonedParts`, `zonedWallToMs`, `zonedDayStartMs`
//! (`src/lib/core/timezone.mjs:38-124`). Node asks ICU; here the zone name is resolved with the
//! ICU table vm2-core already carries (`validTimezone`) and offsets come from the system TZif files
//! (`/usr/share/zoneinfo`), including the POSIX footer rule for instants after the last transition.
//! Only canonical ids from that table are ever turned into a path. A zone whose file is missing or
//! unparsable is treated as UTC; every outcome is cached, so the fallback is logged once per zone.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// `reportTimezone(value)`: any IANA zone ICU accepts, else `UTC`.
pub fn report_timezone(value: &str) -> String {
    let z = vm2_core::routing::tz::valid_timezone_str(value);
    if z.is_empty() { "UTC".to_owned() } else { z }
}

#[derive(Clone, Debug)]
struct Rule {
    std_off: i64,
    dst_off: i64,
    /// (month, week, weekday, seconds after local midnight) for DST start / end.
    start: (i64, i64, i64, i64),
    end: (i64, i64, i64, i64),
}

#[derive(Clone, Debug, Default)]
pub struct Zone {
    transitions: Vec<i64>,
    idx: Vec<u8>,
    offs: Vec<i64>,
    first_off: i64,
    footer_std: Option<i64>,
    rule: Option<Rule>,
}

impl Zone {
    fn utc() -> Self {
        Self::default()
    }

    /// UTC offset (seconds) in effect at `t` (epoch seconds).
    pub fn offset_at(&self, t: i64) -> i64 {
        if self.transitions.is_empty() || t < self.transitions[0] {
            if self.transitions.is_empty() {
                return self.footer_offset(t).unwrap_or(self.first_off);
            }
            return self.first_off;
        }
        let last = *self.transitions.last().unwrap_or(&i64::MIN);
        if t >= last {
            if let Some(o) = self.footer_offset(t) {
                return o;
            }
        }
        let pos = self
            .transitions
            .partition_point(|&x| x <= t)
            .saturating_sub(1);
        let ti = *self.idx.get(pos).unwrap_or(&0) as usize;
        *self.offs.get(ti).unwrap_or(&self.first_off)
    }

    fn footer_offset(&self, t: i64) -> Option<i64> {
        match &self.rule {
            Some(r) => Some(rule_offset(r, t)),
            None => self.footer_std,
        }
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Day (since epoch) of the `w`-th `wd` weekday of `month` (`w == 5`: last).
fn mwd_day(year: i64, month: i64, w: i64, wd: i64) -> i64 {
    let first = days_from_civil(year, month, 1);
    let first_wd = (first + 4).rem_euclid(7);
    let mut day = first + (wd - first_wd).rem_euclid(7) + (w - 1) * 7;
    let next_month = if month == 12 {
        days_from_civil(year + 1, 1, 1)
    } else {
        days_from_civil(year, month + 1, 1)
    };
    while day >= next_month {
        day -= 7;
    }
    day
}

fn rule_offset(r: &Rule, t: i64) -> i64 {
    let (year, _, _) = civil_from_days((t + r.std_off).div_euclid(86_400));
    let at = |(m, w, d, secs): (i64, i64, i64, i64), off: i64| -> i64 {
        mwd_day(year, m, w, d) * 86_400 + secs - off
    };
    let start = at(r.start, r.std_off);
    let end = at(r.end, r.dst_off);
    let in_dst = if start < end {
        t >= start && t < end
    } else {
        !(t >= end && t < start)
    };
    if in_dst { r.dst_off } else { r.std_off }
}

/// POSIX TZ string (`EST5EDT,M3.2.0,M11.1.0`, `<-03>3`, `CST-8`) → (std offset, rule).
fn parse_posix(s: &str) -> Option<(i64, Option<Rule>)> {
    let b = s.as_bytes();
    let mut i = 0usize;
    let name = |i: &mut usize| -> Option<()> {
        if *i < b.len() && b[*i] == b'<' {
            while *i < b.len() && b[*i] != b'>' {
                *i += 1;
            }
            *i += 1;
        } else {
            let st = *i;
            while *i < b.len() && b[*i].is_ascii_alphabetic() {
                *i += 1;
            }
            if *i == st {
                return None;
            }
        }
        Some(())
    };
    let offset = |i: &mut usize| -> Option<i64> {
        let mut sign = 1;
        if *i < b.len() && (b[*i] == b'+' || b[*i] == b'-') {
            if b[*i] == b'-' {
                sign = -1;
            }
            *i += 1;
        }
        let mut parts = [0i64; 3];
        let mut k = 0;
        let st = *i;
        while *i < b.len() && (b[*i].is_ascii_digit() || b[*i] == b':') {
            if b[*i] == b':' {
                k += 1;
                if k > 2 {
                    return None;
                }
            } else {
                parts[k] = parts[k] * 10 + (b[*i] - b'0') as i64;
            }
            *i += 1;
        }
        if *i == st {
            return None;
        }
        Some(sign * (parts[0] * 3600 + parts[1] * 60 + parts[2]))
    };
    name(&mut i)?;
    // POSIX offsets are west-positive.
    let std_off = -offset(&mut i)?;
    if i >= b.len() {
        return Some((std_off, None));
    }
    name(&mut i)?;
    let mut dst_off = std_off + 3600;
    if i < b.len() && b[i] != b',' {
        dst_off = -offset(&mut i)?;
    }
    let date = |i: &mut usize| -> Option<(i64, i64, i64, i64)> {
        if *i >= b.len() || b[*i] != b',' {
            return None;
        }
        *i += 1;
        if *i >= b.len() || b[*i] != b'M' {
            return None;
        }
        *i += 1;
        let mut nums = [0i64; 3];
        for (k, n) in nums.iter_mut().enumerate() {
            let st = *i;
            while *i < b.len() && b[*i].is_ascii_digit() {
                *n = *n * 10 + (b[*i] - b'0') as i64;
                *i += 1;
            }
            if *i == st {
                return None;
            }
            if k < 2 {
                if *i >= b.len() || b[*i] != b'.' {
                    return None;
                }
                *i += 1;
            }
        }
        let mut secs = 7200;
        if *i < b.len() && b[*i] == b'/' {
            *i += 1;
            secs = offset(i)?;
        }
        Some((nums[0], nums[1], nums[2], secs))
    };
    let start = date(&mut i)?;
    let end = date(&mut i)?;
    Some((
        std_off,
        Some(Rule {
            std_off,
            dst_off,
            start,
            end,
        }),
    ))
}

fn parse_tzif(raw: &[u8]) -> Option<Zone> {
    if raw.len() < 44 || &raw[..4] != b"TZif" {
        return None;
    }
    let u32_at = |o: usize| -> Option<usize> {
        Some(u32::from_be_bytes(raw.get(o..o + 4)?.try_into().ok()?) as usize)
    };
    let counts = |o: usize| -> Option<[usize; 6]> {
        Some([
            u32_at(o + 20)?,
            u32_at(o + 24)?,
            u32_at(o + 28)?,
            u32_at(o + 32)?,
            u32_at(o + 36)?,
            u32_at(o + 40)?,
        ])
    };
    let [isut, isstd, leap, timec, typec, charc] = counts(0)?;
    let v1_len = timec * 5 + typec * 6 + charc + leap * 8 + isstd + isut;
    let (base, tsize) = if raw[4] >= b'2' && raw.get(44 + v1_len..48 + v1_len) == Some(b"TZif") {
        (44 + v1_len, 8usize)
    } else {
        (0, 4usize)
    };
    let [isut, isstd, leap, timec, typec, charc] = counts(base)?;
    let mut cur = base + 44;
    let mut transitions = Vec::with_capacity(timec);
    for _ in 0..timec {
        let t = if tsize == 8 {
            i64::from_be_bytes(raw.get(cur..cur + 8)?.try_into().ok()?)
        } else {
            i32::from_be_bytes(raw.get(cur..cur + 4)?.try_into().ok()?) as i64
        };
        transitions.push(t);
        cur += tsize;
    }
    let idx = raw.get(cur..cur + timec)?.to_vec();
    cur += timec;
    let mut offs = Vec::with_capacity(typec);
    for _ in 0..typec {
        offs.push(i32::from_be_bytes(raw.get(cur..cur + 4)?.try_into().ok()?) as i64);
        cur += 6;
    }
    cur += charc + leap * (tsize + 4) + isstd + isut;
    let first_off = offs.first().copied().unwrap_or(0);
    let mut zone = Zone {
        transitions,
        idx,
        offs,
        first_off,
        footer_std: None,
        rule: None,
    };
    if tsize == 8 {
        if let Some(rest) = raw.get(cur..) {
            let text = String::from_utf8_lossy(rest);
            let footer = text.trim_matches('\n');
            if let Some((std, rule)) = parse_posix(footer) {
                zone.footer_std = Some(std);
                zone.rule = rule;
            }
        }
    }
    Some(zone)
}

/// Root of the system TZif database.
const ZONEINFO_DIR: &str = "/usr/share/zoneinfo";

/// Parsed offsets of `name`, or `None` when it is UTC, not a canonical zone id, or `read` has no
/// valid TZif for it. Only exact canonical ids from vm2-core's ICU table (`validTimezone` output)
/// reach `read`, so a name can never escape the zoneinfo directory (`..`, absolute, backslash,
/// non-canonical case and unknown names are rejected before any IO).
fn load_zone(name: &str, read: impl FnOnce(&str) -> Option<Vec<u8>>) -> Option<Zone> {
    let canonical = vm2_core::routing::tz::valid_timezone_str(name);
    if canonical.is_empty() || canonical != name || name == "UTC" {
        return None;
    }
    parse_tzif(&read(name)?)
}

fn read_system_zone(name: &str) -> Option<Vec<u8>> {
    std::fs::read(format!("{ZONEINFO_DIR}/{name}")).ok()
}

fn zones() -> &'static Mutex<HashMap<String, Arc<Zone>>> {
    static Z: OnceLock<Mutex<HashMap<String, Arc<Zone>>>> = OnceLock::new();
    Z.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Offsets of a canonical zone name (`UTC` for unknown / missing files). Cached per name.
pub fn zone(name: &str) -> Arc<Zone> {
    if let Some(z) = zones().lock().get(name) {
        return z.clone();
    }
    let z = Arc::new(load_zone(name, read_system_zone).unwrap_or_else(|| {
        if name != "UTC" {
            tracing::warn!(zone = name, "time zone data missing; using UTC");
        }
        Zone::utc()
    }));
    zones().lock().entry(name.to_owned()).or_insert(z).clone()
}

/// `seenWallMs(ms, tz)`: the wall clock (second precision) as a UTC-epoch ms.
fn seen_wall_ms(z: &Zone, ms: i64) -> i64 {
    let s = ms.div_euclid(1000);
    (s + z.offset_at(s)) * 1000
}

/// `zonedParts(ms, tz)` → (year, month, day, hour, minute, second).
pub fn zoned_parts(z: &Zone, ms: i64) -> (i64, i64, i64, i64, i64, i64) {
    let wall = seen_wall_ms(z, ms).div_euclid(1000);
    let days = wall.div_euclid(86_400);
    let secs = wall.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    (y, m, d, secs / 3600, (secs % 3600) / 60, secs % 60)
}

/// `Date.UTC(y, m - 1, d, h, min)` with JS day overflow.
fn date_utc(y: i64, m: i64, d: i64, h: i64, min: i64) -> i64 {
    let ym = y * 12 + (m - 1);
    let (yy, mm) = (ym.div_euclid(12), ym.rem_euclid(12) + 1);
    (days_from_civil(yy, mm, 1) + d - 1) * 86_400_000 + h * 3_600_000 + min * 60_000
}

/// `zonedWallToMs({ year, month, day, hour, minute }, tz)`.
pub fn zoned_wall_to_ms(z: &Zone, y: i64, m: i64, d: i64, h: i64, min: i64) -> i64 {
    let target = date_utc(y, m, d, h, min);
    let mut ms = target;
    let mut matched = None;
    for _ in 0..3 {
        let seen = seen_wall_ms(z, ms);
        if seen == target {
            matched = Some(ms);
            break;
        }
        ms += target - seen;
    }
    if let Some(found) = matched {
        let mut best = found;
        for shift in [3_600_000, 1_800_000, 7_200_000] {
            let earlier = best - shift;
            if seen_wall_ms(z, earlier) == target {
                best = earlier;
                break;
            }
        }
        return best;
    }
    let (mut lo, mut hi) = (ms, ms);
    for _ in 0..6 {
        if seen_wall_ms(z, lo) < target {
            break;
        }
        lo -= 3_600_000;
    }
    for _ in 0..6 {
        if seen_wall_ms(z, hi) >= target {
            break;
        }
        hi += 3_600_000;
    }
    if seen_wall_ms(z, lo) < target && seen_wall_ms(z, hi) >= target {
        let mut lo_s = lo.div_euclid(1000);
        let mut hi_s = (hi + 999).div_euclid(1000);
        while lo_s + 1 < hi_s {
            let mid = (lo_s + hi_s).div_euclid(2);
            if seen_wall_ms(z, mid * 1000) >= target {
                hi_s = mid;
            } else {
                lo_s = mid;
            }
        }
        return hi_s * 1000;
    }
    ms
}

/// `zonedDayStartMs(ms, tz, dayOffset)`.
pub fn zoned_day_start_ms(tz: &str, ms: i64, day_offset: i64) -> i64 {
    let z = zone(tz);
    let (y, m, d, _, _, _) = zoned_parts(&z, ms);
    zoned_wall_to_ms(&z, y, m, d + day_offset, 0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// 2026-12-17T16:00:00Z = 2026-12-18 00:00 in Asia/Shanghai (UTC+8, no DST).
    const SHANGHAI_MIDNIGHT_MS: i64 = 1_797_523_200_000;

    #[test]
    fn non_utc_zone_is_read_from_the_system_database() {
        let z = zone("Asia/Shanghai");
        assert_eq!(z.offset_at(SHANGHAI_MIDNIGHT_MS / 1000), 8 * 3600);
        assert_eq!(
            zoned_parts(&z, SHANGHAI_MIDNIGHT_MS - 1000),
            (2026, 12, 17, 23, 59, 59)
        );
        assert_eq!(
            zoned_parts(&z, SHANGHAI_MIDNIGHT_MS),
            (2026, 12, 18, 0, 0, 0)
        );
        assert_eq!(
            zoned_day_start_ms("Asia/Shanghai", SHANGHAI_MIDNIGHT_MS + 3_600_000, 0),
            SHANGHAI_MIDNIGHT_MS
        );
    }

    #[test]
    fn zones_are_loaded_once_and_cached_including_the_utc_fallback() {
        let a = zone("Asia/Shanghai");
        assert!(Arc::ptr_eq(&a, &zone("Asia/Shanghai")));
        // Unknown / unsafe names fall back to UTC once and are then served from the cache, so the
        // "time zone data missing" warning is not repeated on every call.
        for name in ["Not/AZone", "../../etc/passwd"] {
            let first = zone(name);
            assert_eq!(first.offset_at(0), 0);
            assert!(Arc::ptr_eq(&first, &zone(name)));
        }
        assert_eq!(zone("UTC").offset_at(SHANGHAI_MIDNIGHT_MS / 1000), 0);
    }

    #[test]
    fn load_zone_only_hands_canonical_ids_to_the_reader() {
        let shanghai = std::fs::read(format!("{ZONEINFO_DIR}/Asia/Shanghai")).ok();
        for bad in [
            "UTC",
            "",
            "../../etc/passwd",
            "/etc/localtime",
            "Asia/../../etc/passwd",
            "Asia/Shanghai/..",
            "Asia\\Shanghai",
            "asia/shanghai",
            " Asia/Shanghai",
            "Asia/Kolkata", // valid alias, but not the canonical id the table resolves it to
            "+08:00",
            "Not/AZone",
        ] {
            let calls = RefCell::new(Vec::<String>::new());
            let got = load_zone(bad, |n| {
                calls.borrow_mut().push(n.to_owned());
                shanghai.clone()
            });
            assert!(got.is_none(), "{bad:?} must not load");
            assert!(
                calls.borrow().is_empty(),
                "{bad:?} must not reach the reader"
            );
        }

        let calls = RefCell::new(Vec::<String>::new());
        let fake = |n: &str| {
            calls.borrow_mut().push(n.to_owned());
            None
        };
        assert!(load_zone("Asia/Shanghai", fake).is_none());
        assert_eq!(*calls.borrow(), ["Asia/Shanghai"]);
        assert!(load_zone("Europe/Berlin", |_| Some(b"not tzif".to_vec())).is_none());
    }
}
