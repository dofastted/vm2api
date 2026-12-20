//! The one merge rule for Codex quota readings (#4649 review, round 4).
//!
//! Every writer of a Codex quota reading (vm.json on a probe or panel refresh, the
//! `codex_slot_runtime` row, the data plane's passive write-behind and its batch coalescing, the
//! restart / promotion seed, the scheduler node and the control-plane telemetry) decides "which
//! value is newer" here and nowhere else:
//!
//! - **Key = (account key, window, field).** A window is identified by its length
//!   (`window_minutes`: 300 = 5h, 10080 = 7d), never by the `primary` / `secondary` role it was
//!   filed under. Credits are a field of their own.
//! - **Each value carries its own sample time**. Newer wins. At the same millisecond a probe or
//!   control-plane replay keeps the held field, while ordered passive frames win in arrival order.
//!   Only the runtime row includes those frames, so its committed field wins a tie with disk.
//! - **Missing means no information**, not zero: a field the incoming reading does not carry
//!   keeps the held value.
//! - **An account change resets**: the held fields of another account are dropped, a field the
//!   new account did not report is unknown.
//! - **Future times**: an incoming sample time ahead of the writer's clock is clamped to it
//!   ([`clamp_sample_time`]) and stored clamped. A held time ahead of the clock (written by a
//!   skewed host, or left behind by a clock rollback) has no usable age and ranks oldest
//!   ([`held_rank`]), so it never blocks a properly timed reading. A writer that re-reads the same
//!   future reading over and over (the control-plane tick re-reading vm.json) keeps the time it
//!   gave that reading the first time ([`FutureClamp`]), so the re-send does not win each time.
//! - Sample times parse in one place ([`parse_sample_time`]): epoch seconds or milliseconds as a
//!   number or a numeric string, or an ISO-8601 date string.

use serde_json::Value;

/// `window_minutes` of the 5h window.
pub const WINDOW_5H_MINUTES: i64 = 300;
/// `window_minutes` of the 7d window.
pub const WINDOW_7D_MINUTES: i64 = 10_080;

/// A field of a Codex quota reading.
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

    /// The standard window a length identifies; `None` for any other length (24h, …).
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

    /// `"5h"` / `"7d"` / `"credits"`.
    pub fn id(self) -> &'static str {
        match self {
            Self::Window5h | Self::Reset5h => "5h",
            Self::Window7d | Self::Reset7d => "7d",
            Self::Credits => "credits",
        }
    }
}

/// The account part of a node's `account_session_key` the merge keys on: `None` for an empty key
/// or the per-slot fallback `codex_vm:<id>` (the slot's account is not known yet). Learning the
/// account is not an account change.
pub fn quota_account(session_key: &str) -> Option<&str> {
    let k = session_key.trim();
    (!k.is_empty() && !k.starts_with("codex_vm:")).then_some(k)
}

/// A passive marker owns its windows. Only pre-marker rows (013) need
/// the hashed dedicated column, never a replacement for a different marker.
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

/// Below this a positive epoch number is seconds, at or above it milliseconds (1e12 ms is
/// 2001-09-09; 1e12 s is the year 33658).
const SECONDS_BELOW: f64 = 1e12;

fn epoch_number_ms(n: f64) -> Option<u64> {
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    let ms = if n < SECONDS_BELOW { n * 1000.0 } else { n };
    (ms < 8.64e15).then_some(ms as u64)
}

/// A persisted or wire sample time in epoch milliseconds: a JSON number or a numeric string
/// (seconds below 1e12, milliseconds otherwise), or an ISO-8601 date-time string. `None` for
/// anything else, non-finite or not positive.
pub fn parse_sample_time(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => epoch_number_ms(n.as_f64()?),
        Value::String(s) => parse_sample_time_str(s),
        _ => None,
    }
}

/// [`parse_sample_time`] of a string.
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

/// `YYYY-MM-DD[(T| )HH:MM[:SS[.fff…]]][Z|±HH[:]MM]`; no zone = UTC.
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

/// An incoming sample time as the writer stores and compares it: never ahead of the writer's
/// clock `now_ms`.
pub fn clamp_sample_time(at: u64, now_ms: u64) -> u64 {
    at.min(now_ms)
}

/// The rank of a held (already stored) sample time: the time itself, or `0` (oldest) when it is
/// ahead of `now_ms` — a skewed writer or a clock rollback left it, and its age is unknown.
pub fn held_rank(at: u64, now_ms: u64) -> u64 {
    if at > now_ms { 0 } else { at }
}

/// Whether a value sampled at `incoming` (already clamped) replaces the value held with sample
/// time `held`. Nothing held: it does. An incoming value without a sample time ranks oldest.
pub fn incoming_wins(incoming: Option<u64>, held: Option<u64>, now_ms: u64) -> bool {
    SampleOrder::Timestamp.accepts(incoming, held, now_ms)
}

#[derive(Clone, Copy)]
pub enum SampleOrder {
    Timestamp,
    PassiveFrame,
    /// A stream's write-behind event: the fields sampled in its frame order as a
    /// [`Self::PassiveFrame`]. A field marked `carried` repeats an earlier frame of the stream
    /// (so a dropped event does not lose it); it had its turn in the arrival order then and only
    /// replaces a strictly older value.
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

