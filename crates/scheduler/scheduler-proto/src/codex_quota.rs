use serde_json::Value;

pub const WINDOW_5H_MINUTES: i64 = 300;
pub const WINDOW_7D_MINUTES: i64 = 10_080;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaField {
    Window5h = 0,
    Window7d = 1,
    Credits = 2,
    Reset5h = 3,
    Reset7d = 4,
}

impl QuotaField {
    pub const ALL: [QuotaField; 5] = [
        Self::Window5h,
        Self::Window7d,
        Self::Credits,
        Self::Reset5h,
        Self::Reset7d,
    ];
    pub const WINDOWS: [QuotaField; 2] = [Self::Window5h, Self::Window7d];
    pub const RESETS: [QuotaField; 2] = [Self::Reset5h, Self::Reset7d];

    pub fn window_from_minutes(minutes: i64) -> Option<Self> {
        match minutes {
            WINDOW_5H_MINUTES => Some(Self::Window5h),
            WINDOW_7D_MINUTES => Some(Self::Window7d),
            _ => None,
        }
    }

    pub fn window_minutes(self) -> Option<i64> {
        match self {
            Self::Window5h | Self::Reset5h => Some(WINDOW_5H_MINUTES),
            Self::Window7d | Self::Reset7d => Some(WINDOW_7D_MINUTES),
            Self::Credits => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Window5h | Self::Reset5h => "5h",
            Self::Window7d | Self::Reset7d => "7d",
            Self::Credits => "credits",
        }
    }
}

pub fn quota_account(session_key: &str) -> Option<&str> {
    let k = session_key.trim();
    (!k.is_empty() && !k.starts_with("codex_vm:")).then_some(k)
}

/// A passive marker owns its windows; only pre-marker rows fall back to the column.
pub fn runtime_quota_account<'a>(extra: &'a Value, column: Option<&'a str>) -> Option<&'a str> {
    match extra.get("codex_quota_account") {
        Some(marker) => marker.as_str(),
        None => column,
    }
}

pub fn legacy_quota_owned(extra: &Value, column: Option<&str>, account: Option<&str>) -> bool {
    extra.get("codex_grant_version").is_none()
        && account.is_some_and(|key| {
            key.starts_with("openai:") && runtime_quota_account(extra, column) == Some(key)
        })
}

/// Below 1e12 is epoch seconds; at or above is milliseconds.
const SECONDS_BELOW: f64 = 1e12;

fn epoch_number_ms(n: f64) -> Option<u64> {
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    let ms = if n < SECONDS_BELOW { n * 1000.0 } else { n };
    (ms < 8.64e15).then_some(ms as u64)
}

pub fn parse_sample_time(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => epoch_number_ms(n.as_f64()?),
        Value::String(s) => parse_sample_time_str(s),
        _ => None,
    }
}

pub fn parse_sample_time_str(s: &str) -> Option<u64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(n) = t.parse::<f64>() {
        return epoch_number_ms(n);
    }
    parse_iso_ms(t)
}

fn parse_iso_ms(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        let part = b.get(from..from + len)?;
        part.iter()
            .all(u8::is_ascii_digit)
            .then(|| std::str::from_utf8(part).ok()?.parse().ok())?
    };
    let year = num(0, 4)?;
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let (month, day) = (num(5, 2)?, num(8, 2)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut i = 10;
    let (mut hour, mut minute, mut second, mut millis) = (0, 0, 0, 0);
    if matches!(b.get(i), Some(b'T' | b't' | b' ')) {
        hour = num(i + 1, 2)?;
        if b.get(i + 3) != Some(&b':') {
            return None;
        }
        minute = num(i + 4, 2)?;
        i += 6;
        if b.get(i) == Some(&b':') {
            second = num(i + 1, 2)?;
            i += 3;
            if b.get(i) == Some(&b'.') {
                i += 1;
                let start = i;
                while b.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
                if i == start {
                    return None;
                }
                let frac = &s[start..i.min(start + 3)];
                millis = frac.parse::<i64>().ok()? * 10_i64.pow(3 - frac.len() as u32);
            }
        }
        if hour > 23 || minute > 59 || second > 60 {
            return None;
        }
    }
    let offset_min = match b.get(i) {
        None => 0,
        Some(b'Z' | b'z') if i + 1 == b.len() => 0,
        Some(sign @ (b'+' | b'-')) => {
            let oh = num(i + 1, 2)?;
            let om = match b.get(i + 3) {
                Some(b':') => num(i + 4, 2)?,
                _ => num(i + 3, 2)?,
            };
            let tail = if b.get(i + 3) == Some(&b':') { 6 } else { 5 };
            if i + tail != b.len() {
                return None;
            }
            let m = oh * 60 + om;
            if *sign == b'+' { m } else { -m }
        }
        _ => return None,
    };
    // Howard Hinnant's days-from-civil.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let ms = ((days * 24 + hour) * 60 + minute - offset_min) * 60_000 + second * 1000 + millis;
    u64::try_from(ms).ok().filter(|ms| *ms > 0)
}

