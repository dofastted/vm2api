//! The persisted shape of a Codex quota reading (vm.json `codex.extra` + `codex.credits`, a
//! `codex_slot_runtime` row's `extra` + `credits`) read into and written back from the one merge
//! rule, [`scheduler_proto::codex_quota`]. Every writer of those records goes through
//! [`merge_codex_reading`]; the restart / promotion seed reads them with [`codex_reading_fields`].
//!
//! Stored layout written by the merge (window by length, each with its own time):
//! - `codex_primary_*` and `codex_secondary_*` carry explicit
//!   `codex_<role>_window_minutes`; the normalized `codex_5h_*` / `codex_7d_*` copies;
//! - `codex_5h_sampled_at` / `codex_7d_sampled_at`: each window's own sample time (epoch ms);
//! - `codex_usage_updated_at`: the newest window time (what Node and the usage view read);
//! - `codex_quota_account`: the account key (`account_session_key`) the windows belong to;
//! - credits: `fetched_at` clamped to the writer's clock;
//! - every field's producer high-water mark ([`future_key`]: `codex_credits_future`,
//!   `codex_5h_future`, `codex_7d_reset_future`, …) so a replay of an earlier future stamp
//!   neither wins again nor extends the credits TTL.

use crate::codex::{CodexWindowReading, codex_window_id_from_minutes, codex_window_reading};
use crate::js::opt_num;
use scheduler_proto::codex_quota::{
    Applied, FutureClamp, QuotaField, QuotaFields, Stamped, merge_fields, newest_fields_sourced,
    parse_sample_time,
};
use serde_json::{Map, Value, json};
use vm2_core::jscompat_local::time::iso_millis;

/// The extra key holding the account key of the stored windows.
pub const ACCOUNT_KEY: &str = "codex_quota_account";
pub const CREDITS_FUTURE_KEY: &str = "codex_credits_future";

/// A weekly-only probe retires two independently ordered fields. Keep each clock until
/// that field is observed again, including across a restart with one stale replica.
pub const CLEARED_5H: [(QuotaField, &str); 2] = [
    (QuotaField::Window5h, "codex_5h_cleared_at"),
    (QuotaField::Reset5h, "codex_5h_reset_cleared_at"),
];

/// The extra key holding a field's producer high-water mark.
pub fn future_key(f: QuotaField) -> String {
    match f {
        QuotaField::Credits => CREDITS_FUTURE_KEY.to_owned(),
        QuotaField::Reset5h | QuotaField::Reset7d => format!("codex_{}_reset_future", f.id()),
        QuotaField::Window5h | QuotaField::Window7d => format!("codex_{}_future", f.id()),
    }
}
/// The runtime-row extra key naming the account a refresh error belongs to (written next to the
/// error by `codex_slot_runtime::set_refresh_error`).
pub const REFRESH_ERROR_ACCOUNT_KEY: &str = "codex_refresh_error_account";

/// Whether the runtime row's refresh error is the slot owner's. An error recorded with its
/// account shows only to that account; a legacy error without one follows the row's metadata.
pub fn refresh_error_owned(
    owner: Option<&str>,
    extra: Option<&Value>,
    metadata_matches: bool,
) -> bool {
    match extra
        .and_then(|e| e.get(REFRESH_ERROR_ACCOUNT_KEY))
        .and_then(Value::as_str)
    {
        Some(account) => owner == Some(account),
        None => metadata_matches,
    }
}

/// A stored or incoming field value: a window reading, or the credits object.
#[derive(Clone, Debug, PartialEq)]
pub enum FieldValue {
    Window(CodexWindowReading),
    Cleared5h,
    Credits(Value),
}

