# mac-screen-cast

macOS screen capture + H.264 encoding + WebCodecs/WebSocket (preferred on localhost/HTTPS) or WebRTC fallback.

## Build & Test

- `cargo build` — debug build
- `cargo build --release` — optimized release (LTO + strip)
- `cargo test` — run unit tests (no Screen Recording permission needed)
- `cargo test -- --ignored` — run ignored tests (requires Screen Recording)
- `cargo audit` — security audit (requires `cargo install cargo-audit`)
- `cargo install --path .` — install locally
- Tests: `tests/e2e.rs` for integration, `#[cfg(test)]` modules in `src/*.rs` for unit

## CLI Parsing

Uses `clap` derive macro (`#[derive(Parser)]`). All flags and options are declared
as struct fields with `#[arg(...)]` attributes. The generated help includes
the HTTP API documentation via `after_help`.

## WebRTC

Uses [rustrtc](https://github.com/restsend/rustrtc). Key patterns:
- `PeerConnection::new(config)` — no `APIBuilder`/`MediaEngine`
- Codec capabilities via `MediaCapabilities` in `RtcConfiguration`
- Tracks: `sample_track(MediaKind::Video, 1024)` + `pc.add_track(track, RtpCodecParameters)`
- ICE: `pc.wait_for_gathering_complete().await` (with 3s timeout + warning)
- FU-A fragmentation done manually per RFC 6184 by `FrameSamples` iterator, which yields `MediaSample`s directly into `send_many` on the pipeline thread (no mpsc channel or sender task)
- Large FU-A staging buffers are pooled/reused via `Bytes::from_owner(PooledBuffer)`; small NALs slice the original `Bytes` zero-copy. rustrtc's internal `RtpPacket::new(..., payload.to_vec())` still makes one copy
- `PeerConnection` is `Clone` (inner `Arc`)
- `rustls::crypto::CryptoProvider::install_default()` required before first `PeerConnection::new()`

## WebCodecs + WebSocket

- `src/codec.rs` serves a minimal RFC 6455 WebSocket endpoint on `port + 1` (override `--ws-port`): handshake uses `sha1` + `base64`, server frames are unmasked binary, one serialized config/frame `Bytes` is shared across clients
- Protocol: config `[1][u32 w][u32 h][u32 fps][3 profile][u32 avcC len][avcC]`; frame `[2][u8 flags key=1][u64 ts_us][u32 len][AVCC data]` (all big-endian)
- Hub caches avcC from keyframe SPS/PPS and sends config before every keyframe; new clients get cached config and wait for a keyframe; lagging clients clear their bounded queue and wait for the next keyframe instead of receiving broken deltas
- Player (`docs/resources/player.html`) uses WebCodecs when `isSecureContext && VideoDecoder && WebSocket` (localhost/HTTPS), decodes to a 2D canvas, and automatically falls back to WebRTC (including on unsupported LAN HTTP contexts, timeout, or runtime failure)

## Screen Capture

Uses [screencapturekit-rs](https://github.com/doom-fish/screencapturekit-rs). Key patterns:
- **Persistent `SCStream` first, polling fallback**: creates an `SCStream` and validates the first frames (500ms probe timeout, 3 consecutive blank/invalid frames). If the stream starts cleanly and delivers a usable frame, it stays on the persistent `SCStream` path. If it fails/returns blank frames/no frames (macOS 26 native-app windows like Ghostty/Notes), it stops the stream and falls back to `SCScreenshotManager::capture_sample_buffer()` polling.
- Filter: `SCContentFilter::create().with_window(window).build()`
- Config: `SCStreamConfiguration::new()` with width/height, BGRA, no cursor, and `with_fps(fps)`
- Handler: `FnMut(CMSampleBuffer, SCStreamOutputType) + Send + 'static` wrapped in `Arc<Mutex<_>>` (needed because `SCStream` callbacks require `Send + Sync`)
- Blank probe drops invalid frames until a valid frame confirms the stream; fallback polling uses drift-compensated `spin_sleep` scheduling
- Zero-copy: `sample.image_buffer() → .io_surface()` → `CompressionSession::encode(&iosurface, ...)`
- Error logging throttled to once per 5s to prevent log floods
- Init: `unsafe { screencapturekit::ffi::sc_initialize_core_graphics() }` (required before `start_capture()`)
- Swift rpath configured in `.cargo/config.toml` AND `build.rs` (`@rpath /usr/lib/swift`) — the `build.rs` copy is the fallback when installing from crates.io (which does NOT carry project-level `.cargo/config`)

## H.264 Encoding

Uses [videotoolbox-rs](https://crates.io/crates/videotoolbox). Key patterns:
- Session: `CompressionSession::builder(width, height, Codec::H264)` with `.with_real_time()`, `.with_expected_frame_rate()`, `.with_max_keyframe_interval()`, `.with_average_bit_rate()`, `.with_allow_frame_reordering(false)`
- Bitrate heuristic: 0.07 bpp × w × h × fps, clamped to `[500 Kbps, 10 Mbps]`
- Encode: `session.encode(&iosurface, (pts_value, timescale))` — blocks until done
- Output: `EncodedFrame.data` — AVCC format (4-byte length prefix per NAL)
- SPS/PPS: `CMVideoFormatDescriptionGetH264ParameterSetAtIndex` on the format description from `EncodedFrame.cm_sample_buffer()`
- Keyframe: `encoded.info_flags & 1 != 0`
- `VtEncoder` is `unsafe impl Send + Sync` (VT session handles are thread-safe per Apple docs), with a compile-time `assert_impl_all!(VtEncoder: Send, Sync)` guard

## CLI (AI invocation)

- `mac-screen-cast --list --json` — list windows as JSON array `[{"id":..,"app":..,"title":..}]`
- `mac-screen-cast --list` — human-readable formatted list
- `mac-screen-cast -w <id> [--width px] [--fps N] [--port N] [--ws-port N]` — start stream
- `mac-screen-cast --windows <id,id,...> [--port base]` — spawn one child process per window; stream i uses HTTP `base+2i`, WebCodecs `base+1+2i` (or explicit `--ws-port` base). Children start sequentially and parent polls `/ready` before spawning the next to avoid concurrent ScreenCaptureKit startup hangs; parent isolates child process groups and forwards SIGINT on shutdown (force-kills after 3s)
- Window listing uses `swift -e` with CoreGraphics `CGWindowListCopyWindowInfo` (NOT ScreenCaptureKit)

## HTTP API (at runtime)

| Endpoint | Method | Response |
|----------|--------|----------|
| `/` | GET | HTML player page (parsed from `docs/resources/player.html`) |
| `/offer` | GET | SDP offer (text/plain) |
| `/signal` | POST | `{"status":"ok"}` (JSON) |
| `/latency` | GET | latency in ms (number, text/plain) |
| `/ready` | GET | `200 ok` after the pipeline processes its first frame, else `503 not ready` (used by multi-instance startup) |

WebCodecs WebSocket listens separately on `0.0.0.0:<ws_port>` (`port+1` by default).

## Update Checker

Runs only when actually starting a stream (after the `--list`/`--help` short-circuit,
so scripting paths don't spawn it) in a background thread. Caches the latest GitHub
release tag in `/tmp/msc-version-cache` (24h TTL). HTTP request has 10s timeout. Prints
update notice to stderr if a newer version exists.

## Module Architecture

| Module | File | Responsibility |
|--------|------|----------------|
| `main` | `src/main.rs` | CLI arg parsing (clap), capture setup, pipeline orchestration, multi-window process launcher (`--windows`) |
| `state` | `src/state.rs` | Shared runtime state (atomics incl. `ready`, WebRTC handle, CodecHub, 2-worker Tokio runtime), lazy WebRTC install (bumps version on failure too) |
| `lib` | `src/lib.rs` | Exposes `h264`/`webrtc` modules to both binary and benchmarks (single compile/test) |
| `capture` | `src/capture.rs` | Persistent `SCStream` capture with early blank/frame probe + `SCScreenshotManager` polling fallback |
| `server` | `src/server.rs` | Cached HTML player page (`docs/resources/player.html` with FPS/WS port), window listing via Swift, local IP detection, HTTP routes incl. `/ready`, `HttpServer::stop()` via `tiny_http::Server::unblock()` |
| `codec` | `src/codec.rs` | WebCodecs WebSocket server (minimal RFC 6455), AVCC/avcC config builder, per-client bounded keyframe-gated queues |
| `h264` | `src/h264.rs` | VideoToolbox CompressionSession wrapper, `Bytes`-backed AVCC frame data, range-based NAL parsing, SPS/PPS extraction |
| `webrtc` | `src/webrtc.rs` | `PeerConnection` lifecycle, direct lazy `FrameSamples` → rustrtc `send_many`, pooled FU-A RTP packetization (`packetize_nal_bytes_into`), track management |
| `update_checker` | `src/update_checker.rs` | Version check against GitHub releases (background thread, 10s timeout, 24h cache) |

## Cross-platform (in progress)

master is **macOS-only**. A `feat/cross-platform-linux` branch (pushed to `origin`, NOT yet
merged) extracts `ScreenCapture`/`HardwareEncoder` traits and adds Linux PipeWire/VAAPI +
Windows DXGI/NVENC stubs. Because of that, `Cargo.toml` already declares
`[target.'cfg(target_os = "linux")'.dependencies]` (pipewire/zbus/x11rb/etc.) but master's
`src/` has no matching code — those deps are the branch's prerequisite kept in-tree, **not**
dead code. Design docs: `docs/superpowers/specs/2026-07-10-cross-platform-screen-capture-design.md`.

## Demo Video (README)

A split-screen animated WebP (`docs/demo.webp`) shows the CLI + browser stream workflow.

### Update the demo

1. Record a new screen capture:
   - Arrange: **terminal left half** | **browser right half** (macOS window-snap)
   - QuickTime Player → File → New Screen Recording
   - Record the full flow: run `mac-screen-cast` → select window → open browser URL
2. Run the helper script:
   ```bash
   TRIM_START=0.5 TRIM_END=9 ./docs/scripts/make-demo.sh sample.mov
   ```
   The script auto-detects the best encoder path:
   - `libwebp_anim` (ffmpeg built-in)
   - `img2webp` (libwebp tools, fallback)
   - GIF (last resort)
3. Embed in README (already done via `<img src="docs/demo.webp" ...>`)
4. Commit `docs/demo.webp` and any script changes.

## Gotchas

- **Double-tap Ctrl+C force-exit**: second Ctrl+C calls `std::process::exit(1)` — useful if the first Ctrl+C doesn't shut down cleanly (e.g. WebRTC hang)
- **`rw_read`/`rw_write` helpers**: `r.read().unwrap_or_else(|e| e.into_inner())` used throughout for poisoned RwLock recovery
- **Capture mode probe**: `SCStream` is preferred for lower overhead, but macOS 26's `desktopIndependentWindow` can return nil/blank pixel buffers or no frames for native-app windows (Ghostty, Clash Verge). The capture supervisor probes the initial frames and, on failure/blank/timeout, stops the stream and falls back to `SCScreenshotManager` polling. Chrome windows stayed on the persistent `SCStream` path in manual testing.
- **WebRTC lazy init + offer refresh**: `GET /offer` creates the first `PeerConnection` on demand; a page reload (after a prior `/signal`) closes the old one via `Handle::enter()` from the HTTP server thread and creates a fresh one. This means no startup ICE-gathering delay and automatic retry if init fails. If `install_webrtc()` fails it clears `wr_handle` and bumps `wr_version`, so the pipeline drops any cached closed handle.
- **RTP packetization allocation path**: `send_frame` creates a lazy `FrameSamples` iterator and calls `SampleStreamSource::send_many` under `rt.block_on` directly from the pipeline thread (no mpsc channel or sender task). Small NALs slice the original `Bytes` zero-copy; large NALs build one contiguous FU-A buffer from `BufferPool` (max 8 reusable Vecs) with `Bytes::from_owner` and slice per packet. `sample_track` capacity is 1024 to hold full keyframes. `packetize_nal_bytes_into` / `packetize_nal_bytes` remain public wrappers/tests/bench API. rustrtc still copies payload into `RtpPacket` internally.
- **WebCodecs secure-context gating**: `VideoDecoder` requires localhost/HTTPS. On LAN HTTP the player falls back to WebRTC automatically; test WebCodecs via `http://localhost:<port>/` in Chrome and inspect status (`30fps WebCodecs | Xms`) or canvas element. For phones over USB, reverse-forward the ports: Android uses `adb reverse tcp:8080 tcp:8080` + `tcp:8081` (verified); HarmonyOS 7 uses DevEco Studio's `hdc` (`/Applications/DevEco-Studio.app/Contents/sdk/default/openharmony/toolchains/hdc rport tcp:8080 tcp:8080` + `tcp:8081`, verified working with Huawei browser). Config must precede keyframe; browser ignores repeated identical config via `configuredKey`.
- **Multi-instance startup serialization**: macOS 26 can hang `SCShareableContent::get` / `SCStream::start_capture` if multiple processes start capture concurrently. `--windows` waits for each child's `/ready` (first frame processed) before spawning the next, so startup is serialized but steady-state streaming runs in independent processes. Parent kills stragglers after 3s on Ctrl+C; children are in separate process groups.
- **HTTP shutdown**: `server::spawn_http_server` returns `HttpServer`; `HttpServer::stop()` calls `tiny_http::Server::unblock()` and joins the thread instead of waiting for a polling timeout.