pub fn clamp_sample_time(at: u64, now_ms: u64) -> u64 {
    at.min(now_ms)
}

/// Future held stamps rank oldest (0) so clock skew never blocks valid readings.
pub fn held_rank(at: u64, now_ms: u64) -> u64 {
    if at > now_ms { 0 } else { at }
}

pub fn incoming_wins(incoming: Option<u64>, held: Option<u64>, now_ms: u64) -> bool {
    SampleOrder::Timestamp.accepts(incoming, held, now_ms)
}

#[derive(Clone, Copy)]
pub enum SampleOrder {
    Timestamp,
    PassiveFrame,
    /// Repeated stream fields only replace strictly older values, never win ties.
    PassiveCarried {
        carried: Applied,
    },
}

impl SampleOrder {
    pub fn accepts(self, incoming: Option<u64>, held: Option<u64>, now_ms: u64) -> bool {
        let Some(old) = held else { return true };
        let Some(raw) = incoming else { return false };
        let at = clamp_sample_time(raw, now_ms);
        at > held_rank(old, now_ms) || (matches!(self, Self::PassiveFrame) && at == old)
    }

    pub fn for_field(self, i: usize) -> Self {
        match self {
            Self::PassiveCarried { carried } if carried[i] => Self::Timestamp,
            Self::PassiveCarried { .. } => Self::PassiveFrame,
            order => order,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QuotaOrigin {
    #[default]
    Copy,
    Local(u64),
    Row(u64),
    Disk,
    DiskFallback,
}

impl QuotaOrigin {
    /// At equal sample time: never replace unacked `Local`; `Disk` never replaces `Row`.
    pub fn seed_wins_tie(self, held: Self) -> bool {
        match (self, held) {
            (_, Self::Local(_)) | (Self::DiskFallback | Self::Copy | Self::Local(_), _) => false,
            (Self::Row(new), Self::Row(old)) => new >= old,
            (Self::Row(_), _) => true,
            (Self::Disk, Self::Row(_)) => false,
            (Self::Disk, _) => true,
        }
    }
}

/// High-water mark of a skewed producer so replayed future stamps cannot advance time.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct FutureClamp {
    raw: u64,
    clamped: u64,
    // Track only skewed stamps above the effective time so normal observations still advance.
    #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    earlier: std::collections::BTreeSet<u64>,
}

impl FutureClamp {
    pub fn from_record(value: &Value) -> Option<Self> {
        let raw = value.get("raw")?.as_u64()?;
        let clamped = value.get("clamped")?.as_u64()?;
        let earlier = value
            .get("earlier")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .filter(|at| *at > clamped && *at < raw)
            .collect();
        (raw > clamped && clamped > 0).then_some(Self {
            raw,
            clamped,
            earlier,
        })
    }

    /// Preserve highest producer stamp and its first observation time across promotion races.
    pub fn restore(memo: &mut Option<Self>, stored: Option<Self>) {
        let Some(mut next) = stored else { return };
        if let Some(old) = memo {
            if old.raw > next.raw || (old.raw == next.raw && old.clamped < next.clamped) {
                std::mem::swap(old, &mut next);
            }
            next.earlier.insert(old.raw);
            next.earlier.append(&mut old.earlier);
            next.earlier
                .retain(|at| *at > next.clamped && *at < next.raw);
        }
        *memo = Some(next);
    }

    pub fn apply(memo: &mut Option<FutureClamp>, at: u64, now_ms: u64) -> u64 {
        match memo {
            Some(m) if m.raw == at || m.earlier.contains(&at) || (at > now_ms && at < m.raw) => {
                m.clamped = clamp_sample_time(m.clamped, now_ms);
                if at < m.raw && at > m.clamped {
                    m.earlier.insert(at);
                }
                m.clamped
            }
            _ if at <= now_ms => at,
            _ => {
                let mut earlier = std::collections::BTreeSet::new();
                if let Some(old) = memo.take().filter(|old| old.raw > now_ms) {
                    earlier = old.earlier;
                    earlier.retain(|stamp| *stamp > now_ms);
                    earlier.insert(old.raw);
                }
                *memo = Some(FutureClamp {
                    raw: at,
                    clamped: now_ms,
                    earlier,
                });
                now_ms
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Stamped<T> {
    pub value: T,
    pub at: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuotaFields<T> {
    pub account: Option<String>,
    pub future: [Option<FutureClamp>; 5],
    pub fields: [Option<Stamped<T>>; 5],
}

impl<T> Default for QuotaFields<T> {
    fn default() -> Self {
        Self {
            account: None,
            future: Default::default(),
            fields: Default::default(),
        }
    }
}

impl<T> QuotaFields<T> {
    pub fn get(&self, f: QuotaField) -> Option<&Stamped<T>> {
        self.fields[f as usize].as_ref()
    }

    pub fn set(&mut self, f: QuotaField, v: Option<Stamped<T>>) {
        self.fields[f as usize] = v;
    }
}

pub type Applied = [bool; 5];

pub fn merge_fields<T>(
    held: QuotaFields<T>,
    incoming: QuotaFields<T>,
    now_ms: u64,
    order: SampleOrder,
) -> (QuotaFields<T>, Applied) {
    let mut out = held;
    let switched = matches!((&out.account, &incoming.account), (Some(a), Some(b)) if a != b);
    if switched {
        out.fields = Default::default();
        out.future = Default::default();
    }
    if incoming.account.is_some() {
        out.account = incoming.account;
    }
    let mut applied = [false; 5];
    for (i, inc) in incoming.fields.into_iter().enumerate() {
        let Some(mut inc) = inc else { continue };
        inc.at = inc.at.map(|at| {
            if matches!(order, SampleOrder::Timestamp) {
                FutureClamp::apply(&mut out.future[i], at, now_ms)
            } else {
                clamp_sample_time(at, now_ms)
            }
        });
        if order.for_field(i).accepts(
            inc.at,
            out.fields[i].as_ref().map(|h| h.at.unwrap_or(0)),
            now_ms,
        ) {
            out.fields[i] = Some(inc);
            applied[i] = true;
        }
    }
    (out, applied)
}

/// Pass disk before the committed runtime row so the row wins same-ms ties.
pub fn newest_fields<T: Clone>(
    sources: &[&QuotaFields<T>],
    account: Option<&str>,
    now_ms: u64,
) -> QuotaFields<T> {
    newest_fields_sourced(sources, account, now_ms).0
}

pub fn newest_fields_sourced<T: Clone>(
    sources: &[&QuotaFields<T>],
    account: Option<&str>,
    now_ms: u64,
) -> (QuotaFields<T>, [Option<usize>; 5]) {
    let mut out = QuotaFields {
        account: account.map(str::to_owned),
        ..Default::default()
    };
    let mut from = [None; 5];
    for (index, src) in sources.iter().enumerate() {
        if let (Some(want), Some(have)) = (account, src.account.as_deref())
            && want != have
        {
            continue;
        }
        for (memo, stored) in out.future.iter_mut().zip(src.future.iter().cloned()) {
            FutureClamp::restore(memo, stored);
        }
        for f in QuotaField::ALL {
            let Some(cand) = src.get(f) else { continue };
            let rank = cand.at.map(|at| held_rank(at, now_ms));
            if out.get(f).is_none_or(|best| {
                SampleOrder::PassiveFrame.accepts(rank, Some(best.at.unwrap_or(0)), now_ms)
            }) {
                out.set(f, Some(cand.clone()));
                from[f as usize] = Some(index);
            }
        }
    }
    (out, from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_800_000_000_000;
    const DAY: u64 = 86_400_000;

    fn st(value: f64, at: u64) -> Option<Stamped<f64>> {
        Some(Stamped {
            value,
            at: Some(at),
        })
    }

    fn rec(
        account: Option<&str>,
        w5: Option<Stamped<f64>>,
        w7: Option<Stamped<f64>>,
        credits: Option<Stamped<f64>>,
    ) -> QuotaFields<f64> {
        QuotaFields {
            account: account.map(str::to_owned),
            fields: [w5, w7, credits, None, None],
            future: Default::default(),
        }
    }

    fn values(r: &QuotaFields<f64>) -> [Option<f64>; 3] {
        std::array::from_fn(|i| r.fields[i].as_ref().map(|s| s.value))
    }

    enum Case {
        OrderedFrames,
        Merge {
            writes: Vec<(QuotaFields<f64>, u64)>,
            expect: [Option<f64>; 3],
        },
        Seed {
            sources: Vec<QuotaFields<f64>>,
            account: Option<&'static str>,
            now: u64,
            expect: [Option<f64>; 3],
        },
        FutureResend {
            sends: Vec<(u64, u64)>,
            held_after_first: u64,
            expect_wins: Vec<bool>,
        },
        Parse {
            input: Value,
            expect: Option<u64>,
        },
        Window {
            minutes: i64,
            expect: Option<QuotaField>,
        },
    }

    #[test]
    fn carried_stream_field_does_not_win_a_tie() {
        let held = rec(None, st(100.0, NOW), None, None);
        let incoming = rec(None, st(30.0, NOW), st(42.0, NOW + 1000), None);
        let mut carried = [false; 5];
        carried[QuotaField::Window5h as usize] = true;
        let order = SampleOrder::PassiveCarried { carried };
        let (out, applied) = merge_fields(held, incoming.clone(), NOW + 1000, order);
        assert_eq!(values(&out), [Some(100.0), Some(42.0), None]);
        assert_eq!(applied[..2], [false, true]);
        let (out, _) = merge_fields(QuotaFields::default(), incoming.clone(), NOW + 1000, order);
        assert_eq!(values(&out), [Some(30.0), Some(42.0), None]);
        let older = rec(None, st(100.0, NOW - 1), None, None);
        let (out, _) = merge_fields(older, incoming, NOW + 1000, order);
        assert_eq!(values(&out), [Some(30.0), Some(42.0), None]);
    }

    #[test]
    fn codex_quota_merge_rule_table() {
        let a = Some("openai:acct-a");
        let b = Some("openai:acct-b");
        let table: Vec<(&str, Case)> = vec![
            (
                "4578-P1-1 an older probe does not overwrite a newer passive reading",
                Case::Merge {
                    writes: vec![
                        (rec(a, st(100.0, NOW), st(40.0, NOW), None), NOW),
                        (
                            rec(a, st(30.0, NOW - 5_000), st(12.0, NOW - 5_000), None),
                            NOW + 1,
                        ),
                    ],
                    expect: [Some(100.0), Some(40.0), None],
                },
            ),
            (
                "4578-P1-2 a window is identified by its length: 300 = 5h",
                Case::Window {
                    minutes: 300,
                    expect: Some(QuotaField::Window5h),
                },
            ),
            (
                "4578-P1-2 a window is identified by its length: 10080 = 7d",
                Case::Window {
                    minutes: 10_080,
                    expect: Some(QuotaField::Window7d),
                },
            ),
            (
                "4578-P1-2 a custom 1440-minute window is neither standard window",
                Case::Window {
                    minutes: 1_440,
                    expect: None,
                },
            ),
            (
                "4578-P1-3 the seed takes the newer vm.json reading over a stale row",
                Case::Seed {
                    sources: vec![
                        rec(a, st(88.0, NOW - 60_000), st(41.0, NOW - 60_000), None),
                        rec(None, st(30.0, NOW - 600_000), st(10.0, NOW - 600_000), None),
                    ],
                    account: a,
                    now: NOW,
                    expect: [Some(88.0), Some(41.0), None],
                },
            ),
            (
                "4578-P1-4 the promotion seed takes what the old leader persisted later",
                Case::Merge {
                    writes: vec![
                        (
                            rec(a, st(30.0, NOW - 600_000), st(10.0, NOW - 600_000), None),
                            NOW - 500_000,
                        ),
                        (
                            rec(a, st(88.0, NOW - 60_000), st(41.0, NOW - 60_000), None),
                            NOW,
                        ),
                    ],
                    expect: [Some(88.0), Some(41.0), None],
                },
            ),
            (
                "4598-P1-1 a row without an account still merges with the keyed reading",
                Case::Merge {
                    writes: vec![
                        (rec(None, st(100.0, NOW), st(40.0, NOW), None), NOW),
                        (
                            rec(a, st(30.0, NOW - 5_000), st(12.0, NOW - 5_000), None),
                            NOW + 1,
                        ),
                    ],
                    expect: [Some(100.0), Some(40.0), None],
                },
            ),
            (
                "4598-P1-2 an older credits=true does not overwrite a newer credits=false",
                Case::Merge {
                    writes: vec![
                        (rec(a, None, None, st(0.0, NOW)), NOW),
                        (rec(a, None, None, st(1.0, NOW - 5_000)), NOW + 1),
                    ],
                    expect: [None, None, Some(0.0)],
                },
            ),
            (
                "4598-P1-3 two official probes answering out of order keep the newer one",
                Case::Merge {
                    writes: vec![
                        (
                            rec(a, st(100.0, NOW - 1_000), st(50.0, NOW - 1_000), None),
                            NOW,
                        ),
                        (
                            rec(a, st(30.0, NOW - 2_000), st(20.0, NOW - 2_000), None),
                            NOW + 1,
                        ),
                    ],
                    expect: [Some(100.0), Some(50.0), None],
                },
            ),
            (
                "4598-P1-4 a 429 with only limited_until carries no field and takes nothing",
                Case::Merge {
                    writes: vec![
                        (
                            rec(a, st(100.0, NOW - 60_000), st(50.0, NOW - 60_000), None),
                            NOW - 60_000,
                        ),
                        (rec(a, None, None, None), NOW),
                    ],
                    expect: [Some(100.0), Some(50.0), None],
                },
            ),
            (
                "4635-P1-1 the seed picks credits by their own time, not the window time",
                Case::Seed {
                    sources: vec![
                        rec(
                            a,
                            st(100.0, NOW - 120_000),
                            st(100.0, NOW - 120_000),
                            st(1.0, NOW - 120_000),
                        ),
                        rec(
                            None,
                            st(100.0, NOW - 120_000),
                            st(100.0, NOW - 120_000),
                            st(0.0, NOW - 60_000),
                        ),
                    ],
                    account: a,
                    now: NOW,
                    expect: [Some(100.0), Some(100.0), Some(0.0)],
                },
            ),
            (
                "4635-P1-2 a newer control-plane credits=false replaces an older official true",
                Case::Merge {
                    writes: vec![
                        (rec(a, None, None, st(1.0, NOW - 30_000)), NOW - 30_000),
                        (rec(a, None, None, st(0.0, NOW - 10_000)), NOW),
                    ],
                    expect: [None, None, Some(0.0)],
                },
            ),
            (
                "4635-P1-3 a 7d-only reading does not zero the 5h window",
                Case::Merge {
                    writes: vec![
                        (
                            rec(a, st(100.0, NOW - 120_000), st(40.0, NOW - 120_000), None),
                            NOW - 120_000,
                        ),
                        (rec(a, None, st(50.0, NOW - 60_000), None), NOW),
                    ],
                    expect: [Some(100.0), Some(50.0), None],
                },
            ),
            (
                "4635-P2-1 a numeric millisecond string parses",
                Case::Parse {
                    input: json!("1800000000000"),
                    expect: Some(NOW),
                },
            ),
            (
                "4635-P2-2 a future-stamped reading does not block a later normal one",
                Case::Merge {
                    writes: vec![
                        (rec(a, st(100.0, NOW + DAY), st(40.0, NOW + DAY), None), NOW),
                        (
                            rec(a, st(30.0, NOW + 60_000), st(12.0, NOW + 60_000), None),
                            NOW + 60_000,
                        ),
                    ],
                    expect: [Some(30.0), Some(12.0), None],
                },
            ),
            (
                "4649 same-ms ordered frames supersede opening headers",
                Case::OrderedFrames,
            ),
            (
                "4649 equal timestamps keep held fields and fill missing windows",
                Case::Merge {
                    writes: vec![
                        (rec(a, st(100.0, NOW), None, st(0.0, NOW)), NOW),
                        (rec(a, st(20.0, NOW), st(50.0, NOW), st(1.0, NOW)), NOW + 1),
                    ],
                    expect: [Some(100.0), Some(50.0), Some(0.0)],
                },
            ),
            (
                "4649-P1-1 a probe without credits keeps the held credits=false",
                Case::Merge {
                    writes: vec![
                        (
                            rec(
                                a,
                                st(100.0, NOW - 300_000),
                                st(100.0, NOW - 300_000),
                                st(1.0, NOW - 300_000),
                            ),
                            NOW - 300_000,
                        ),
                        (rec(a, None, None, st(0.0, NOW - 200_000)), NOW - 200_000),
                        (
                            rec(a, st(100.0, NOW - 100_000), st(100.0, NOW - 100_000), None),
                            NOW - 100_000,
                        ),
                    ],
                    expect: [Some(100.0), Some(100.0), Some(0.0)],
                },
            ),
            (
                "4649-P1-2 a 5h sampled between two readings lands: (30, 50)",
                Case::Merge {
                    writes: vec![
                        (
                            rec(a, st(100.0, NOW - 300_000), st(40.0, NOW - 300_000), None),
                            NOW - 300_000,
                        ),
                        (rec(a, None, st(50.0, NOW - 100_000), None), NOW - 100_000),
                        (rec(a, st(30.0, NOW - 200_000), None, None), NOW),
                    ],
                    expect: [Some(30.0), Some(50.0), None],
                },
            ),
            (
                "4649-P1-2 a late probe does not turn an unknown 5h into the old value",
                Case::Merge {
                    writes: vec![
                        (rec(a, None, st(50.0, NOW - 100_000), None), NOW - 100_000),
                        (rec(a, None, st(40.0, NOW - 300_000), None), NOW),
                    ],
                    expect: [None, Some(50.0), None],
                },
            ),
            (
                "4649-P1-3 a 7d filed under either role is the same field",
                Case::Merge {
                    writes: vec![
                        (rec(a, None, st(20.0, NOW - 2_000), None), NOW - 2_000),
                        (rec(a, None, st(100.0, NOW - 1_000), None), NOW - 1_000),
                    ],
                    expect: [None, Some(100.0), None],
                },
            ),
            (
                "4649-P1-4 an account switch drops the old account's 5h",
                Case::Merge {
                    writes: vec![
                        (
                            rec(
                                a,
                                st(100.0, NOW - 300_000),
                                st(40.0, NOW - 300_000),
                                st(1.0, NOW - 300_000),
                            ),
                            NOW - 300_000,
                        ),
                        (rec(b, None, st(20.0, NOW - 100_000), None), NOW),
                    ],
                    expect: [None, Some(20.0), None],
                },
            ),
            (
                "4649-P1-4 the seed skips another account's reading",
                Case::Seed {
                    sources: vec![
                        rec(b, None, st(20.0, NOW - 100_000), None),
                        rec(a, st(100.0, NOW - 300_000), st(40.0, NOW - 300_000), None),
                    ],
                    account: b,
                    now: NOW,
                    expect: [None, Some(20.0), None],
                },
            ),
            (
                "4649-P2-1 a write 1 ms after sampling replaces a future-stamped value",
                Case::Merge {
                    writes: vec![
                        (rec(a, st(100.0, NOW + DAY), None, None), NOW),
                        (rec(a, st(31.0, NOW + 60_000), None, None), NOW + 60_001),
                    ],
                    expect: [Some(31.0), None, None],
                },
            ),
            (
                "4649-P2-1 a held value left by a skewed host is replaced by a normal one",
                Case::Merge {
                    writes: vec![
                        (rec(a, st(100.0, NOW + DAY), None, None), NOW + 2 * DAY),
                        (rec(a, st(31.0, NOW - 1_000), None, None), NOW),
                    ],
                    expect: [Some(31.0), None, None],
                },
            ),
            (
                "4649-P2-1 the seed ranks a future-stamped row below a normal record",
                Case::Seed {
                    sources: vec![
                        rec(a, st(31.0, NOW - 1_000), st(12.0, NOW - 1_000), None),
                        rec(None, st(100.0, NOW + DAY), st(40.0, NOW + DAY), None),
                    ],
                    account: a,
                    now: NOW,
                    expect: [Some(31.0), Some(12.0), None],
                },
            ),
            (
                "4649-P2-1 a clock rollback does not block a later reading",
                Case::Merge {
                    writes: vec![
                        (rec(a, st(100.0, NOW), st(40.0, NOW), None), NOW),
                        (
                            rec(
                                a,
                                st(30.0, NOW - 3_540_000),
                                st(12.0, NOW - 3_540_000),
                                None,
                            ),
                            NOW - 3_539_000,
                        ),
                    ],
                    expect: [Some(30.0), Some(12.0), None],
                },
            ),
            (
                "4649-P2-1 a re-sent future credits reading keeps its first clamp",
                Case::FutureResend {
                    sends: vec![(NOW + DAY, NOW + 1_000), (NOW + DAY, NOW + 3_000)],
                    held_after_first: NOW + 2_000,
                    expect_wins: vec![true, false],
                },
            ),
            (
                "4649-P2-2 a numeric string fetched_at parses",
                Case::Parse {
                    input: json!("1800000030000"),
                    expect: Some(NOW + 30_000),
                },
            ),
            (
                "4649-P2-2 epoch seconds as a number parse as seconds",
                Case::Parse {
                    input: json!(1_800_000_000),
                    expect: Some(NOW),
                },
            ),
            (
                "4649-P2-2 epoch seconds as a numeric string parse as seconds",
                Case::Parse {
                    input: json!("1800000000"),
                    expect: Some(NOW),
                },
            ),
            (
                "4649-P2-2 an ISO string parses",
                Case::Parse {
                    input: json!("2027-01-15T08:00:00.000Z"),
                    expect: Some(NOW),
                },
            ),
            (
                "4649-P2-2 an ISO string with an offset parses",
                Case::Parse {
                    input: json!("2027-01-15T16:00:00+08:00"),
                    expect: Some(NOW),
                },
            ),
            (
                "4649-P2-2 garbage, zero and negatives do not parse",
                Case::Parse {
                    input: json!("soon"),
                    expect: None,
                },
            ),
            (
                "4649-P2-2 zero does not parse",
                Case::Parse {
                    input: json!(0),
                    expect: None,
                },
            ),
        ];

        let mut failures = Vec::new();
        for (name, case) in table {
            let ok = match case {
                Case::OrderedFrames => {
                    let mut held = rec(a, st(90.0, NOW), st(100.0, NOW), None);
                    for frame in [
                        rec(a, st(20.0, NOW), st(41.0, NOW), None),
                        rec(a, st(22.0, NOW), None, None),
                    ] {
                        held = merge_fields(held, frame, NOW, SampleOrder::PassiveFrame).0;
                    }
                    let got = values(&held);
                    (got == [Some(22.0), Some(41.0), None])
                        .then_some(())
                        .ok_or(format!("{got:?}"))
                }
                Case::Merge { writes, expect } => {
                    let mut held = QuotaFields::default();
                    for (w, now) in writes {
                        held = merge_fields(held, w, now, SampleOrder::Timestamp).0;
                    }
                    let got = values(&held);
                    (got == expect)
                        .then_some(())
                        .ok_or(format!("{got:?} != {expect:?}"))
                }
                Case::Seed {
                    sources,
                    account,
                    now,
                    expect,
                } => {
                    let refs: Vec<&QuotaFields<f64>> = sources.iter().collect();
                    let got = values(&newest_fields(&refs, account, now));
                    (got == expect)
                        .then_some(())
                        .ok_or(format!("{got:?} != {expect:?}"))
                }
                Case::FutureResend {
                    sends,
                    held_after_first,
                    expect_wins,
                } => {
                    let mut memo = None;
                    let mut held: Option<u64> = None;
                    let mut got = Vec::new();
                    for (k, (raw, now)) in sends.into_iter().enumerate() {
                        let at = FutureClamp::apply(&mut memo, raw, now);
                        let wins = incoming_wins(Some(at), held, now);
                        got.push(wins);
                        if wins {
                            held = Some(at);
                        }
                        if k == 0 {
                            held = Some(held_after_first);
                        }
                    }
                    (got == expect_wins)
                        .then_some(())
                        .ok_or(format!("{got:?} != {expect_wins:?}"))
                }
                Case::Parse { input, expect } => {
                    let got = parse_sample_time(&input);
                    (got == expect)
                        .then_some(())
                        .ok_or(format!("{input} -> {got:?} != {expect:?}"))
                }
                Case::Window { minutes, expect } => {
                    let got = QuotaField::window_from_minutes(minutes);
                    (got == expect)
                        .then_some(())
                        .ok_or(format!("{got:?} != {expect:?}"))
                }
            };
            if let Err(e) = ok {
                failures.push(format!("{name}: {e}"));
            }
        }
        assert!(
            failures.is_empty(),
            "rule table failures:\n{}",
            failures.join("\n")
        );
    }
}