    /// The order field `i` of the incoming reading is compared under.
    pub fn for_field(self, i: usize) -> Self {
        match self {
            Self::PassiveCarried { carried } if carried[i] => Self::Timestamp,
            Self::PassiveCarried { .. } => Self::PassiveFrame,
            order => order,
        }
    }
}

/// Where a node's quota field came from. A restart / promotion seed re-enters committed readings;
/// at an equal sample time this decides whether it replaces the held value (#4680 review P1-3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QuotaOrigin {
    /// An official probe or control-plane copy (what a cold start would pick on a tie is the
    /// committed reading, so a seed replaces it).
    #[default]
    Copy,
    /// A passive frame this node took itself (`gen`, the node's frame counter), not yet known to
    /// be committed.
    Local(u64),
    /// The committed runtime row at revision `rev` (or a local frame acknowledged as committed
    /// in it).
    Row(u64),
    /// vm.json while the runtime row is known to be absent.
    Disk,
    /// vm.json because the runtime rows could not be read: it is not known to be the committed
    /// reading, so it only fills a gap or replaces a strictly older value.
    DiskFallback,
}

impl QuotaOrigin {
    /// Whether a seed of this origin replaces a held value of origin `held` sampled at the same
    /// time. Never an unacknowledged local frame; a row only by a revision at least as new; the
    /// disk never a row value.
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

/// High-water mark of a skewed producer. Replaying any earlier future stamp cannot
/// move the comparison clock forward, even if another future stamp intervened.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct FutureClamp {
    raw: u64,
    clamped: u64,
    // Remember only actual skewed stamps still above the effective sample time. A normal
    // observation between two producer stamps must still advance the reading.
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

    /// A promotion can race live traffic. Restore the highest producer stamp and keep
    /// its first observation time even if another writer observed it later.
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

    /// The incoming time `at` as stored and compared at `now_ms`, remembering a clamp.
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

/// One field's value with its own sample time.
#[derive(Clone, Debug, PartialEq)]
pub struct Stamped<T> {
    pub value: T,
    pub at: Option<u64>,
}

/// A reading keyed by account: two utilizations, credits and two reset boundaries.
#[derive(Clone, Debug, PartialEq)]
pub struct QuotaFields<T> {
    /// The account key the fields belong to (`account_session_key`); `None` = not recorded.
    pub account: Option<String>,
    /// Per field, the high-water mark of a skewed producer ([`FutureClamp`]).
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

/// Which fields of the incoming reading landed.
pub type Applied = [bool; 5];

/// Merge `incoming` onto `held` at the writer's clock `now_ms`. Incoming sample times are clamped
/// ([`clamp_sample_time`]) and stored clamped; a field the incoming reading lacks keeps the held
/// value; a field held for another account is dropped first.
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
            // Like the node, a timed writer keeps the first clamp of a re-sent future stamp.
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

/// Pick, field by field, the newest of several held readings (the restart / promotion seed over
/// vm.json and the runtime row). Readings of an account other than `account` (when given) are
/// skipped. Pass disk first and the committed runtime row last, since the latter also receives
/// ordered traffic frames. A deferred seed is itself a replay against the live node.
pub fn newest_fields<T: Clone>(
    sources: &[&QuotaFields<T>],
    account: Option<&str>,
    now_ms: u64,
) -> QuotaFields<T> {
    newest_fields_sourced(sources, account, now_ms).0
}

/// [`newest_fields`], also naming per field the index in `sources` it was picked from.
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

    /// One row per review finding the rule decides. Credits are `1.0` (spendable) / `0.0`.
    enum Case {
        OrderedFrames,
        /// Successive writes onto one stored reading at clock `now`; the expected stored values.
        Merge {
            writes: Vec<(QuotaFields<f64>, u64)>,
            expect: [Option<f64>; 3],
        },
        /// The seed's field-by-field pick over several stored readings.
        Seed {
            sources: Vec<QuotaFields<f64>>,
            account: Option<&'static str>,
            now: u64,
            expect: [Option<f64>; 3],
        },
        /// A long-lived writer (the node) re-receiving the same future reading.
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

    /// #4663 review P1-1: a stream event repeats its earlier same-ms 5h reading next to a new
    /// 7d one. The repeated field fills a gap but cannot retake the tie it already lost.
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
        // Nothing held: the carried value fills the gap.
        let (out, _) = merge_fields(QuotaFields::default(), incoming.clone(), NOW + 1000, order);
        assert_eq!(values(&out), [Some(30.0), Some(42.0), None]);
        // A strictly older held value is still replaced.
        let older = rec(None, st(100.0, NOW - 1), None, None);
        let (out, _) = merge_fields(older, incoming, NOW + 1000, order);
        assert_eq!(values(&out), [Some(30.0), Some(42.0), None]);
    }

    #[test]
    fn codex_quota_merge_rule_table() {
        let a = Some("openai:acct-a");
        let b = Some("openai:acct-b");
        let table: Vec<(&str, Case)> = vec![
            // ---- #4578 review ----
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
            // ---- #4598 review ----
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
            // ---- #4635 review ----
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
            // ---- #4649 review ----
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
                        // primary: 10080 min = 20%; then secondary: 10080 min = 100%.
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
                        // Stored by another host as is (its clock ran a day ahead).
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
                    // (raw fetch time, now) per send; a newer `false` lands at NOW + 2000.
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
