use axum::Json;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use scheduler_proto::{ErrorBody, ErrorCode, ErrorEnvelope};
use std::sync::Arc;
use subtle::ConstantTimeEq;

pub const INTERNAL_TOKEN_HEADER: &str = "x-kin-internal-token";

/// Constant-time token comparison without early return on length mismatch.
pub fn constant_time_token_eq(expected: &str, actual: &str) -> bool {
    let a = expected.as_bytes();
    let b = std::hint::black_box(actual.as_bytes());
    let mut diff = a.len() ^ b.len();
    for (i, &expected_byte) in a.iter().enumerate() {
        let actual_byte = b.get(i).copied().unwrap_or(0);
        diff |= (expected_byte ^ actual_byte) as usize;
    }
    bool::from(std::hint::black_box(diff).ct_eq(&0))
}

pub async fn require_internal_token(
    State(expected_token): State<Arc<String>>,
    req: Request,
    next: Next,
) -> Response {
    let expected = expected_token.trim();
    let provided = req
        .headers()
        .get(INTERNAL_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim);

    match provided {
        Some(actual)
            if !expected.is_empty()
                && !actual.is_empty()
                && constant_time_token_eq(expected, actual) =>
        {
            next.run(req).await
        }
        _ => {
            let body = ErrorEnvelope {
                error: ErrorBody {
                    code: ErrorCode::Unauthorized,
                    message: "missing or invalid x-kin-internal-token".to_owned(),
                    retry_after_sec: None,
                    explain: None,
                    current_epoch: None,
                    oldest_seq: None,
                    latest_seq: None,
                },
            };
            (StatusCode::UNAUTHORIZED, Json(body)).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::middleware;
    use axum::routing::get;
    use tower::ServiceExt;

    #[test]
    fn constant_time_token_eq_handles_length_mismatch_and_prefix_overlap() {
        let secret = "0123456789abcdef0123456789abcdef";
        assert!(constant_time_token_eq(secret, secret));
        assert!(!constant_time_token_eq(secret, ""));
        assert!(!constant_time_token_eq(secret, "0123456789abcdef"));
        assert!(!constant_time_token_eq(
            secret,
            "0123456789abcdef0123456789abcdef0"
        ));
        assert!(!constant_time_token_eq(
            secret,
            "0123456789abcdef0123456789abcdee"
        ));
    }

    #[tokio::test]
    async fn require_internal_token_trims_expected_token_and_rejects_empty_expected() {
        let app = Router::new()
            .route("/ok", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn_with_state(
                Arc::new("  tok_expected_secret\n".to_owned()),
                require_internal_token,
            ));

        let ok_req = Request::builder()
            .uri("/ok")
            .header(INTERNAL_TOKEN_HEADER, "tok_expected_secret")
            .body(Body::empty())
            .unwrap();
        let ok_resp = app.clone().oneshot(ok_req).await.unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);

        let bad_req = Request::builder()
            .uri("/ok")
            .header(INTERNAL_TOKEN_HEADER, "tok_expected_secre")
            .body(Body::empty())
            .unwrap();
        let bad_resp = app.oneshot(bad_req).await.unwrap();
        assert_eq!(bad_resp.status(), StatusCode::UNAUTHORIZED);

        let empty_expected_app = Router::new()
            .route("/ok", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn_with_state(
                Arc::new("   \n".to_owned()),
                require_internal_token,
            ));
        let empty_req = Request::builder()
            .uri("/ok")
            .header(INTERNAL_TOKEN_HEADER, "tok_expected_secret")
            .body(Body::empty())
            .unwrap();
        let empty_resp = empty_expected_app.oneshot(empty_req).await.unwrap();
        assert_eq!(empty_resp.status(), StatusCode::UNAUTHORIZED);
    }
}