/// The fields of one persisted reading (`extra`, `credits`).
pub fn codex_reading_fields(
    extra: Option<&Value>,
    credits: Option<&Value>,
) -> QuotaFields<FieldValue> {
    let mut out = QuotaFields {
        future: QuotaField::ALL.map(|f| {
            extra
                .and_then(|e| e.get(future_key(f)))
                .and_then(FutureClamp::from_record)
        }),
        account: extra
            .and_then(|e| e.get(ACCOUNT_KEY))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        ..Default::default()
    };
    if let Some(extra) = extra.filter(|e| e.is_object()) {
        for (field, key) in CLEARED_5H {
            if let Some(at) = extra.get(key).and_then(parse_sample_time) {
                out.set(
                    field,
                    Some(Stamped {
                        value: FieldValue::Cleared5h,
                        at: Some(at),
                    }),
                );
            }
        }
        for (f, reset) in QuotaField::WINDOWS.into_iter().zip(QuotaField::RESETS) {
            if let Some(mut w) = codex_window_reading(extra, f.id()) {
                let at = w.sampled_ms.and_then(|ms| u64::try_from(ms).ok());
                if !w.reset_at.is_null() || w.reset_after_seconds.is_some() {
                    let reset_at = extra
                        .get(format!("codex_{}_reset_sampled_at", f.id()))
                        .and_then(parse_sample_time)
                        .or(at);
                    let mut boundary = w.clone();
                    boundary.used_percent = None;
                    boundary.sampled_ms = reset_at.map(|ms| ms as i64);
                    out.set(
                        reset,
                        Some(Stamped {
                            value: FieldValue::Window(boundary),
                            at: reset_at,
                        }),
                    );
                }
                if w.used_percent.is_none() {
                    continue;
                }
                w.reset_at = Value::Null;
                w.reset_after_seconds = None;
                out.set(
                    f,
                    Some(Stamped {
                        value: FieldValue::Window(w),
                        at,
                    }),
                );
            }
        }
    }
    if let Some(c) = credits.filter(|c| c.as_object().is_some_and(|m| !m.is_empty())) {
        let at = c.get("fetched_at").and_then(parse_sample_time);
        out.set(
            QuotaField::Credits,
            Some(Stamped {
                value: FieldValue::Credits(c.clone()),
                at,
            }),
        );
    }
    out
}

/// Whether `extra` files a window of a length other than 5h / 7d under a role.
pub fn has_custom_window(extra: &Map<String, Value>) -> bool {
    ["primary", "secondary"]
        .iter()
        .any(|role| custom_role(extra, role))
}

fn custom_role(extra: &Map<String, Value>, role: &str) -> bool {
    extra
        .get(&format!("codex_{role}_window_minutes"))
        .and_then(Value::as_f64)
        .and_then(|m| codex_window_id_from_minutes(Some(m)))
        .is_some_and(|id| id != "5h" && id != "7d")
}

/// Preserve the upstream role layout when a complete pair explicitly reports 7d first.
pub fn weekly_first(extra: &Map<String, Value>) -> bool {
    extra
        .get("codex_primary_window_minutes")
        .and_then(Value::as_i64)
        == QuotaField::Window7d.window_minutes()
        && extra
            .get("codex_secondary_window_minutes")
            .and_then(Value::as_i64)
            == QuotaField::Window5h.window_minutes()
}

/// A key of the window data the merge rewrites (role or normalized window fields, a window's own
/// sample time, the reading time, the account). Other `codex_*` keys of a patch overlay as is.
pub fn is_window_key(k: &str) -> bool {
    let window = [
        "codex_primary_",
        "codex_secondary_",
        "codex_5h_",
        "codex_7d_",
    ]
    .iter()
    .find_map(|p| k.strip_prefix(p));
    window.is_some_and(|rest| {
        matches!(
            rest,
            "used_percent"
                | "window_minutes"
                | "reset_at"
                | "reset_after_seconds"
                | "sampled_at"
                | "reset_sampled_at"
                | "future"
                | "reset_future"
        )
    }) || CLEARED_5H.iter().any(|(_, key)| k == *key)
        || k == "codex_usage_updated_at"
        || k == ACCOUNT_KEY
        || k == CREDITS_FUTURE_KEY
        || k == ROW_REVISION_KEY
}

