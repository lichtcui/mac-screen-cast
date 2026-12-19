mod capture;
mod codec;
mod server;
mod state;
mod tls;
mod update_checker;

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use mac_screen_cast::h264;
use screencapturekit::prelude::*;
use state::{rw_read, SharedState, StreamInfo};

// ── CLI argument parsing via clap derive ──

#[derive(Parser)]
#[command(
    name = "mac-screen-cast",
    version,
    about = "Stream macOS screen to browser over LAN",
    after_help = "\
EXAMPLES:
  mac-screen-cast -l --json              List windows as JSON
  mac-screen-cast -w 12345 --width 720   Stream at 720p
  mac-screen-cast -w 12345 --fps 60      Stream at 60 fps
  mac-screen-cast --windows 123,456      Stream multiple windows in parallel
  mac-screen-cast -w 12345 --tls-cert cert.pem --tls-key key.pem
                                         Enable HTTPS + WSS for LAN WebCodecs

HTTP API (at runtime):
  GET  /         HTML player page (WebCodecs if supported, else WebRTC)
  GET  /offer    WebRTC SDP offer
  POST /signal   WebRTC answer + ICE candidates (JSON body)
  GET  /latency  Current capture-to-send latency (ms)
  GET  /ready    Stream readiness (200 after first frame)

WebCodecs WebSocket: ws(s)://<host>:<port+1> (override with --ws-port).
TLS: --tls-cert and --tls-key enable HTTPS and wss:// on both ports.
Parallel mode spawns one process per window; stream i uses HTTP port
<port>+2i and WebCodecs port <ws-port>+2i.
"
)]
struct Cli {
    /// Window ID to capture (omit for interactive picker)
    #[arg(short = 'w', long = "window-id")]
    window_id: Option<u32>,

    /// Max output width in pixels
    #[arg(long, default_value_t = 1280)]
    width: u32,

    /// Target frame rate (1-60)
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=60))]
    fps: u32,

    /// HTTP server port
    #[arg(long, default_value_t = 8080)]
    port: u16,

    /// WebCodecs WebSocket port (default: HTTP port + 1)
    #[arg(long)]
    ws_port: Option<u16>,

    /// TLS certificate chain PEM file; enables HTTPS + wss:// (requires --tls-key)
    #[arg(long, value_name = "FILE")]
    tls_cert: Option<PathBuf>,

    /// TLS private key PEM file; requires --tls-cert
    #[arg(long, value_name = "FILE")]
    tls_key: Option<PathBuf>,

    /// Comma-separated window IDs to stream in parallel (one process per window)
    #[arg(long, value_delimiter = ',')]
    windows: Vec<u32>,

    /// List visible windows
    #[arg(short, long)]
    list: bool,

    /// JSON output for --list
    #[arg(long)]
    json: bool,
}

/// Resolve the WebCodecs WebSocket port, defaulting to HTTP port + 1.
fn resolve_ws_port(http_port: u16, explicit: Option<u16>) -> Result<u16, String> {
    match explicit {
        Some(0) => Err("--ws-port cannot be 0".into()),
        Some(ws) if ws == http_port => Err(format!(
            "--ws-port ({}) must differ from --port ({})",
            ws, http_port
        )),
        Some(ws) => Ok(ws),
        None => http_port.checked_add(1).ok_or_else(|| {
            format!(
                "No free WebCodecs port after --port {}; pass --ws-port",
                http_port
            )
        }),
    }
}

