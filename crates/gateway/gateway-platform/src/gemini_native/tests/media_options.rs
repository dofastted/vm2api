use super::*;
use gateway_proto::wire::InboundParser;
use gateway_proto::wire::gemini::GeminiWireParser;
use http::HeaderMap;
use serde_json::json;
use std::sync::Arc;

#[test]
fn google_builders_forward_explicit_media_options_only_when_crag_capability_is_ready() {
    let request = GeminiWireParser::default()
        .parse_normalized(
            &serde_json::to_vec(&json!({
                "model": "gemini-4-neon",
                "contents": [{"role": "user", "parts": [{
                    "inlineData": {"mimeType": "application/pdf", "data": "JVBERi0xLjcKMSAwIG9iago8PCAvVHlwZSAvQ2F0YWxvZyA+PgplbmRvYmoKJSVFT0YK"},
                    "documentMetadata": {"startPage": 2, "endPage": 3},
                    "spreadsheetMetadata": {"sheetIndex": 1},
                    "videoMetadata": {"startOffset": "1s", "contentLayers": ["PAGE_TEXT"]},
                    "audioMetadata": {"startOffset": "2s"},
                    "mediaResolution": {"level": "MEDIA_RESOLUTION_HIGH"},
                    "mediaProcessing": "STATIC"
                }]}]
            }))
            .unwrap(),
            &HeaderMap::new(),
        )
        .unwrap();
    let shared = Arc::new(request);

    let mut capable_draft = AttemptDraft::from_shared(Arc::clone(&shared));
    capable_draft
        .passthrough_mut()
        .extra_fields
        .insert("native_media_options_v1".to_owned(), json!(true));
    capable_draft
        .passthrough_mut()
        .extra_fields
        .insert("native_media_options_runtime_ready".to_owned(), json!(true));
    let crag = GeminiNativeBuilder::default()
        .fill(
            &capable_draft,
            &SlotContext::new(TargetChannel::GeminiCrag, "slot-media-options"),
        )
        .unwrap();
    let crag_part = &crag.payload.contents[0]["parts"][0];
    assert_eq!(
        crag_part["documentMetadata"],
        json!({"startPage": 2, "endPage": 3})
    );
    assert_eq!(crag_part["spreadsheetMetadata"], json!({"sheetIndex": 1}));
    assert_eq!(
        crag_part["videoMetadata"],
        json!({"startOffset": "1s", "contentLayers": ["PAGE_TEXT"]})
    );
    assert_eq!(crag_part["audioMetadata"], json!({"startOffset": "2s"}));
    assert_eq!(
        crag_part["mediaResolution"],
        json!({"level": "MEDIA_RESOLUTION_HIGH"})
    );
    assert_eq!(crag_part["mediaProcessing"], json!("STATIC"));

    let mut runtime_unready_draft = AttemptDraft::from_shared(Arc::clone(&shared));
    runtime_unready_draft
        .passthrough_mut()
        .extra_fields
        .insert("native_media_options_v1".to_owned(), json!(true));
    runtime_unready_draft.passthrough_mut().extra_fields.insert(
        "native_media_options_runtime_ready".to_owned(),
        json!(false),
    );
    let runtime_unready_crag = GeminiNativeBuilder::default()
        .fill(
            &runtime_unready_draft,
            &SlotContext::new(TargetChannel::GeminiCrag, "slot-runtime-unready"),
        )
        .unwrap();
    let runtime_unready_part = &runtime_unready_crag.payload.contents[0]["parts"][0];
    assert!(runtime_unready_part.get("documentMetadata").is_none());
    assert!(runtime_unready_part.get("spreadsheetMetadata").is_none());
    assert_eq!(
        runtime_unready_part["videoMetadata"],
        json!({"startOffset": "1s", "contentLayers": ["PAGE_TEXT"]})
    );
    assert_eq!(
        runtime_unready_part["mediaResolution"],
        json!({"level": "MEDIA_RESOLUTION_HIGH"})
    );
    assert!(runtime_unready_part.get("audioMetadata").is_none());
    assert!(runtime_unready_part.get("mediaProcessing").is_none());

    let old_crag = GeminiNativeBuilder::default()
        .fill(
            &AttemptDraft::from_shared(Arc::clone(&shared)),
            &SlotContext::new(TargetChannel::GeminiCrag, "slot-old-media-options"),
        )
        .unwrap();
    let old_part = &old_crag.payload.contents[0]["parts"][0];
    assert!(old_part.get("documentMetadata").is_none());
    assert!(old_part.get("spreadsheetMetadata").is_none());
    assert_eq!(
        old_part["videoMetadata"],
        json!({"startOffset": "1s", "contentLayers": ["PAGE_TEXT"]})
    );
    assert_eq!(
        old_part["mediaResolution"],
        json!({"level": "MEDIA_RESOLUTION_HIGH"})
    );
    assert!(old_part.get("audioMetadata").is_none());
    assert!(old_part.get("mediaProcessing").is_none());

    let direct = GeminiNativeBuilder::default()
        .fill(
            &AttemptDraft::from_shared(shared),
            &SlotContext::new(TargetChannel::GoogleAiPlan, "slot-google-media-options"),
        )
        .unwrap();
    let direct_part = &direct.payload.contents[0]["parts"][0];
    assert_eq!(
        direct_part["documentMetadata"],
        json!({"startPage": 2, "endPage": 3})
    );
    assert_eq!(direct_part["mediaProcessing"], json!("STATIC"));
}