/// The result of merging one incoming reading onto a stored one.
#[derive(Clone, Debug, PartialEq)]
pub struct MergedReading {
    pub extra: Map<String, Value>,
    pub credits: Option<Value>,
    /// Which utilization, credits and reset fields the incoming reading replaced.
    pub applied: Applied,
    /// A field's producer high-water mark moved (see [`write_future_clocks`]).
    pub future_clock_changed: bool,
}

/// Merge an incoming reading (`patch` in the role-keyed shape the probe parser and the passive
/// parser write, `credits` the incoming credits object or `None`) onto the stored `held_extra` /
/// `held_credits`, under the one rule. `account` is the slot's account key; `now_ms` the writer's
/// clock. Keys of the patch that are not window data (`codex_limited_until`, the reached type, …)
/// overlay as before.
pub fn merge_codex_reading(
    held_extra: Option<&Value>,
    held_credits: Option<&Value>,
    patch: &Map<String, Value>,
    credits: Option<&Value>,
    account: Option<&str>,
    now_ms: u64,
    order: scheduler_proto::codex_quota::SampleOrder,
) -> MergedReading {
    let held = codex_reading_fields(held_extra, held_credits);
    let patch_value = Value::Object(patch.clone());
    let mut incoming = codex_reading_fields(Some(&patch_value), credits);
    incoming.account = account.filter(|a| !a.is_empty()).map(str::to_owned);
    // A pre-marker disk reading has no owner. Assigning the slot's current ID to it
    // would also assign that account every field missing from its first probe.
    let switched = incoming.account.is_some() && held.account != incoming.account;
    let held = if switched {
        QuotaFields::default()
    } else {
        held
    };
    let previous_clock = held.future.clone();
    let (merged, applied) = merge_fields(held, incoming, now_ms, order);

    let mut extra = held_extra
        .filter(|e| !switched && e.get("snapshot").is_none())
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if switched
        && let Some(owner) = account
        && held_extra
            .and_then(|e| e.get(REFRESH_ERROR_ACCOUNT_KEY))
            .and_then(Value::as_str)
            == Some(owner)
    {
        extra.insert(REFRESH_ERROR_ACCOUNT_KEY.to_owned(), json!(owner));
    }
    for (k, v) in patch {
        if !is_window_key(k) {
            extra.insert(k.clone(), v.clone());
        }
    }
    // A third window can occupy one of the two upstream roles. Keep that role for
    // compatibility, but never overlay its sibling or the normalized standard fields.
    let reversed = weekly_first(patch)
        || (custom_role(patch, "primary")
            && patch
                .get("codex_secondary_window_minutes")
                .and_then(Value::as_i64)
                == Some(300))
        || (custom_role(patch, "secondary")
            && patch
                .get("codex_primary_window_minutes")
                .and_then(Value::as_i64)
                == Some(10080));
    write_windows(&mut extra, &merged, applied, reversed);
    for role in ["primary", "secondary"] {
        if !custom_role(patch, role) {
            continue;
        }
        let prefix = format!("codex_{role}_");
        for (k, v) in patch {
            if k.starts_with(&prefix) {
                extra.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(a) = &merged.account {
        extra.insert(ACCOUNT_KEY.into(), json!(a));
    }
    let credits = match merged.get(QuotaField::Credits) {
        Some(Stamped {
            value: FieldValue::Credits(c),
            at,
        }) => {
            let mut c = c.clone();
            // Stored clamped: a future `fetched_at` is rewritten to the time it was taken at.
            let stored = c.get("fetched_at").and_then(parse_sample_time);
            if let (Some(at), Some(m)) = (at, c.as_object_mut())
                && stored != Some(*at)
                && let Some(iso) = iso_millis(*at as f64)
            {
                m.insert("fetched_at".into(), json!(iso));
            }
            Some(c)
        }
        _ => None,
    };
    MergedReading {
        extra,
        credits,
        applied,
        future_clock_changed: merged.future != previous_clock,
    }
}

pub(crate) fn write_windows(
    extra: &mut Map<String, Value>,
    merged: &QuotaFields<FieldValue>,
    applied: Applied,
    reversed: bool,
) {
    write_future_clocks(extra, &merged.future);
    let mut newest: Option<u64> = None;
    for (field, key) in CLEARED_5H {
        if let Some(Stamped {
            value: FieldValue::Cleared5h,
            at: Some(at),
        }) = merged.get(field)
        {
            extra.insert(key.into(), json!(at));
            newest = newest.max(Some(*at));
        } else {
            extra.remove(key);
        }
    }
    let roles = if reversed {
        ["secondary", "primary"]
    } else {
        ["primary", "secondary"]
    };
    if QuotaField::WINDOWS
        .into_iter()
        .chain(QuotaField::RESETS)
        .all(|f| merged.get(f).is_none())
    {
        return;
    }
    for ((f, reset), role) in QuotaField::WINDOWS
        .into_iter()
        .zip(QuotaField::RESETS)
        .zip(roles)
    {
        let id = f.id();
        let minutes = f.window_minutes().expect("a window");
        let window = |field| match merged.get(field) {
            Some(Stamped {
                value: FieldValue::Window(w),
                at,
            }) => Some((w, *at)),
            _ => None,
        };
        let w = window(f);
        let boundary = window(reset);
        let reset_after = boundary
            .filter(|_| applied[reset as usize])
            .and_then(|(w, _)| w.reset_after_seconds);
        let fields = [
            (
                "used_percent",
                w.and_then(|(w, _)| w.used_percent)
                    .map_or(Value::Null, |p| json!(p)),
            ),
            (
                "window_minutes",
                if w.is_some() || boundary.is_some() {
                    json!(minutes)
                } else {
                    Value::Null
                },
            ),
            (
                "reset_at",
                boundary.map_or(Value::Null, |(w, _)| w.absolute_reset()),
            ),
            ("reset_after_seconds", opt_num(reset_after)),
        ];
        for (suffix, v) in fields {
            extra.insert(format!("codex_{role}_{suffix}"), v.clone());
            extra.insert(format!("codex_{id}_{suffix}"), v);
        }
        for (suffix, field) in [("sampled_at", w), ("reset_sampled_at", boundary)] {
            let key = format!("codex_{id}_{suffix}");
            if let Some(at) = field.and_then(|(_, at)| at) {
                extra.insert(key, json!(at));
                newest = newest.max(Some(at));
            } else {
                extra.remove(&key);
            }
        }
    }
    if let Some(at) = newest.and_then(|at| iso_millis(at as f64)) {
        extra.insert("codex_usage_updated_at".into(), json!(at));
    }
}

/// Store each field's producer high-water mark (a field without one keeps no key).
pub fn write_future_clocks(extra: &mut Map<String, Value>, future: &[Option<FutureClamp>; 5]) {
    for (f, clock) in QuotaField::ALL.into_iter().zip(future) {
        match clock {
            Some(clock) => extra.insert(future_key(f), json!(clock)),
            None => extra.remove(&future_key(f)),
        };
    }
}

/// Copy only the high-water marks of a merge that applied no field: the incoming reading lost,
/// but its later producer stamp still orders the next replay.
pub fn copy_future_clocks(extra: &mut Map<String, Value>, merged: &Map<String, Value>) {
    for f in QuotaField::ALL {
        let key = future_key(f);
        match merged.get(&key) {
            Some(v) => extra.insert(key, v.clone()),
            None => extra.remove(&key),
        };
    }
}

/// Legacy slots may only have a usage view. When extra exists, usage is a projection of it
/// that lost the individual window timestamps and cannot compete as an independent source.
pub fn stored_windows(codex: &Value) -> Option<&Value> {
    codex
        .get("extra")
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
        .or_else(|| codex.get("usage"))
}

/// A legacy runtime row may have recorded the account only in the dedicated PG column.
pub fn identify_runtime_extra(extra: &mut Value, account_id: Option<&str>) {
    if let Some(fields) = extra.as_object_mut()
        && !fields.contains_key(ACCOUNT_KEY)
        && let Some(key) = crate::codex::chatgpt_id_key(account_id)
    {
        fields.insert(ACCOUNT_KEY.into(), Value::String(key));
    }
}

/// Older rows can have only the raw ID, only the quota marker, or (after a switch) a stale
/// ID alongside the new marker. A marker alone can vouch for quota but cannot override an ID.
pub fn runtime_metadata_matches(
    owner: Option<&str>,
    extra: Option<&Value>,
    account_id: Option<&str>,
) -> bool {
    let marker = extra
        .and_then(|v| v.get(ACCOUNT_KEY))
        .and_then(Value::as_str);
    let id = crate::codex::chatgpt_id_key(account_id);
    let key = id.as_deref().or(marker);
    owner.is_none_or(|want| key == Some(want)) && marker.is_none_or(|m| key == Some(m))
}

/// The seed and control plane use the same sources and account identity, including rows
/// written before the per-field account marker existed.
pub fn newest_codex_reading(
    vm: &Value,
    runtime: Option<&Value>,
    now_ms: u64,
) -> QuotaFields<FieldValue> {
    newest_codex_reading_sourced(vm, runtime, now_ms).0
}

/// Which stored reading a field of [`newest_codex_reading_sourced`] came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadingSource {
    Disk,
    Row,
}

/// The extra key of the runtime row's commit revision, advanced by every locked merge
/// (`codex_slot_runtime::merge_with`). It orders two committed readings of the same sample time.
pub const ROW_REVISION_KEY: &str = "codex_row_rev";

/// The commit revision of a runtime row (`0` for a row written before revisions existed).
pub fn runtime_revision(runtime: &Value) -> u64 {
    runtime
        .get("extra")
        .and_then(|e| e.get(ROW_REVISION_KEY))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// [`newest_codex_reading`], also naming per field the source it was picked from.
pub fn newest_codex_reading_sourced(
    vm: &Value,
    runtime: Option<&Value>,
    now_ms: u64,
) -> (QuotaFields<FieldValue>, [Option<ReadingSource>; 5]) {
    let codex = vm.get("codex");
    let disk = codex_reading_fields(
        codex
            .and_then(stored_windows)
            .or_else(|| vm.get("codex_extra"))
            .or_else(|| vm.get("codex_usage")),
        codex
            .and_then(|c| c.get("credits"))
            .or_else(|| vm.get("codex_credits")),
    );
    let runtime = runtime.filter(|r| crate::codex::runtime_grant_matches(vm, r));
    let runtime_extra =
        runtime.map(|r| Value::Object(crate::codex::backfill_codex_runtime_extra(r, None)));
    let mut row = codex_reading_fields(
        runtime_extra.as_ref(),
        runtime.and_then(|r| r.get("credits")),
    );
    if let Some(runtime) = runtime {
        let column = crate::codex::chatgpt_account_key(runtime.get("chatgpt_account_id"));
        row.account = scheduler_proto::codex_quota::runtime_quota_account(
            &runtime["extra"],
            column.as_deref(),
        )
        .map(str::to_owned);
    }
    let owner = crate::codex::codex_chatgpt_account_session_key(vm);
    let account = owner
        .as_deref()
        .or(row.account.as_deref())
        .or(disk.account.as_deref());
    let sources: Vec<_> = [(&disk, ReadingSource::Disk), (&row, ReadingSource::Row)]
        .into_iter()
        .filter(|(src, _)| src.account.as_deref() == account)
        .collect();
    let readings: Vec<_> = sources.iter().map(|(src, _)| *src).collect();
    let (picked, from) = newest_fields_sourced(&readings, account, now_ms);
    (picked, from.map(|i| i.map(|i| sources[i].1)))
}
