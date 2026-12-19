use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use tiny_http::{Header, Response};

use crate::state::{rw_read, rw_write, SharedState};
use crate::tls::TlsConfig;

/// A visible window.
#[derive(Debug, serde::Serialize)]
pub struct Window {
    pub id: u32,
    pub app: String,
    pub title: String,
}

/// List visible windows via Swift.
pub fn list_windows() -> Vec<Window> {
    let script = r#"
import Foundation
import CoreGraphics
let w = CGWindowListCopyWindowInfo(.optionAll, kCGNullWindowID) as! [[String:Any]]
for x in w { if let n = x[kCGWindowName as String] as? String, !n.isEmpty,
                let o = x[kCGWindowOwnerName as String] as? String,
                let l = x[kCGWindowLayer as String] as? NSNumber, l.intValue == 0 {
                  print("\(x[kCGWindowNumber as String] as! NSNumber) ||| \(o) ||| \(n)") } }
"#;
    let out = match Command::new("swift").arg("-e").arg(script).output() {
        Ok(o) => {
            if !o.status.success() {
                let stderr = String::from_utf8_lossy(&o.stderr);
                eprintln!(
                    "  Window listing failed: swift exited with error:\n{}",
                    stderr.trim()
                );
                return Vec::new();
            }
            o
        }
        Err(e) => {
            eprintln!("  Window listing failed: could not run swift -e: {}", e);
            return Vec::new();
        }
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let p: Vec<&str> = l.trim().split(" ||| ").collect();
            if p.len() >= 3 {
                Some(Window {
                    id: p[0].parse().ok()?,
                    app: p[1].into(),
                    title: p[2].into(),
                })
            } else {
                None
            }
        })
        .collect()
}

/// List windows as JSON array.
pub fn list_windows_json() -> String {
    serde_json::to_string(&list_windows()).unwrap_or_else(|_| "[]".into())
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// WebRTC/WebCodecs video page with real-time latency display.
///
/// Template uses `{{TITLE}}`, `{{FPS}}` and `{{WS_PORT}}` placeholders,
/// defined in `docs/resources/player.html`.
pub fn html(fps: u32, title: &str, ws_port: u16) -> String {
    include_str!("../docs/resources/player.html")
        .replace("{{FPS}}", &fps.to_string())
        .replace("{{WS_PORT}}", &ws_port.to_string())
        .replace("{{TITLE}}", &escape_html(title))
}

/// Get local IP address of the default route interface.
///
/// Uses `route -n get default` (parsed in Rust) to find the primary
/// interface, then queries its IP with `ipconfig getifaddr`.
/// Falls back to probing en0/en1/en2 directly, then 127.0.0.1.
pub fn get_ip() -> String {
    // Find the default route interface by parsing `route -n get default` output in Rust
    // (no shell, no grep/awk — pure Rust string parsing)
    let default_iface = Command::new("route")
        .args(["-n", "get", "default"])
        .output()
        .ok()
        .and_then(|o| {
            if !o.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&o.stdout);
            for line in stdout.lines() {
                let line = line.trim();
                if let Some(iface) = line.strip_prefix("interface:") {
                    let iface = iface.trim();
                    if !iface.is_empty() {
                        return Some(iface.to_string());
                    }
                }
            }
            None
        });

    if let Some(ref iface) = default_iface {
        if let Ok(out) = Command::new("ipconfig")
            .arg("getifaddr")
            .arg(iface)
            .output()
        {
            let ip = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !ip.is_empty() && ip.contains('.') {
                return ip;
            }
        }
    }

    // Fallback: probe common interfaces directly (no shell wrapper needed)
    for iface in &["en0", "en1", "en2"] {
        if let Ok(out) = Command::new("ipconfig")
            .arg("getifaddr")
            .arg(iface)
            .output()
        {
            let ip = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !ip.is_empty() && ip.contains('.') {
                return ip;
            }
        }
    }

    String::from("127.0.0.1")
}

// ── Content-Type helpers ──

