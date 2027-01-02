use super::*;

#[derive(Clone, Debug)]
pub struct UsageLogStreamEvent {
    pub request_id: String,
    pub version: u64,
    pub in_flight: bool,
    pub created_at_ms: i64,
    pub row_id: String,
    pub raw_row: Arc<Value>,
    pub api_key_owner: Option<String>,
    pub published_key_name: Option<String>,
    pub projected_json: Arc<String>,
    pub approx_bytes: usize,
}

impl UsageLogStreamEvent {
    pub fn api_key_id(&self) -> Option<String> {
        self.raw_row
            .get("api_key_id")
            .filter(|v| truthy(v))
            .map(to_js_string)
    }
}

#[derive(Clone, Debug)]
pub struct PublishedLogEvent {
    pub cursor: String,
    pub epoch: String,
    pub seq: u64,
    pub published_at_ms: i64,
    pub event: Arc<UsageLogStreamEvent>,
}

impl PublishedLogEvent {
    pub fn to_sse_frame(&self) -> SseFrame {
        SseFrame::Event {
            id: Some(self.cursor.clone()),
            event: Some("log".to_owned()),
            data: (*self.event.projected_json).clone(),
        }
    }

    pub fn to_sse_frame_with_key_names(
        &self,
        key_names: Option<&HashMap<String, String>>,
    ) -> SseFrame {
        let Some(names) = key_names else {
            return self.to_sse_frame();
        };
        let Some(kid) = self.event.api_key_id() else {
            return self.to_sse_frame();
        };
        let current_name = names.get(&kid);
        if current_name == self.event.published_key_name.as_ref() {
            return self.to_sse_frame();
        }
        if let Ok(Value::Object(mut obj)) =
            serde_json::from_str::<Value>(&self.event.projected_json)
        {
            obj.insert(
                "keyName".into(),
                current_name
                    .map(|s| Value::String(s.clone()))
                    .unwrap_or(Value::Null),
            );
            return SseFrame::Event {
                id: Some(self.cursor.clone()),
                event: Some("log".to_owned()),
                data: Value::Object(obj).to_string(),
            };
        }
        self.to_sse_frame()
    }
}

#[derive(Clone, Debug)]
pub enum BroadcastItem {
    Event(PublishedLogEvent),
    SnapshotRequired,
}

pub fn snapshot_required_409_body(_err: &SnapshotRequired) -> Value {
    json!({
        "ok": false,
        "code": "snapshot_required",
    })
}

pub fn snapshot_required_sse_frame() -> SseFrame {
    SseFrame::Event {
        id: None,
        event: Some("snapshot_required".to_owned()),
        data: r#"{"code":"snapshot_required"}"#.to_owned(),
    }
}

pub fn log_remove_sse_frame(cursor: &str, request_id: &str) -> SseFrame {
    SseFrame::Event {
        id: Some(cursor.to_owned()),
        event: Some("log_remove".to_owned()),
        data: json!({
            "requestId": request_id,
            "request_id": request_id,
        })
        .to_string(),
    }
}

pub fn usage_logs_stream_after(search: &str, last_event_id: &str) -> Option<String> {
    let q = search.strip_prefix('?').unwrap_or(search);
    let raw_after = url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| k == "after")
        .map(|(_, v)| v.into_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| last_event_id.to_owned());
    let trimmed = js_trim(&raw_after);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub struct CompiledStreamFilter {
    pub owner_user_id: Option<String>,
    built: Built,
    session_alias_max_entries: usize,
    session_alias_max_bytes: usize,
}

/// Avoids `Option` so PG lookup failures cannot fall back to publish-time ownership (fail-closed).
#[derive(Clone, Copy, Debug)]
pub enum KeyOwnerCheck<'a> {
    /// NEVER falls back to publish-time `ev.api_key_owner`.
    Authoritative(&'a HashMap<String, String>),
    PublishTime,
    FailClosed,
}

impl CompiledStreamFilter {
    pub fn compile(fl: &Map<String, Value>, default_muted: &[String]) -> Self {
        let sessions = SessionFilter::from_filters(fl);
        Self::compile_with_sessions(fl, default_muted, &sessions)
    }

    pub fn compile_with_sessions(
        fl: &Map<String, Value>,
        default_muted: &[String],
        sessions: &SessionFilter,
    ) -> Self {
        Self::compile_with_sessions_and_limits(
            fl,
            default_muted,
            sessions,
            DEFAULT_SESSION_ALIAS_MAX_ENTRIES,
            DEFAULT_SESSION_ALIAS_MAX_BYTES,
        )
    }

    pub fn compile_with_sessions_and_limits(
        fl: &Map<String, Value>,
        default_muted: &[String],
        sessions: &SessionFilter,
        session_alias_max_entries: usize,
        session_alias_max_bytes: usize,
    ) -> Self {
        let built = build_filter(fl, default_muted, false, sessions);
        let owner_user_id = built.owner_user_id().map(str::to_owned);
        Self {
            owner_user_id,
            built,
            session_alias_max_entries,
            session_alias_max_bytes,
        }
    }

    pub fn session_filter_active(&self) -> bool {
        self.built.session_filter_active()
    }

    pub fn session_alias_stats(&self) -> (usize, usize) {
        self.built.session_alias_stats()
    }

    pub fn session_alias_limits(&self) -> (usize, usize) {
        (self.session_alias_max_entries, self.session_alias_max_bytes)
    }

    pub fn is_directly_owned(&self, ev: &UsageLogStreamEvent) -> bool {
        self.built
            .is_directly_owned(ev.raw_row.as_ref(), ev.in_flight)
    }

    /// Returns `false` without mutating maps if caps would be exceeded (caller fails closed via `snapshot_required`).
    #[must_use]
    pub fn learn_session_if_owned(
        &mut self,
        ev: &UsageLogStreamEvent,
        key_owners: KeyOwnerCheck<'_>,
    ) -> bool {
        if !self.built.session_filter_active() {
            return true;
        }
        let owner = self.owner_user_id.as_deref();
        let owned = self
            .built
            .matches_owner(ev.raw_row.as_ref(), ev.in_flight, |kid| {
                let Some(want_owner) = owner else {
                    return true;
                };
                match key_owners {
                    KeyOwnerCheck::Authoritative(map) => {
                        map.get(kid).is_some_and(|u| u == want_owner)
                    }
                    KeyOwnerCheck::PublishTime => ev.api_key_owner.as_deref() == Some(want_owner),
                    KeyOwnerCheck::FailClosed => false,
                }
            });
        if !owned {
            return true;
        }
        self.built.learn_session_bounded(
            ev.raw_row.as_ref(),
            self.session_alias_max_entries,
            self.session_alias_max_bytes,
        )
    }

    pub fn matches(&self, ev: &UsageLogStreamEvent, key_owners: KeyOwnerCheck<'_>) -> bool {
        let owner = self.owner_user_id.as_deref();
        self.built
            .matches_row(ev.raw_row.as_ref(), ev.in_flight, |kid| {
                let Some(want_owner) = owner else {
                    return true;
                };
                match key_owners {
                    KeyOwnerCheck::Authoritative(map) => {
                        map.get(kid).is_some_and(|u| u == want_owner)
                    }
                    KeyOwnerCheck::PublishTime => ev.api_key_owner.as_deref() == Some(want_owner),
                    KeyOwnerCheck::FailClosed => false,
                }
            })
    }
}
