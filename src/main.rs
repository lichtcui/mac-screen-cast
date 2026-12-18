mod capture;
mod server;
mod state;
mod update_checker;

use std::io::Write;
use std::sync::atomic::Ordering;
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

HTTP API (at runtime):
  GET  /         HTML player page
  GET  /offer    WebRTC SDP offer
  POST /signal   WebRTC answer + ICE candidates (JSON body)
  GET  /latency  Current capture-to-send latency (ms)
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

    /// List visible windows
    #[arg(short, long)]
    list: bool,

    /// JSON output for --list
    #[arg(long)]
    json: bool,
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

                if let Some(wr) = wr_cached.as_mut() {
                    if let Err(e) = wr.send_frame(frame) {
                        let should_log = last_send_error_log
                            .is_none_or(|t| t.elapsed() >= SEND_ERROR_THROTTLE);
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

    // Ensure any cached handle is released before the runtime is dropped.
    drop(wr_cached);
}

fn main() {
    let _ = rustls::crypto::CryptoProvider::install_default(
        rustls::crypto::ring::default_provider(),
    );

    let cli = Cli::parse();

    // --list: print windows and exit
    if cli.list {
        print_windows_and_exit(cli.json);
    }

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
        h264::VtEncoder::new(out_w, out_h, cli.fps)
            .unwrap_or_else(|e| { eprintln!("Encoder init failed: {e}"); std::process::exit(1); }),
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
        window_name,
    }));

    // ── Ctrl+C handler ──
    setup_ctrlc_handler(state.clone());

    // ── Encoder thread ──
    let encoder_thread = spawn_encoder_thread(encoder, frame_tx, raw_rx, state.clone());

    // ── HTTP server ──
    let http_server = match server::spawn_http_server(state.clone()) {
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
}
