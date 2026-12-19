#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mac_screen_cast::server::{self, MAX_HTTP_BODY_BYTES};
use mac_screen_cast::state::{SharedState, StreamInfo};
use mac_screen_cast::tls;

fn test_state() -> Arc<SharedState> {
    Arc::new(
        SharedState::new(StreamInfo {
            fps: 30,
            out_w: 640,
            out_h: 480,
            port: 0,
            ws_port: 0,
            window_name: "test".into(),
        })
        .unwrap(),
    )
}

fn fixtures_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn tls_config() -> tls::TlsConfig {
    let dir = fixtures_dir();
    tls::load_server_config(&dir.join("test-cert.pem"), &dir.join("test-key.pem")).unwrap()
}

fn send_http(port: u16, request: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut buf = String::new();
    stream.read_to_string(&mut buf).unwrap();
    buf
}

fn send_https(port: u16, request: &str) -> String {
    let cfg = tls::insecure_client_config().unwrap();
    let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(cfg, name).unwrap();
    let mut stream = rustls::StreamOwned::new(conn, tcp);
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e)
                if e.kind() == std::io::ErrorKind::UnexpectedEof
                    || e.kind() == std::io::ErrorKind::ConnectionAborted =>
            {
                break
            }
            Err(e) => panic!("TLS read failed: {e}"),
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

const GET_READY: &str = "GET /ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";

#[test]
fn plain_http_serves_routes_with_consistent_headers() {
    let state = test_state();
    let srv = server::spawn_http_server(state.clone(), None).unwrap();
    let port = srv.port();

    let body = send_http(port, GET_READY);
    assert!(body.starts_with("HTTP/1.1 503"), "{body}");
    assert!(body.contains("Cache-Control: no-store"), "{body}");

    state.mark_ready();
    let body = send_http(port, GET_READY);
    assert!(body.starts_with("HTTP/1.1 200"), "{body}");
    assert!(body.ends_with("\r\n\r\nok"), "{body}");

    let body = send_http(
        port,
        "GET /signal HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert!(body.starts_with("HTTP/1.1 405"), "{body}");

    srv.stop();
}

#[test]
fn plain_http_rejects_oversized_body_with_413() {
    let state = test_state();
    let srv = server::spawn_http_server(state.clone(), None).unwrap();
    let port = srv.port();

    let body = "x".repeat(MAX_HTTP_BODY_BYTES + 1);
    let request = format!(
        "POST /signal HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let response = send_http(port, &request);
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");

    srv.stop();
}

#[test]
fn https_serves_same_routes_with_tls() {
    let state = test_state();
    let srv = server::spawn_http_server(state.clone(), Some(tls_config())).unwrap();
    let port = srv.port();

    let body = send_https(port, GET_READY);
    assert!(body.starts_with("HTTP/1.1 503"), "{body}");
    assert!(body.contains("Cache-Control: no-store"), "{body}");

    state.mark_ready();
    let body = send_https(port, GET_READY);
    assert!(body.starts_with("HTTP/1.1 200"), "{body}");
    assert!(body.ends_with("\r\n\r\nok"), "{body}");

    let body = send_https(
        port,
        "GET /signal HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert!(body.starts_with("HTTP/1.1 405"), "{body}");

    let body = send_https(
        port,
        "POST /unknown HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
    );
    assert!(body.starts_with("HTTP/1.1 404"), "{body}");

    srv.stop();
}

#[test]
fn tls_load_reports_typed_errors_for_missing_files() {
    let missing = fixtures_dir().join("does-not-exist.pem");
    let dir = fixtures_dir();
    let err = tls::load_server_config(&missing, &dir.join("test-key.pem")).unwrap_err();
    assert!(matches!(err, tls::TlsError::ReadCert { .. }));
    let err = tls::load_server_config(&dir.join("test-cert.pem"), &missing).unwrap_err();
    assert!(matches!(err, tls::TlsError::ReadKey { .. }));
}