/// Assign non-overlapping (HTTP, WebCodecs) port pairs for multi-instance mode.
fn multi_instance_ports(
    base_http: u16,
    base_ws: u16,
    count: usize,
) -> Result<Vec<(u16, u16)>, String> {
    let mut used = HashSet::new();
    let mut ports = Vec::with_capacity(count);
    for i in 0..count {
        let offset = i
            .checked_mul(2)
            .and_then(|v| u16::try_from(v).ok())
            .ok_or_else(|| format!("Too many parallel instances ({})", count))?;
        let http = base_http
            .checked_add(offset)
            .filter(|p| *p != 0)
            .ok_or_else(|| format!("Port overflow for parallel instance {}", i + 1))?;
        let ws = base_ws
            .checked_add(offset)
            .filter(|p| *p != 0)
            .ok_or_else(|| format!("WebCodecs port overflow for parallel instance {}", i + 1))?;
        if http == ws || !used.insert(http) || !used.insert(ws) {
            return Err(format!(
                "Port conflict for parallel instance {}: HTTP {} / WebCodecs {}",
                i + 1,
                http,
                ws
            ));
        }
        ports.push((http, ws));
    }
    Ok(ports)
}

/// Validate that TLS certificate and key are supplied together.
fn validate_tls_options(cert: Option<&Path>, key: Option<&Path>) -> Result<bool, String> {
    match (cert, key) {
        (None, None) => Ok(false),
        (Some(_), None) => Err("--tls-cert requires --tls-key".into()),
        (None, Some(_)) => Err("--tls-key requires --tls-cert".into()),
        (Some(_), Some(_)) => Ok(true),
    }
}

fn validate_multi_windows(cli: &Cli) -> Result<(), String> {
    if cli.window_id.is_some() {
        return Err("--windows cannot be combined with --window-id".into());
    }
    if cli.windows.contains(&0) {
        return Err("--windows IDs must be positive".into());
    }
    let mut seen = HashSet::new();
    for id in &cli.windows {
        if !seen.insert(*id) {
            return Err(format!("Duplicate window ID {} in --windows", id));
        }
    }
    Ok(())
}

