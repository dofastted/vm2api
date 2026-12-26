use gateway_bin::{GatewayHttpState, build_gateway_router};
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;

pub(crate) async fn rfc6455_write_masked_text(stream: &mut tokio::net::TcpStream, text: &str) {
    use tokio::io::AsyncWriteExt;
    let payload = text.as_bytes();
    let mask = [0x37u8, 0xFA, 0x21, 0x3D];
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.push(0x81); // FIN + opcode=1 (Text)
    if payload.len() < 126 {
        frame.push(0x80 | (payload.len() as u8));
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i & 3]);
    }
    stream.write_all(&frame).await.expect("write ws text frame");
}

pub(crate) async fn rfc6455_read_server_text(stream: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    loop {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await.expect("read ws hdr");
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let mut len = (hdr[1] & 0x7F) as usize;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.expect("read ws u16 len");
            len = u16::from_be_bytes(ext) as usize;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.expect("read ws u64 len");
            len = u64::from_be_bytes(ext) as usize;
        }
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask).await.expect("read ws mask");
        }
        let mut payload = vec![0u8; len];
        stream
            .read_exact(&mut payload)
            .await
            .expect("read ws payload");
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
        }
        if opcode == 0x9 {
            // Ping -> ignore in test loop
            continue;
        }
        assert_eq!(opcode, 0x1, "expected WS Text frame, got opcode {opcode}");
        return String::from_utf8(payload).expect("valid utf8 ws text");
    }
}

pub(crate) async fn open_warmed_responses_ws(
    ws_state: GatewayHttpState,
    raw_key: &str,
) -> (tokio::task::JoinHandle<()>, tokio::net::TcpStream, String) {
    use tokio::io::AsyncWriteExt;

    let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    let ws_app = build_gateway_router(ws_state);
    let gw_task = tokio::spawn(async move {
        axum::serve(gw_listener, ws_app).await.unwrap();
    });

    let mut tcp = tokio::net::TcpStream::connect(gw_addr).await.unwrap();
    let upgrade_req = format!(
        "GET /v1/responses HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {raw_key}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    tcp.write_all(upgrade_req.as_bytes()).await.unwrap();
    // TCP can split the upgrade headers across reads. The server waits for our first turn.
    let mut headers = BufReader::new(&mut tcp).lines();
    let status = headers
        .next_line()
        .await
        .unwrap()
        .expect("missing upgrade status");
    assert!(
        status.starts_with("HTTP/1.1 101 "),
        "expected WS upgrade, got: {status}"
    );
    while !headers
        .next_line()
        .await
        .unwrap()
        .expect("incomplete upgrade")
        .is_empty()
    {}

    // Turn 1: `generate: false` warmup frame -> 3 bare JSON events, zero upstream call!
    let warmup_msg = r#"{"type":"response.create","response":{"model":"gpt-5.4","generate":false,"instructions":"Warmup rule 42","input":"Initial warmup context"}}"#;
    rfc6455_write_masked_text(&mut tcp, warmup_msg).await;
    let mut warmup_resp_id = String::new();
    for expected_type in [
        "response.created",
        "response.in_progress",
        "response.completed",
    ] {
        let frame_txt = rfc6455_read_server_text(&mut tcp).await;
        assert!(
            !frame_txt.contains("data:"),
            "WS frame must be bare JSON: {frame_txt}"
        );
        let v: Value = serde_json::from_str(&frame_txt).unwrap();
        assert_eq!(v["type"], expected_type);
        if expected_type == "response.completed" {
            warmup_resp_id = v["response"]["id"].as_str().unwrap().to_owned();
        }
    }
    assert!(warmup_resp_id.starts_with("resp_warmup_"));
    (gw_task, tcp, warmup_resp_id)
}

pub(crate) async fn assert_responses_ws_close_reply(mut tcp: tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // A client-initiated Close after a complete response must receive an unmasked
    // Close reply, not just transport EOF. Payload: 1000 (normal) and "ok".
    let mask = [0x37, 0xfa, 0x21, 0x3d];
    let payload = [0x03, 0xe8, b'o', b'k'];
    let mut close = vec![0x88, 0x84];
    close.extend_from_slice(&mask);
    close.extend(payload.iter().zip(mask).map(|(byte, key)| byte ^ key));
    tcp.write_all(&close).await.unwrap();
    let mut reply = [0u8; 6];
    tokio::time::timeout(Duration::from_secs(3), tcp.read_exact(&mut reply))
        .await
        .expect("timed out waiting for close reply")
        .expect("transport ended before close reply");
    assert_eq!(reply, [0x88, 0x04, 0x03, 0xe8, b'o', b'k']);
}

#[cfg(unix)]
pub(crate) async fn rfc6455_write_masked_binary(
    stream: &mut tokio::net::TcpStream,
    payload: &[u8],
) {
    use tokio::io::AsyncWriteExt;
    let mask = [0x11u8, 0x22, 0x33, 0x44];
    let mut frame = Vec::with_capacity(6 + payload.len());
    frame.push(0x82); // FIN + Binary opcode
    assert!(payload.len() <= 125);
    frame.push(0x80 | (payload.len() as u8));
    frame.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    stream
        .write_all(&frame)
        .await
        .expect("write binary ws frame");
}

#[cfg(unix)]
pub(crate) async fn rfc6455_read_server_close_code(stream: &mut tokio::net::TcpStream) -> u16 {
    use tokio::io::AsyncReadExt;
    loop {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await.expect("read ws hdr");
        let opcode = hdr[0] & 0x0f;
        let len = (hdr[1] & 0x7f) as usize;
        let actual_len = if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.unwrap();
            u16::from_be_bytes(ext) as usize
        } else {
            len
        };
        let mut payload = vec![0u8; actual_len];
        if actual_len > 0 {
            stream.read_exact(&mut payload).await.unwrap();
        }
        if opcode == 0x8 {
            assert!(payload.len() >= 2, "close frame missing status code");
            return u16::from_be_bytes([payload[0], payload[1]]);
        }
    }
}

pub(crate) async fn open_raw_responses_ws(
    ws_state: GatewayHttpState,
    raw_key: &str,
) -> (tokio::task::JoinHandle<()>, tokio::net::TcpStream) {
    open_raw_responses_ws_with_headers(ws_state, raw_key, "").await
}

/// `extra_headers` are complete upgrade header lines, each ending in CRLF.
pub(crate) async fn open_raw_responses_ws_with_headers(
    ws_state: GatewayHttpState,
    raw_key: &str,
    extra_headers: &str,
) -> (tokio::task::JoinHandle<()>, tokio::net::TcpStream) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let gw_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = gw_listener.local_addr().unwrap();
    let ws_app = build_gateway_router(ws_state);
    let gw_task = tokio::spawn(async move {
        axum::serve(gw_listener, ws_app).await.unwrap();
    });
    let mut tcp = tokio::net::TcpStream::connect(gw_addr).await.unwrap();
    let upgrade_req = format!(
        "GET /v1/responses HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {raw_key}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{extra_headers}\r\n"
    );
    tcp.write_all(upgrade_req.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(&mut tcp);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await.unwrap();
    assert!(
        status_line.starts_with("HTTP/1.1 101"),
        "expected 101 upgrade, got {status_line}"
    );
    let mut lines = reader.lines();
    while !lines.next_line().await.unwrap().unwrap().is_empty() {}
    (gw_task, tcp)
}
