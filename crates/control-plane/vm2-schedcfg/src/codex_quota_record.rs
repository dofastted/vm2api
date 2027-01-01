use crate::codex::{CodexWindowReading, codex_window_id_from_minutes, codex_window_reading};
use crate::js::opt_num;
use scheduler_proto::codex_quota::{
    Applied, FutureClamp, QuotaField, QuotaFields, Stamped, merge_fields, newest_fields_sourced,
    parse_sample_time,
};
use serde_json::{Map, Value, json};
use vm2_core::jscompat_local::time::iso_millis;

pub const ACCOUNT_KEY: &str = "codex_quota_account";
pub const CREDITS_FUTURE_KEY: &str = "codex_credits_future";

/// Keep both 5h cleared clocks until re-observed so a stale replica cannot resurrect retired fields.
pub const CLEARED_5H: [(QuotaField, &str); 2] = [
    (QuotaField::Window5h, "codex_5h_cleared_at"),
    (QuotaField::Reset5h, "codex_5h_reset_cleared_at"),
];

pub fn future_key(f: QuotaField) -> String {
    match f {
        QuotaField::Credits => CREDITS_FUTURE_KEY.to_owned(),
        QuotaField::Reset5h | QuotaField::Reset7d => format!("codex_{}_reset_future", f.id()),
        QuotaField::Window5h | QuotaField::Window7d => format!("codex_{}_future", f.id()),
    }
}
pub const REFRESH_ERROR_ACCOUNT_KEY: &str = "codex_refresh_error_account";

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

#[derive(Clone, Debug, PartialEq)]
pub enum FieldValue {
    Window(CodexWindowReading),
    Cleared5h,
    Credits(Value),
}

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

#[derive(Clone, Debug, PartialEq)]
pub struct MergedReading {
    pub extra: Map<String, Value>,
    pub credits: Option<Value>,
    pub applied: Applied,
    pub future_clock_changed: bool,
}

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
    // Do not assign the current account ID to an unowned legacy disk reading.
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
    // Preserve a custom third window role without overlaying its sibling or normalized standard fields.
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

pub fn write_future_clocks(extra: &mut Map<String, Value>, future: &[Option<FutureClamp>; 5]) {
    for (f, clock) in QuotaField::ALL.into_iter().zip(future) {
        match clock {
            Some(clock) => extra.insert(future_key(f), json!(clock)),
            None => extra.remove(&future_key(f)),
        };
    }
}

/// Keep advancing producer high-water marks even on a losing merge to order later replays.
pub fn copy_future_clocks(extra: &mut Map<String, Value>, merged: &Map<String, Value>) {
    for f in QuotaField::ALL {
        let key = future_key(f);
        match merged.get(&key) {
            Some(v) => extra.insert(key, v.clone()),
            None => extra.remove(&key),
        };
    }
}

/// Ignore usage projection when extra exists; it lacks per-window timestamps.
pub fn stored_windows(codex: &Value) -> Option<&Value> {
    codex
        .get("extra")
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
        .or_else(|| codex.get("usage"))
}

pub fn identify_runtime_extra(extra: &mut Value, account_id: Option<&str>) {
    if let Some(fields) = extra.as_object_mut()
        && !fields.contains_key(ACCOUNT_KEY)
        && let Some(key) = crate::codex::chatgpt_id_key(account_id)
    {
        fields.insert(ACCOUNT_KEY.into(), Value::String(key));
    }
}

/// A quota marker alone can vouch for quota but cannot override an explicit account ID.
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

pub fn newest_codex_reading(
    vm: &Value,
    runtime: Option<&Value>,
    now_ms: u64,
) -> QuotaFields<FieldValue> {
    newest_codex_reading_sourced(vm, runtime, now_ms).0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadingSource {
    Disk,
    Row,
}

/// Commit revision advanced by locked merges to order committed readings with equal sample times.
pub const ROW_REVISION_KEY: &str = "codex_row_rev";

pub fn runtime_revision(runtime: &Value) -> u64 {
    runtime
        .get("extra")
        .and_then(|e| e.get(ROW_REVISION_KEY))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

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