fn kill_children(children: &mut [Option<Child>]) {
    for slot in children.iter_mut() {
        if let Some(mut child) = slot.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn probe_ready(port: u16, tls_client: Option<&Arc<rustls::ClientConfig>>) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(tcp) = TcpStream::connect_timeout(&addr, Duration::from_millis(100)) else {
        return false;
    };
    tcp.set_read_timeout(Some(Duration::from_millis(500))).ok();
    tcp.set_write_timeout(Some(Duration::from_millis(500))).ok();
    let request = b"GET /ready HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    let mut buf = [0u8; 128];
    let n = if let Some(config) = tls_client {
        let Ok(name) = rustls::pki_types::ServerName::try_from("localhost") else {
            return false;
        };
        let Ok(conn) = rustls::ClientConnection::new(config.clone(), name) else {
            return false;
        };
        let mut stream = rustls::StreamOwned::new(conn, tcp);
        if stream.write_all(request).is_err() {
            return false;
        }
        match stream.read(&mut buf) {
            Ok(n) => n,
            Err(_) => return false,
        }
    } else {
        let mut stream = tcp;
        if stream.write_all(request).is_err() {
            return false;
        }
        match stream.read(&mut buf) {
            Ok(n) => n,
            Err(_) => return false,
        }
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
}

/// Wait until a child process has completed capture startup and processed a
/// first frame (`/ready` returns 200). Starting children one-at-a-time without
/// overlapping ScreenCaptureKit startup avoids a macOS 26
/// `SCShareableContent::get` / `SCStream::start_capture` hang.
fn wait_for_http_ready(
    port: u16,
    child: &mut Child,
    timeout: Duration,
    tls_client: Option<&Arc<rustls::ClientConfig>>,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Err(format!("exited before ready ({})", status)),
            Ok(None) => {}
            Err(e) => return Err(format!("wait failed: {}", e)),
        }
        if probe_ready(port, tls_client) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for port {} to become ready",
                port
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Spawn one independent stream process per window for linear aggregate
/// throughput scaling. Each child owns its own capture/encoder/HTTP/WebCodecs
/// pipeline, so windows do not contend on a shared runtime or frame queue.
fn run_multi(cli: &Cli) -> Result<(), String> {
    validate_multi_windows(cli)?;
    let tls_enabled = validate_tls_options(cli.tls_cert.as_deref(), cli.tls_key.as_deref())?;
    if tls_enabled {
        let cert = cli.tls_cert.as_deref().expect("validated tls cert");
        let key = cli.tls_key.as_deref().expect("validated tls key");
        tls::load_server_config(cert, key)?;
    }
    let base_ws = resolve_ws_port(cli.port, cli.ws_port)?;
    let ports = multi_instance_ports(cli.port, base_ws, cli.windows.len())?;
    let exe =
        std::env::current_exe().map_err(|e| format!("Cannot locate current executable: {}", e))?;
    let ip = server::get_ip();
    let http_scheme = if tls_enabled { "https" } else { "http" };
    let ws_scheme = if tls_enabled { "wss" } else { "ws" };
    let tls_client = tls_enabled.then(tls::insecure_client_config);

    eprintln!(
        "  Starting {} parallel stream processes:",
        cli.windows.len()
    );
    let mut children: Vec<Option<Child>> = Vec::with_capacity(cli.windows.len());
    for (i, (&wid, &(http, ws))) in cli.windows.iter().zip(ports.iter()).enumerate() {
        let mut cmd = Command::new(&exe);
        cmd.arg("--window-id")
            .arg(wid.to_string())
            .arg("--width")
            .arg(cli.width.to_string())
            .arg("--fps")
            .arg(cli.fps.to_string())
            .arg("--port")
            .arg(http.to_string())
            .arg("--ws-port")
            .arg(ws.to_string());
        if let Some(cert) = &cli.tls_cert {
            cmd.arg("--tls-cert").arg(cert);
        }
        if let Some(key) = &cli.tls_key {
            cmd.arg("--tls-key").arg(key);
        }
        // Separate process group so terminal Ctrl+C reaches only the parent,
        // which forwards one SIGINT to each child for graceful shutdown.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        match cmd.spawn() {
            Ok(child) => {
                eprintln!(
                    "  [{}] window {} \u{2192} {}://{}:{}  |  {}://{}:{}",
                    i + 1,
                    wid,
                    http_scheme,
                    ip,
                    http,
                    ws_scheme,
                    ip,
                    ws
                );
                children.push(Some(child));
                let child = children.last_mut().expect("just pushed");
                if let Some(c) = child.as_mut() {
                    if let Err(e) =
                        wait_for_http_ready(http, c, Duration::from_secs(12), tls_client.as_ref())
                    {
                        kill_children(&mut children);
                        return Err(format!("Stream for window {} did not start: {}", wid, e));
                    }
                }
            }
            Err(e) => {
                kill_children(&mut children);
                return Err(format!("Failed to start stream for window {}: {}", wid, e));
            }
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_handler = stop.clone();
    if let Err(e) = ctrlc::set_handler(move || {
        stop_handler.store(true, Ordering::Relaxed);
    }) {
        kill_children(&mut children);
        return Err(format!("Ctrl+C handler failed: {}", e));
    }

    let mut remaining = children.len();
    while remaining > 0 && !stop.load(Ordering::Relaxed) {
        for slot in children.iter_mut() {
            let done = match slot {
                Some(child) => matches!(child.try_wait(), Ok(Some(_)) | Err(_)),
                None => false,
            };
            if done {
                *slot = None;
                remaining -= 1;
            }
        }
        if remaining > 0 {
            thread::sleep(Duration::from_millis(50));
        }
    }

    if stop.load(Ordering::Relaxed) {
        eprintln!("\n  Stopping all streams...");
        for slot in children.iter_mut() {
            if let Some(child) = slot.as_ref() {
                let pid = child.id().to_string();
                let _ = Command::new("kill").args(["-INT", &pid]).status();
            }
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let mut alive = 0usize;
            for slot in children.iter_mut() {
                let done = match slot {
                    Some(child) => matches!(child.try_wait(), Ok(Some(_)) | Err(_)),
                    None => false,
                };
                if done {
                    *slot = None;
                } else if slot.is_some() {
                    alive += 1;
                }
            }
            if alive == 0 || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        kill_children(&mut children);
    }
    Ok(())
}

// ── Capture setup: dimensions + SCContentFilter ──

struct CaptureSetup {
    out_w: u32,
    out_h: u32,
    filter: SCContentFilter,
}

fn init_capture(wid: u32, max_w: u32) -> CaptureSetup {
    let content = SCShareableContent::get().unwrap_or_else(|e| {
        eprintln!("ScreenCaptureKit error: {e}");
        eprintln!(
            "Grant Screen Recording permission in \
             System Settings > Privacy & Security > Screen Recording."
        );
        std::process::exit(1);
    });
    let windows = content.windows();
    let window = windows
        .iter()
        .find(|w| w.window_id() == wid)
        .unwrap_or_else(|| {
            eprintln!("Window {wid} not found — try --list to see available windows.");
            std::process::exit(1);
        });
    let frame = window.frame();
    let nw = frame.size().width as u32;
    let nh = frame.size().height as u32;

    let (ow, oh) = if nw > max_w {
        let rnh = (nh * max_w) / nw;
        (max_w, rnh)
    } else {
        (nw, nh)
    };

    let filter = SCContentFilter::create().with_window(window).build();

    CaptureSetup {
        out_w: ow & !1,
        out_h: oh & !1,
        filter,
    }
}

// ── Interactive window picker ──

fn truncate_title(s: &str, max_chars: usize) -> String {
    if s.chars().nth(max_chars).is_some() {
        s.chars().take(max_chars).collect()
    } else {
        s.to_string()
    }
}

fn select_window_interactively() -> (u32, String) {
    let wins = server::list_windows();
    if wins.is_empty() {
        eprintln!("No windows found");
        std::process::exit(1);
    }
    let mut seen = std::collections::HashSet::new();
    let uq: Vec<&server::Window> = wins
        .iter()
        .filter(|w| seen.insert((&w.app, &w.title)))
        .collect();

    for (j, w) in uq.iter().enumerate() {
        println!(
            "  [{:2}] {} - {}",
            j + 1,
            w.app,
            truncate_title(&w.title, 55)
        );
    }
    print!("Select window (1-{}): ", uq.len());
    std::io::stdout().flush().ok();
    let mut s = String::new();
    std::io::stdin().read_line(&mut s).ok();

    if let Ok(n) = s.trim().parse::<usize>() {
        if n >= 1 && n <= uq.len() {
            return (uq[n - 1].id, uq[n - 1].app.clone());
        }
    }
    std::process::exit(0);
}

// ── Print window list and exit ──

fn print_windows_and_exit(json: bool) {
    if json {
        println!("{}", server::list_windows_json());
    } else {
        for w in server::list_windows() {
            println!("{:>5} | {} | {}", w.id, w.app, w.title);
        }
    }
    std::process::exit(0);
}

// ── Encoder thread: decoupled from capture for pipeline parallelism ──

struct RawFrame {
    sample: CMSampleBuffer,
    seq: u64,
    cap_time: Instant,
}

fn spawn_encoder_thread(
    encoder: Arc<h264::VtEncoder>,
    frame_tx: mpsc::SyncSender<(h264::H264Frame, Instant)>,
    raw_rx: mpsc::Receiver<RawFrame>,
    state: Arc<SharedState>,
) -> thread::JoinHandle<()> {
    const ENCODE_ERROR_THROTTLE: Duration = Duration::from_secs(5);
    let fps = state.info.fps;
    let encoder_timeout = Duration::from_millis((1000 / fps).max(16) as u64);
    thread::spawn(move || {
        let mut last_error_log = Instant::now();
        while !state.stop.load(Ordering::Relaxed) {
            match raw_rx.recv_timeout(encoder_timeout) {
                Ok(raw) => {
                    if let Some(pb) = raw.sample.image_buffer() {
                        if let Some(surface) = pb.io_surface() {
                            match encoder.encode(&surface, raw.seq, fps as i32) {
                                Ok(frame) => {
                                    let _ = frame_tx.send((frame, raw.cap_time));
                                }
                                Err(e) => {
                                    let now = Instant::now();
                                    if now - last_error_log >= ENCODE_ERROR_THROTTLE {
                                        eprintln!("\n  Encode error: {}", e);
                                        last_error_log = now;
                                    }
                                }
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    })
}

// ── Setup Ctrl+C handler ──

fn setup_ctrlc_handler(state: Arc<SharedState>) {
    let weak = Arc::downgrade(&state);
    ctrlc::set_handler(move || {
        let Some(state) = weak.upgrade() else {
            return;
        };
        if state.ctrlc_count.swap(true, Ordering::Relaxed) {
            eprintln!("\nForce exit");
            std::process::exit(1);
        }
        eprintln!("\nStopping (Ctrl+C again to force)...");
        state.stop.store(true, Ordering::Relaxed);
    })
    .ok();
}

// ── Main pipeline: receive encoded frames → WebRTC ──

const SEND_ERROR_THROTTLE: Duration = Duration::from_secs(5);

fn run_pipeline(
    frame_rx: mpsc::Receiver<(h264::H264Frame, Instant)>,
    state: Arc<SharedState>,
    capture_session: &mut capture::CaptureSession,
    encoder_thread: thread::JoinHandle<()>,
    http_server: server::HttpServer,
    codec_server: Option<codec::CodecServer>,
) {
    let mut send_count: u64 = 0;
    let mut last_stats = Instant::now();
    let mut last_send = Instant::now();
    let mut prev_cap: u64 = 0;
    let mut prev_send: u64 = 0;
    let mut last_send_error_log: Option<Instant> = None;

    let mut wr_cached = rw_read(&state.wr_handle).clone();
    let mut wr_ver = state.wr_version.load(Ordering::Acquire);

    while !state.stop.load(Ordering::Relaxed) {
        match frame_rx.recv_timeout(Duration::from_millis(100)) {
            Ok((frame, cap_time)) => {
                let v = state.wr_version.load(Ordering::Acquire);
                if v != wr_ver {
                    wr_cached = rw_read(&state.wr_handle).clone();
                    wr_ver = v;
                }

                send_count += 1;
                last_send = Instant::now();

                // Publish to WebCodecs/WebSocket clients independently of
                // WebRTC; the encoded Bytes are shared cheaply between paths.
                state.codec.publish(&frame);
                state.ready.store(true, Ordering::Release);

                if let Some(wr) = wr_cached.as_mut() {
                    if let Err(e) = wr.send_frame(frame) {
                        let should_log =
                            last_send_error_log.is_none_or(|t| t.elapsed() >= SEND_ERROR_THROTTLE);
                        if should_log {
                            eprintln!("\n  WebRTC send error: {}", e);
                            last_send_error_log = Some(Instant::now());
                        }
                    }
                }

                state
                    .latest_latency
                    .store(cap_time.elapsed().as_millis() as u64, Ordering::Relaxed);

                let elapsed = last_stats.elapsed();
                if elapsed >= Duration::from_secs(1) {
                    let cap_total = state.frame_count.load(Ordering::Relaxed);
                    let cap_fps = (cap_total - prev_cap) as f64 / elapsed.as_secs_f64();
                    let snd_fps = (send_count - prev_send) as f64 / elapsed.as_secs_f64();
                    let lat = state.latest_latency.load(Ordering::Relaxed);
                    eprint!(
                        "\r  cap: {:.0}fps  send: {:.0}fps  lat: {}ms  [total: {}]  ",
                        cap_fps, snd_fps, lat, send_count,
                    );
                    std::io::stderr().flush().ok();
                    prev_cap = cap_total;
                    prev_send = send_count;
                    last_stats = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if last_send.elapsed() > Duration::from_secs(3) && send_count > 0 {
                    eprintln!("\n  No frames for 3s — encoder may have failed");
                    last_send = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                eprintln!("\n  Encoder channel disconnected");
                state.stop.store(true, Ordering::Relaxed);
                break;
            }
        }
    }

    capture_session.stop();
    encoder_thread.join().ok();
    http_server.stop();
    if let Some(codec_server) = codec_server {
        codec_server.stop();
    }

    // Ensure any cached handle is released before the runtime is dropped.
    drop(wr_cached);
}

fn main() {
    let _ =
        rustls::crypto::CryptoProvider::install_default(rustls::crypto::ring::default_provider());

    let cli = Cli::parse();

    // --list: print windows and exit
    if cli.list {
        print_windows_and_exit(cli.json);
    }

    // --windows: one independent child process per window for parallel
    // throughput scaling.
    if !cli.windows.is_empty() {
        if let Err(e) = run_multi(&cli) {
            eprintln!("  {}", e);
            std::process::exit(1);
        }
        return;
    }

    let ws_port = match resolve_ws_port(cli.port, cli.ws_port) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("  {}", e);
            std::process::exit(1);
        }
    };

    let tls_config = match validate_tls_options(cli.tls_cert.as_deref(), cli.tls_key.as_deref()) {
        Ok(false) => None,
        Ok(true) => {
            let cert = cli.tls_cert.as_deref().expect("validated tls cert");
            let key = cli.tls_key.as_deref().expect("validated tls key");
            match tls::load_server_config(cert, key) {
                Ok(config) => Some(config),
                Err(e) => {
                    eprintln!("  {}", e);
                    std::process::exit(1);
                }
            }
        }
        Err(e) => {
            eprintln!("  {}", e);
            std::process::exit(1);
        }
    };
    let tls_enabled = tls_config.is_some();

    // Only check for updates when actually streaming — skip the network
    // check for --list/--help (high-frequency scripting paths).
    update_checker::check();

    // Resolve window ID: CLI arg or interactive picker
    let (wid, window_name) = match cli.window_id {
        Some(id) if id > 0 => (id, String::from("mac-screen-cast")),
        _ => select_window_interactively(),
    };

    // ── Initialize CoreGraphics ──
    // SAFETY: sc_initialize_core_graphics() is an FFI function exported by
    // the screencapturekit crate. It initializes CoreGraphics internals and
    // must be called once before any SCStream usage in command-line tools.
    unsafe { screencapturekit::ffi::sc_initialize_core_graphics() }

    // ── Compute output dimensions + build capture filter ──
    let CaptureSetup {
        out_w,
        out_h,
        filter,
    } = init_capture(wid, cli.width);

    eprintln!(
        "  Capture {}x{} @ {}fps, output to :{}",
        out_w, out_h, cli.fps, cli.port
    );

    // ── Init H.264 encoder ──
    let encoder = Arc::new(
        h264::VtEncoder::new(out_w, out_h, cli.fps).unwrap_or_else(|e| {
            eprintln!("Encoder init failed: {e}");
            std::process::exit(1);
        }),
    );

    // ── Channels ──
    let (frame_tx, frame_rx) = mpsc::sync_channel::<(h264::H264Frame, Instant)>(15);
    let (raw_tx, raw_rx) = mpsc::sync_channel::<RawFrame>(4);

    // ── Shared state ──
    let state = Arc::new(SharedState::new(StreamInfo {
        fps: cli.fps,
        out_w,
        out_h,
        port: cli.port,
        ws_port,
        window_name,
    }));

    // ── Ctrl+C handler ──
    setup_ctrlc_handler(state.clone());

    // ── Encoder thread ──
    let encoder_thread = spawn_encoder_thread(encoder, frame_tx, raw_rx, state.clone());

    // ── WebCodecs WebSocket server ──
    let codec_server =
        match codec::spawn_codec_server(ws_port, state.codec.clone(), tls_config.clone()) {
            Ok(server) => {
                eprintln!(
                    "  WebCodecs stream \u{2192}  {}://{}:{}",
                    if tls_enabled { "wss" } else { "ws" },
                    server::get_ip(),
                    ws_port
                );
                Some(server)
            }
            Err(e) => {
                eprintln!("  WebCodecs disabled: {}", e);
                None
            }
        };

    // ── HTTP server ──
    let http_server = match server::spawn_http_server(state.clone(), tls_config) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("  {}", e);
            std::process::exit(1);
        }
    };

    // ── Start ScreenCaptureKit capture ──
    let raw_tx_cb = raw_tx.clone();
    let state_cb = state.clone();

    let mut capture_session = capture::CaptureSession::new(
        filter,
        out_w,
        out_h,
        cli.fps,
        move |sample: CMSampleBuffer, _type: SCStreamOutputType| {
            let seq = state_cb.frame_count.fetch_add(1, Ordering::Relaxed);
            if raw_tx_cb
                .send(RawFrame {
                    sample,
                    seq,
                    cap_time: Instant::now(),
                })
                .is_err()
            {
                eprintln!("\n  Encoder thread disconnected — stopping capture");
                state_cb.stop.store(true, Ordering::Relaxed);
            }
        },
    );
    drop(raw_tx);

    // ── Main pipeline ──
    run_pipeline(
        frame_rx,
        state,
        &mut capture_session,
        encoder_thread,
        http_server,
        codec_server,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_title_keeps_short_text() {
        assert_eq!(truncate_title("hello", 10), "hello");
    }

    #[test]
    fn truncate_title_ascii() {
        assert_eq!(truncate_title("hello world", 5), "hello");
    }

    #[test]
    fn truncate_title_unicode_is_boundary_safe() {
        assert_eq!(truncate_title("你好世界", 2), "你好");
        assert_eq!(truncate_title("abc你好", 4), "abc你");
    }

    #[test]
    fn resolve_ws_port_defaults_and_validates() {
        assert_eq!(resolve_ws_port(8080, None), Ok(8081));
        assert_eq!(resolve_ws_port(8080, Some(9000)), Ok(9000));
        assert!(resolve_ws_port(65535, None).is_err());
        assert!(resolve_ws_port(8080, Some(8080)).is_err());
        assert!(resolve_ws_port(8080, Some(0)).is_err());
    }

    #[test]
    fn multi_instance_ports_assign_spaced_pairs() {
        assert_eq!(
            multi_instance_ports(8080, 8081, 2).unwrap(),
            vec![(8080, 8081), (8082, 8083)]
        );
        assert!(multi_instance_ports(8080, 8081, 3)
            .unwrap()
            .contains(&(8084, 8085)));
        assert!(multi_instance_ports(65534, 65535, 2).is_err());
        assert!(multi_instance_ports(8080, 8082, 2).is_err());
    }

    #[test]
    fn multi_windows_cli_parses_comma_separated_ids() {
        let cli = <Cli as clap::Parser>::try_parse_from([
            "mac-screen-cast",
            "--windows",
            "10,20,30",
            "--port",
            "9000",
        ])
        .unwrap();
        assert_eq!(cli.windows, vec![10, 20, 30]);
        assert_eq!(cli.port, 9000);
        assert!(validate_multi_windows(&cli).is_ok());
    }

    #[test]
    fn tls_options_must_be_supplied_as_pair() {
        let cert = Path::new("cert.pem");
        let key = Path::new("key.pem");
        assert_eq!(validate_tls_options(None, None), Ok(false));
        assert_eq!(validate_tls_options(Some(cert), Some(key)), Ok(true));
        assert!(validate_tls_options(Some(cert), None).is_err());
        assert!(validate_tls_options(None, Some(key)).is_err());
    }

    #[test]
    fn multi_windows_rejects_conflicting_options() {
        let cli = <Cli as clap::Parser>::try_parse_from([
            "mac-screen-cast",
            "-w",
            "1",
            "--windows",
            "2,3",
        ])
        .unwrap();
        assert!(validate_multi_windows(&cli).is_err());

        let dup =
            <Cli as clap::Parser>::try_parse_from(["mac-screen-cast", "--windows", "2,2"]).unwrap();
        assert!(validate_multi_windows(&dup).is_err());
    }
}