#[derive(Clone, Copy)]
enum ContentKind {
    Html,
    Sdp,
    Json,
    Text,
}

impl ContentKind {
    fn content_type(self) -> &'static str {
        match self {
            ContentKind::Html => "text/html; charset=utf-8",
            ContentKind::Sdp => "application/sdp",
            ContentKind::Json => "application/json",
            ContentKind::Text => "text/plain",
        }
    }
}

fn content_header(kind: ContentKind) -> Header {
    Header::from_bytes("Content-Type", kind.content_type()).expect("static Content-Type header")
}

fn print_qr(url: &str) {
    let Ok(qr) = qrcode::QrCode::new(url) else {
        return;
    };
    let w = qr.width();
    let mut out = String::new();
    let mut y = 0usize;
    out.push_str("  \n");
    while y < w {
        out.push_str("  ");
        for x in 0..w {
            let top = qr[(x, y)] != qrcode::Color::Light;
            let bot = y + 1 < w && qr[(x, y + 1)] != qrcode::Color::Light;
            out.push(match (top, bot) {
                (true, true) => '\u{2588}',
                (true, false) => '\u{2580}',
                (false, true) => '\u{2584}',
                (false, false) => ' ',
            });
        }
        out.push_str("  \n");
        y += 2;
    }
    out.push_str("  \n");
    eprintln!("{}", out);
}

fn handle_signal(state: &SharedState, body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let Some(sdp) = v["sdp"].as_str() else {
        return false;
    };
    let wr = rw_read(&state.wr_handle).clone();
    let Some(wr) = wr else {
        return false;
    };
    if wr.set_answer(sdp.to_string()).is_err() {
        return false;
    }
    if let Some(cands) = v["candidates"].as_array() {
        for c in cands {
            let cs = c["candidate"].as_str().unwrap_or("");
            if !cs.is_empty() {
                let _ = wr.add_candidate(cs);
            }
        }
    }
    state.wr_connected.store(true, Ordering::Relaxed);
    eprintln!("\n  Signal exchange complete");
    true
}

// ── Request routing shared by HTTP and HTTPS listeners ──

fn handle_request(
    state: &SharedState,
    page: &[u8],
    path: &str,
    body: &str,
) -> (u16, ContentKind, Vec<u8>) {
    match path {
        "/" => (200, ContentKind::Html, page.to_vec()),
        "/offer" => {
            let was_connected = state.wr_connected.swap(false, Ordering::Relaxed);
            let missing = rw_read(&state.wr_handle).is_none();
            if was_connected || missing {
                let old = rw_write(&state.wr_handle).take();
                if let Some(old) = old {
                    old.close();
                }
                match state.install_webrtc() {
                    Ok(()) if was_connected => {
                        eprintln!("\n  WebRTC offer recreated for refresh")
                    }
                    Ok(()) => eprintln!("\n  WebRTC offer ready"),
                    Err(e) => eprintln!("\n  WebRTC init failed: {}", e),
                }
            }
            match rw_read(&state.wr_handle).as_ref() {
                Some(wr) => (200, ContentKind::Sdp, wr.offer.clone().into_bytes()),
                None => (
                    503,
                    ContentKind::Json,
                    Vec::from("{\"error\":\"not ready\"}"),
                ),
            }
        }
        "/signal" => {
            let ok = handle_signal(state, body);
            let (status, body) = if ok {
                (200, "{\"status\":\"ok\"}")
            } else {
                (500, "{\"error\":\"signal failed\"}")
            };
            (status, ContentKind::Json, body.as_bytes().to_vec())
        }
        "/latency" => {
            let ms = state.latest_latency.load(Ordering::Relaxed);
            (200, ContentKind::Text, format!("{}", ms).into_bytes())
        }
        "/ready" => {
            if state.ready.load(Ordering::Acquire) {
                (200, ContentKind::Text, Vec::from("ok"))
            } else {
                (503, ContentKind::Text, Vec::from("not ready"))
            }
        }
        _ => (
            404,
            ContentKind::Json,
            Vec::from("{\"error\":\"not found\"}"),
        ),
    }
}

