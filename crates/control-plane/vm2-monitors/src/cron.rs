//! The part of croner 10 (`new Cron(pattern, { timezone, mode: '5-part' })`, `nextRun()`) the VM test
//! schedule uses: 5-field patterns (second fixed at 0) with numbers, `*`, lists, ranges and steps;
//! day-of-month / day-of-week OR-ed when both are restricted (croner's default `domAndDow: false`);
//! the next run is the first matching wall time strictly after `from` (whole seconds, `+1 s`), turned
//! into an instant with croner's `fromTZ` rules (ambiguous → the earlier instant, one hour back;
//! skipped → the later candidate). Offsets come from the system zone files (vm2-panel `tz`).
//! Not supported (never written by the runner, which compiles structured schedules): `L`, `W`, `#`,
//! `?`, month / weekday names, nicknames — they are rejected as invalid.

use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronSpec {
    minute: [bool; 60],
    hour: [bool; 24],
    /// Index 0 = day 1.
    dom: [bool; 31],
    month: [bool; 12],
    dow: [bool; 7],
    star_dom: bool,
    star_dow: bool,
}

fn set_field(arr: &mut [bool], name: &str, raw: &str, offset: i64) -> Result<(), String> {
    if raw.is_empty() {
        return Err(format!(
            "CronPattern: configuration entry {name} ({raw}) is empty, check for trailing spaces."
        ));
    }
    if raw == "*" {
        arr.iter_mut().for_each(|b| *b = true);
        return Ok(());
    }
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() > 1 {
        for p in parts {
            set_field(arr, name, p, offset)?;
        }
        return Ok(());
    }
    let len = arr.len() as i64;
    let mut put = |v: i64| -> Result<(), String> {
        let v = if name == "dayOfWeek" && v == 7 { 0 } else { v };
        if v < 0 || v >= len {
            return Err(format!("CronPattern: Invalid value for {name}: {v}"));
        }
        arr[v as usize] = true;
        Ok(())
    };
    let num = |s: &str| -> Result<i64, String> {
        // parseInt: leading digits.
        let d: String = s.chars().take_while(char::is_ascii_digit).collect();
        d.parse::<i64>()
            .map_err(|_| format!("CronPattern: {name} is not a number: '{s}'"))
    };
    if let Some((range, step)) = raw.split_once('/') {
        let step = num(step)?;
        if step == 0 {
            return Err("CronPattern: Syntax error, illegal stepping: 0".into());
        }
        if step > len {
            return Err(format!(
                "CronPattern: Syntax error, steps cannot be greater than maximum value of part ({len})"
            ));
        }
        let (lo, hi) = match range.split_once('-') {
            Some((a, b)) => (num(a)? + offset, num(b)? + offset),
            None if range == "*" => (0, len - 1),
            None => (num(range)? + offset, len - 1),
        };
        if lo > hi {
            return Err(format!(
                "CronPattern: From value is larger than to value: '{raw}'"
            ));
        }
        let mut v = lo;
        while v <= hi {
            put(v)?;
            v += step;
        }
        return Ok(());
    }
    if let Some((a, b)) = raw.split_once('-') {
        let (lo, hi) = (num(a)? + offset, num(b)? + offset);
        if lo > hi {
            return Err(format!(
                "CronPattern: From value is larger than to value: '{raw}'"
            ));
        }
        for v in lo..=hi {
            put(v)?;
        }
        return Ok(());
    }
    put(num(raw)? + offset)
}

