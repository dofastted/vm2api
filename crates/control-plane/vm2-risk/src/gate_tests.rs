use super::*;
use crate::identity::parse_json;
use crate::index::{DeviceRow, RiskIndex};
use gateway_store::vm2_risk_repo::refusal_guards::GuardRecord;
use std::sync::Arc;

fn request() -> Value {
    let text = "compare the routing outcomes for the following example ".repeat(24);
    parse_json(&format!(r#"{{"device_id":"device-for-risk-test","messages":[{{"role":"user","content":"{text}"}}]}}"#)).unwrap()
}

fn options() -> MatchOptions {
    MatchOptions {
        device_block_enabled: true,
        use_fingerprints: true,
        similarity_enabled: true,
        similarity: 0.9,
        fingerprint: None,
    }
}

#[test]
fn empty_index_does_not_skip_a_device_ban() {
    let index = RiskIndex::new();
    let body = request();
    let view = RequestView {
        inbound: &body,
        body: None,
        headers: None,
    };
    let device = view.device_id();
    assert!(!device.is_empty());
    index.apply_device(
        &device,
        Some(DeviceRow {
            device_id: device.clone(),
            first_seen_at: iso_from_ms(0),
            last_seen_at: iso_from_ms(0),
            hit_count: 0,
            source_request_id: None,
            fingerprint: None,
            reason: None,
            subject_kind: "device".into(),
            identity_value: None,
            session_id: None,
            violations: 1,
            expires_at: Some(iso_from_ms(5_000)),
        }),
    );
    assert!(!index.has_guard_records());
    assert_eq!(
        match_stored_refusal(&index, &view, &options(), 1)
            .unwrap()
            .kind,
        "device"
    );
    assert!(match_stored_refusal(&index, &view, &options(), 5_000).is_none());
}

#[test]
fn changes_to_exact_and_similar_guards_are_visible_immediately() {
    let index = Arc::new(RiskIndex::new());
    let reads: &dyn RiskReads = &index;
    let body = request();
    let view = RequestView {
        inbound: &body,
        body: None,
        headers: None,
    };
    let mut opts = options();
    assert!(!reads.has_guard_records());
    assert!(match_stored_refusal(reads, &view, &opts, 1).is_none());
    let fp = refusal_fingerprint(&body, Some(&body));
    let record = GuardRecord {
        fingerprint: fp.clone(),
        model: "test".into(),
        first_seen_at: iso_from_ms(0),
        last_seen_at: iso_from_ms(0),
        hit_count: 0,
        source_request_id: None,
        error_message: None,
        preview: None,
        expires_at: Some(iso_from_ms(5_000)),
        chunk_signatures: None,
    };
    index.apply_guard(&fp, Some((record.clone(), None)), 1);
    assert!(reads.has_guard_records());
    assert!(!reads.has_guard_signatures());
    assert_eq!(
        match_stored_refusal(reads, &view, &opts, 1).unwrap().kind,
        "exact"
    );
    opts.fingerprint = Some("different".into());
    assert!(match_stored_refusal(reads, &view, &opts, 1).is_none());
    let sig = refusal_request_signature(&body, None).expect("long text has a signature");
    index.apply_guard(&fp, Some((record, Some(sig))), 1);
    assert!(reads.has_guard_signatures());
    assert_eq!(
        match_stored_refusal(reads, &view, &opts, 1).unwrap().kind,
        "similar"
    );
    assert!(match_stored_refusal(reads, &view, &opts, 5_000).is_none());
    index.apply_guard(&fp, None, 1);
    assert!(!reads.has_guard_records());
    assert!(!reads.has_guard_signatures());
    assert!(match_stored_refusal(reads, &view, &opts, 1).is_none());
}