// ── HTTP server thread ──

enum HttpShutdown {
    Plain(Arc<tiny_http::Server>),
    Tls(Arc<AtomicBool>),
}

/// Handle to the HTTP/HTTPS server thread.
///
/// `stop()` unblocks `recv()` for plain HTTP or signals the TLS accept loop,
/// then joins the thread.
pub struct HttpServer {
    shutdown: HttpShutdown,
    thread: thread::JoinHandle<()>,
}

impl HttpServer {
    pub fn stop(self) {
        match &self.shutdown {
            HttpShutdown::Plain(server) => server.unblock(),
            HttpShutdown::Tls(stop) => stop.store(true, Ordering::Release),
        }
        let _ = self.thread.join();
    }
}

pub fn spawn_http_server(
    state: Arc<SharedState>,
    tls: Option<TlsConfig>,
) -> Result<HttpServer, String> {
    match tls {
        Some(config) => spawn_https_server(state, config),
        None => spawn_plain_http_server(state),
    }
}

fn spawn_plain_http_server(state: Arc<SharedState>) -> Result<HttpServer, String> {
    let port = state.info.port;
    let server = tiny_http::Server::http(format!("0.0.0.0:{}", port))
        .map_err(|e| format!("Port {} in use: {}", port, e))?;
    let ip = get_ip();
    let url = format!("http://{}:{}", ip, port);
    eprintln!("\n  WebRTC stream \u{2192}  {}", url);
    print_qr(&url);

    // Static page content: render/escape once instead of on every GET /.
    let page = html(state.info.fps, &state.info.window_name, state.info.ws_port).into_bytes();

    let server = Arc::new(server);
    let server_thread = server.clone();
    let thread = thread::spawn(move || loop {
        if state.stop.load(Ordering::Relaxed) {
            break;
        }
        let mut req = match server_thread.recv() {
            Ok(req) => req,
            Err(_) => break,
        };
        let path = req.url().split('?').next().unwrap_or("/").to_string();
        let body = if path == "/signal" {
            let mut body = String::new();
            if req.as_reader().read_to_string(&mut body).is_err() {
                body.clear();
            }
            body
        } else {
            String::new()
        };
        let (status, kind, data) = handle_request(&state, &page, &path, &body);
        let resp = Response::from_data(data)
            .with_status_code(status)
            .with_header(content_header(kind));
        req.respond(resp).ok();
    });

    Ok(HttpServer {
        shutdown: HttpShutdown::Plain(server),
        thread,
    })
}

const HTTPS_IO_TIMEOUT: Duration = Duration::from_secs(5);
const HTTPS_ACCEPT_POLL: Duration = Duration::from_millis(10);
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

/// Read one simple HTTP/1.x request from a (TLS) stream.
/// Returns `(path_without_query, body)`.
fn read_http_request<S: Read>(stream: &mut S) -> Option<(String, String)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(end) = find_header_end(&buf) {
            break end;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            return None;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    };

    let head = std::str::from_utf8(&buf[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let _method = parts.next()?;
    let target = parts.next()?;
    let path = target.split('?').next().unwrap_or("/").to_string();

    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().ok()?;
            }
        }
    }
    if content_length > MAX_HTTP_BODY_BYTES {
        return None;
    }

    let mut body = Vec::with_capacity(content_length);
    body.extend_from_slice(&buf[header_end..]);
    while body.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    body.truncate(content_length);
    let body = String::from_utf8(body).ok()?;
    Some((path, body))
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        404 => "Not Found",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