impl CronSpec {
    /// `new CronPattern(pattern, tz, { mode: '5-part' })`.
    pub fn parse(pattern: &str) -> Result<Self, String> {
        let parts: Vec<&str> = pattern.split_whitespace().collect();
        if parts.len() < 5 || parts.len() > 7 {
            return Err(format!(
                "CronPattern: invalid configuration format ('{pattern}'), exactly five, six, or seven space separated parts are required."
            ));
        }
        if parts.len() != 5 {
            return Err(format!(
                "CronPattern: mode '5-part' requires exactly 5 parts, but pattern '{pattern}' has {} parts.",
                parts.len()
            ));
        }
        for (i, p) in parts.iter().enumerate() {
            if !p
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'/' | b'*' | b',' | b'-'))
            {
                return Err(format!(
                    "CronPattern: configuration entry {} ({p}) contains illegal characters.",
                    i + 1
                ));
            }
        }
        let mut s = Self {
            minute: [false; 60],
            hour: [false; 24],
            dom: [false; 31],
            month: [false; 12],
            dow: [false; 7],
            star_dom: parts[2] == "*",
            star_dow: parts[4] == "*",
        };
        set_field(&mut s.minute, "minute", parts[0], 0)?;
        set_field(&mut s.hour, "hour", parts[1], 0)?;
        set_field(&mut s.dom, "day", parts[2], -1)?;
        set_field(&mut s.month, "month", parts[3], -1)?;
        set_field(&mut s.dow, "dayOfWeek", parts[4], 0)?;
        Ok(s)
    }

    fn day_matches(&self, y: i64, m: i64, d: i64) -> bool {
        let dm = self.dom[(d - 1) as usize];
        if self.star_dow {
            return dm;
        }
        let w = weekday(y, m, d);
        let dw = self.dow[w as usize];
        if self.star_dom { dm && dw } else { dm || dw }
    }

    /// The first matching wall second `>= start` (wall epoch seconds), searching ~30 years.
    fn next_wall(&self, start: i64) -> Option<i64> {
        let first_day = start.div_euclid(86_400);
        let mut from_sec = start.rem_euclid(86_400);
        for day in first_day..first_day + 366 * 30 {
            let (y, m, d) = civil_from_days(day);
            if self.month[(m - 1) as usize] && self.day_matches(y, m, d) {
                // first hh:mm:00 >= from_sec
                let first_min = (from_sec + 59) / 60;
                for mins in first_min..1440 {
                    let (h, mi) = (mins / 60, mins % 60);
                    if self.hour[h as usize] && self.minute[mi as usize] {
                        return Some(day * 86_400 + mins * 60);
                    }
                }
            }
            from_sec = 0;
        }
        None
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 0 = Sunday.
fn weekday(y: i64, m: i64, d: i64) -> i64 {
    (days_from_civil(y, m, d) + 4).rem_euclid(7)
}

/// A zone's offsets (seconds east of UTC at a unix second).
pub trait Offsets: Send + Sync {
    fn offset_at(&self, unix_secs: i64) -> i64;
}

impl Offsets for vm2_panel::tz::Zone {
    fn offset_at(&self, unix_secs: i64) -> i64 {
        vm2_panel::tz::Zone::offset_at(self, unix_secs)
    }
}

/// The zone of an IANA name (system zone files; unknown → UTC, logged once by vm2-panel).
pub fn zone(name: &str) -> Arc<vm2_panel::tz::Zone> {
    vm2_panel::tz::zone(name)
}

/// Wall clock second (as an epoch second) of the instant `ms` (`toTZ`, sub-second dropped).
fn wall_of(z: &dyn Offsets, ms: i64) -> i64 {
    let s = ms.div_euclid(1000);
    s + z.offset_at(s)
}

/// croner `fromTZ(wall, false)`: the instant (ms) of a wall second.
fn from_tz(z: &dyn Offsets, wall: i64) -> i64 {
    let t = wall * 1000;
    let a = (wall - wall_of(z, t)) * 1000;
    let o = t + a;
    let h = wall_of(z, o);
    if h == wall {
        let u = o - 3_600_000;
        return if wall_of(z, u) == wall { u } else { o };
    }
    let l = o + (wall - h) * 1000;
    if wall_of(z, l) == wall {
        return l;
    }
    o.max(l)
}

/// `cron.nextRun(from)` in milliseconds (`None`: no upcoming run).
pub fn next_run(spec: &CronSpec, z: &dyn Offsets, from_ms: i64) -> Option<i64> {
    let start = wall_of(z, from_ms) + 1;
    let wall = spec.next_wall(start)?;
    Some(from_tz(z, wall))
}

/// `new Cron(pattern, { timezone, mode: '5-part', paused: true }).nextRun()` (the validator).
pub fn validate(pattern: &str, timezone: &str, now_ms: i64) -> Result<i64, String> {
    let spec = CronSpec::parse(pattern)?;
    let z = zone(timezone);
    next_run(&spec, z.as_ref(), now_ms).ok_or_else(|| "no upcoming run".to_owned())
}
