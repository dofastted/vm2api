use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;

use super::fetch;

#[tokio::test]
async fn only_a_successful_bash_script_is_returned() {
    let script = "#!/usr/bin/env bash\necho ok\n";
    let app = Router::new()
        .route("/install.sh", get(move || async move { script }))
        .route("/page", get(|| async { "<html></html>" }))
        .route(
            "/gone",
            get(move || async move { (StatusCode::NOT_FOUND, script) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });

    let got = fetch(&format!("{base}/install.sh")).await.unwrap();
    assert_eq!(got, script.as_bytes());
    assert!(fetch(&format!("{base}/page")).await.is_err());
    assert!(fetch(&format!("{base}/gone")).await.is_err());
}