fn serve_https_connection(
    stream: TcpStream,
    tls: TlsConfig,
    state: Arc<SharedState>,
    page: Arc<Vec<u8>>,
) {
    // Accepted sockets inherit O_NONBLOCK from the listener on macOS.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(HTTPS_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTPS_IO_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let Ok(conn) = rustls::ServerConnection::new(tls) else {
        return;
    };
    let mut stream = rustls::StreamOwned::new(conn, stream);
    let Some((path, body)) = read_http_request(&mut stream) else {
        return;
    };
    let (status, kind, data) = handle_request(&state, &page, &path, &body);
    let head = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        status,
        status_reason(status),
        kind.content_type(),
        data.len()
    );
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    if stream.write_all(&data).is_err() {
        return;
    }
    let _ = stream.flush();
}

fn spawn_https_server(state: Arc<SharedState>, tls: TlsConfig) -> Result<HttpServer, String> {
    let port = state.info.port;
    let listener =
        TcpListener::bind(("0.0.0.0", port)).map_err(|e| format!("Port {} in use: {}", port, e))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("HTTPS listener setup failed: {}", e))?;
    let ip = get_ip();
    let url = format!("https://{}:{}", ip, port);
    eprintln!("\n  WebRTC stream \u{2192}  {}", url);
    print_qr(&url);

    let page =
        Arc::new(html(state.info.fps, &state.info.window_name, state.info.ws_port).into_bytes());
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let thread = thread::spawn(move || {
        while !stop_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let state = state.clone();
                    let tls = tls.clone();
                    let page = page.clone();
                    thread::spawn(move || serve_https_connection(stream, tls, state, page));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(HTTPS_ACCEPT_POLL);
                }
                Err(_) => thread::sleep(HTTPS_ACCEPT_POLL),
            }
        }
    });

    Ok(HttpServer {
        shutdown: HttpShutdown::Tls(stop),
        thread,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_contains_video_tag() {
        let page = html(30, "test", 8081);
        assert!(page.contains("<video"));
        assert!(page.contains("/offer"));
        assert!(page.contains("/latency"));
        assert!(page.contains("/signal"));
    }

    #[test]
    fn html_works_without_stun() {
        let page = html(30, "test", 8081);
        assert!(page.contains("<video"));
        assert!(page.contains("/offer"));
        assert!(page.contains("/latency"));
        assert!(page.contains("/signal"));
        assert!(!page.contains("stun.l.google.com"));
    }

    #[test]
    fn html_uses_title() {
        let page = html(30, "Ghostty - 👻", 8081);
        assert!(page.contains("<title>Ghostty - 👻</title>"));
    }

    #[test]
    fn html_shows_fps() {
        let page = html(60, "test", 8081);
        assert!(page.contains("60fps"));
        assert!(!page.contains("{{FPS}}"));
    }

    #[test]
    fn html_renders_ws_port() {
        let page = html(30, "test", 9091);
        assert!(page.contains("var wsPort=9091;"));
        assert!(!page.contains("{{WS_PORT}}"));
    }

    #[test]
    fn html_escapes_title() {
        let page = html(30, "<script>alert('x') & \"y\"</script>", 8081);
        assert!(!page.contains("<script>alert"));
        assert!(page.contains("&lt;script&gt;"));
        assert!(page.contains("&amp;"));
        assert!(page.contains("&#39;"));
        assert!(page.contains("&quot;"));
    }

    #[test]
    fn html_title_is_not_used_as_fps_placeholder() {
        let page = html(30, "{{FPS}}", 8081);
        assert!(page.contains("<title>{{FPS}}</title>"));
    }

    #[test]
    fn html_title_is_not_used_as_ws_port_placeholder() {
        let page = html(30, "{{WS_PORT}}", 8081);
        assert!(page.contains("<title>{{WS_PORT}}</title>"));
    }

    #[test]
    fn http_request_parser_extracts_path_and_body() {
        let req =
            b"POST /signal?ignored=1 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}";
        let mut cursor = std::io::Cursor::new(&req[..]);
        assert_eq!(
            read_http_request(&mut cursor),
            Some(("/signal".into(), "{}".into()))
        );
    }

    #[test]
    fn get_ip_returns_string() {
        let ip = get_ip();
        assert!(!ip.is_empty());
        assert!(ip.contains('.'));
    }
}
