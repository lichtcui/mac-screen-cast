use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;

use tiny_http::{Header, Response};

use crate::state::{rw_read, rw_write, SharedState};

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
                eprintln!("  Window listing failed: swift exited with error:\n{}", stderr.trim());
                return Vec::new();
            }
            o
        }
        Err(e) => {
            eprintln!("  Window listing failed: could not run swift -e: {}", e);
            return Vec::new();
        }
    };
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| {
        let p: Vec<&str> = l.trim().split(" ||| ").collect();
        if p.len() >= 3 { Some(Window { id: p[0].parse().ok()?, app: p[1].into(), title: p[2].into() }) } else { None }
    }).collect()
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
        if let Ok(out) = Command::new("ipconfig").arg("getifaddr").arg(iface).output() {
            let ip = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !ip.is_empty() && ip.contains('.') {
                return ip;
            }
        }
    }

    String::from("127.0.0.1")
}

// ── Content-Type header helpers (hardcoded strings, parse cannot fail) ──

fn header_html() -> Header {
    "Content-Type: text/html; charset=utf-8"
        .parse()
        .expect("valid Content-Type: text/html")
}

fn header_sdp() -> Header {
    "Content-Type: application/sdp"
        .parse()
        .expect("valid Content-Type: application/sdp")
}

fn header_json() -> Header {
    "Content-Type: application/json"
        .parse()
        .expect("valid Content-Type: application/json")
}

fn header_text() -> Header {
    "Content-Type: text/plain"
        .parse()
        .expect("valid Content-Type: text/plain")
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

// ── HTTP server thread ──

/// Handle to the HTTP server thread.
///
/// `stop()` unblocks `recv()` via tiny_http's `unblock()` and joins the thread,
/// so shutdown does not wait for a polling timeout.
pub struct HttpServer {
    server: Arc<tiny_http::Server>,
    thread: thread::JoinHandle<()>,
}

impl HttpServer {
    pub fn stop(self) {
        self.server.unblock();
        let _ = self.thread.join();
    }
}

pub fn spawn_http_server(state: Arc<SharedState>) -> Result<HttpServer, String> {
    let port = state.info.port;
    let server = tiny_http::Server::http(format!("0.0.0.0:{}", port))
        .map_err(|e| format!("Port {} in use: {}", port, e))?;
    let ip = get_ip();
    let url = format!("http://{}:{}", ip, port);
    eprintln!("\n  WebRTC stream \u{2192}  {}", url);
    print_qr(&url);

    // Static page content: render/escape once instead of on every GET /.
    let page = html(state.info.fps, &state.info.window_name, state.info.ws_port).into_bytes();
    let html_header = header_html();
    let sdp_header = header_sdp();
    let json_header = header_json();
    let text_header = header_text();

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
        let path = req.url().split('?').next().unwrap_or("/");

        let resp = match path {
            "/" => Response::from_data(page.clone()).with_header(html_header.clone()),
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
                    Some(wr) => {
                        Response::from_data(wr.offer.clone().into_bytes()).with_header(sdp_header.clone())
                    }
                    None => Response::from_data(Vec::from("{\"error\":\"not ready\"}"))
                        .with_status_code(503)
                        .with_header(json_header.clone()),
                }
            }
            "/signal" => {
                let mut body = String::new();
                let ok = req.as_reader().read_to_string(&mut body).is_ok()
                    && handle_signal(&state, &body);
                let (status, body) = if ok {
                    (200, "{\"status\":\"ok\"}")
                } else {
                    (500, "{\"error\":\"signal failed\"}")
                };
                Response::from_data(body.as_bytes().to_vec())
                    .with_status_code(status)
                    .with_header(json_header.clone())
            }
            "/latency" => {
                let ms = state.latest_latency.load(Ordering::Relaxed);
                Response::from_data(format!("{}", ms).into_bytes())
                    .with_header(text_header.clone())
            }
            "/ready" => {
                if state.ready.load(Ordering::Acquire) {
                    Response::from_data(Vec::from("ok")).with_header(text_header.clone())
                } else {
                    Response::from_data(Vec::from("not ready"))
                        .with_status_code(503)
                        .with_header(text_header.clone())
                }
            }
            _ => Response::from_data(Vec::from("{\"error\":\"not found\"}"))
                .with_status_code(404)
                .with_header(json_header.clone()),
        };
        req.respond(resp).ok();
    });

    Ok(HttpServer { server, thread })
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
    fn get_ip_returns_string() {
        let ip = get_ip();
        assert!(!ip.is_empty());
        assert!(ip.contains('.'));
    }
}
