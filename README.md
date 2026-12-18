# mac-screen-cast

[![Crates.io](https://img.shields.io/crates/v/mac-screen-cast)](https://crates.io/crates/mac-screen-cast)
[![Downloads](https://img.shields.io/crates/d/mac-screen-cast)](https://crates.io/crates/mac-screen-cast)
[![License](https://img.shields.io/crates/l/mac-screen-cast)](LICENSE)

Stream macOS screen to browser over LAN. Persistent ScreenCaptureKit `SCStream` capture with automatic `SCScreenshotManager` fallback, VideoToolbox hardware H.264 encoding, low-allocation pooled FU-A packetization, WebCodecs + WebSocket delivery with automatic WebRTC fallback, and multi-window parallel streaming.

## Demo

<img src="docs/demo.webp" alt="mac-screen-cast demo: CLI → browser streaming" width="100%">

## Requirements

- **macOS 14+ (Sonoma)** — ScreenCaptureKit + `SCScreenshotManager` availability
- **Screen Recording permission** — required by macOS for screen capture

## Installation

### From source (cargo)

```bash
cargo install mac-screen-cast
```

### Pre-built binary (macOS)

Download the latest binary for your architecture from [GitHub Releases](https://github.com/lichtcui/mac-screen-cast/releases):

```bash
# Download (auto-detect architecture)
ARCH=$(uname -m | sed 's/arm64/aarch64/')
curl -LO "https://github.com/lichtcui/mac-screen-cast/releases/latest/download/mac-screen-cast-${ARCH}-apple-darwin"

# Remove quarantine attribute (Gatekeeper bypass)
xattr -d com.apple.quarantine mac-screen-cast-*

# Ad-hoc sign (bypass "Apple could not verify" warning)
codesign --force -s - mac-screen-cast-*

# Make executable
chmod +x mac-screen-cast-*
./mac-screen-cast-*
```

> **Why these steps?** Files downloaded via a browser get a `com.apple.quarantine` flag, triggering Gatekeeper to block unsigned binaries — `xattr -d` removes that flag. On newer macOS versions, even without quarantine, macOS may still refuse to run unsigned binaries with "Apple could not verify" — `codesign --force -s -` creates an ad-hoc signature to satisfy the check. These steps are standard practice for unsigned open-source macOS tools.

## Usage

### Screen Recording permission

The first run will automatically prompt for permission. If denied, reset and re-trigger:

```bash
tccutil reset ScreenCapture
mac-screen-cast -l
```

Alternatively, grant manually in **System Settings > Privacy & Security > Screen Recording**.

### Basic usage

Just run it — a terminal picker will show all visible windows. Type a number and press Enter to start streaming:

```bash
mac-screen-cast
```

Press **Ctrl+C** to stop streaming. A second Ctrl+C forces an immediate exit if the first doesn't respond.

After selecting a window, open the printed URL (e.g. `http://192.168.1.100:8080`) in any browser on the same network. On `localhost` (or another secure context) the player uses WebCodecs decoding over a WebSocket to a canvas; on plain LAN HTTP / browsers without WebCodecs it automatically falls back to WebRTC (`<video>`). Reloading the page recreates the WebRTC session if used, so refreshing or retrying works without restarting the broadcaster.

> No TURN server is configured, so WebRTC streams only work within the local network. The HTTP/WebSocket servers have no authentication — use them only on trusted LANs. WebCodecs requires a secure context, so it is used on `localhost`/HTTPS; plain LAN HTTP uses WebRTC.

#### Testing WebCodecs on a phone via USB

A phone opening the LAN IP over plain HTTP is not a secure context, so it falls back to WebRTC. To test the WebCodecs path without HTTPS, reverse-forward the two ports so the phone can open `http://localhost:8080/` (localhost is a secure context). Keep the USB cable connected while testing. Both Android and HarmonyOS (Huawei browser) have been verified with this flow; the status bar shows `WebCodecs` when active.

Android (`adb`, verified):

```bash
adb reverse tcp:8080 tcp:8080
adb reverse tcp:8081 tcp:8081
```

HarmonyOS (use the `hdc` bundled with DevEco Studio; HarmonyOS 7 does not use `adb`):

```bash
HDC=/Applications/DevEco-Studio.app/Contents/sdk/default/openharmony/toolchains/hdc
"$HDC" rport tcp:8080 tcp:8080
"$HDC" rport tcp:8081 tcp:8081
```

Then open `http://localhost:8080/` on the phone. Adjust the ports if `--port`/`--ws-port` differ. The status bar should show `WebCodecs`.

### Options

| Flag | Description | Default |
|------|-------------|---------|
| `-w`, `--window-id` | Window ID to capture (skips picker) | (interactive) |
| `-l`, `--list` | List visible windows (also triggers Screen Recording permission prompt) | |
| `--width` | Max output width in pixels | `1280` |
| `--fps` | Target frame rate (1-60) | `30` |
| `--port` | HTTP server port | `8080` |
| `--ws-port` | WebCodecs WebSocket port | `--port` + 1 |
| `--windows` | Comma-separated window IDs to stream in parallel (one process each) | |
| `--json` | JSON output (use with `--list`) | |
| `-h`, `--help` | Show help | |

### Examples

```bash
# Interactive: pick from a list
mac-screen-cast

# List windows (find window IDs)
mac-screen-cast -l

# List windows as JSON (for scripting)
mac-screen-cast -l --json

# Stream a specific window
mac-screen-cast -w 12345

# 720p at 60 fps
mac-screen-cast -w 12345 --width 1280 --fps 60

# Custom port
mac-screen-cast -w 12345 --port 9090

# Stream two windows in parallel (ports 8080/8081 and 8082/8083)
mac-screen-cast --windows 12345,67890 --fps 30
```

## How it works

```
ScreenCaptureKit (persistent SCStream, or SCScreenshotManager polling fallback)
    → CMSampleBuffer → IOSurface
    → VideoToolbox (H.264 encode, AVCC) → Bytes-backed NAL slicing
    ├─ WebCodecs path (localhost/HTTPS): AVCC + avcC over WebSocket → VideoDecoder → Canvas
    └─ WebRTC fallback: pooled FU-A RTP packets (RFC 6184) → rustrtc → <video>
```

- **Capture:** Starts with a persistent `SCStream` for lower overhead, probing the first frames for validity. If the stream fails, returns blank/nil pixel buffers, or produces no usable frame within 500ms, capture stops the stream and falls back to drift-compensated `SCScreenshotManager` polling. This keeps the fast path on supported windows while preserving macOS 26 native-app compatibility (e.g. Ghostty, Clash Verge).
- **Encode:** The GPU-resident `IOSurface` is passed zero-copy to VideoToolbox. Encoded AVCC frame data and SPS/PPS parameter sets are stored in `bytes::Bytes`.
- **Deliver (WebCodecs):** A WebSocket server on `port + 1` sends a binary config (width/height/fps, profile, `avcC` from SPS/PPS) and AVCC frame messages. The hub serializes each message once, gates new/slow clients on the next keyframe, and drops stale deltas for lagging clients. The browser decodes with hardware `VideoDecoder` and draws frames directly to a canvas, skipping SDP/ICE/DTLS/SRTP and WebRTC's jitter buffer. Used automatically on secure contexts (`localhost`/HTTPS).
- **Deliver (WebRTC fallback):** `FrameSamples` lazily packetizes SPS/PPS + AVCC NALs into rustrtc `MediaSample`s in one `send_many` call on the pipeline thread (no channel/sender task). Small NALs slice the original `Bytes` zero-copy; large FU-A fragments reuse a bounded buffer pool backed by `Bytes::from_owner`. `PeerConnection` is created lazily on the first `GET /offer`, and a page reload recreates the offer automatically.
- **Parallel streaming:** `--windows a,b,...` launches one independent child process per window (each with its own capture, encoder, HTTP, WebCodecs, and WebRTC pipeline). Stream `i` uses HTTP `port + 2i` and WebCodecs `port + 2i + 1`. Children start sequentially and the parent waits for each stream's `/ready` endpoint before launching the next to avoid concurrent ScreenCaptureKit startup contention; Ctrl+C stops all streams.
- **Shutdown:** Ctrl+C stops capture, encoder, HTTP server (`tiny_http::Server::unblock()`), and WebCodecs listener cleanly.

Encoded H.264 can be delivered over WebCodecs/WebSocket or [rustrtc](https://github.com/restsend/rustrtc) WebRTC.

## HTTP API

The local server listens on `0.0.0.0:<port>` (default `8080`):

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/` | GET | HTML player page (title and FPS rendered once at startup) |
| `/offer` | GET | SDP offer (`text/plain`), creating or refreshing the WebRTC session |
| `/signal` | POST | WebRTC answer + ICE candidates (`{"status":"ok"}`) |
| `/latency` | GET | Current capture-to-send latency in milliseconds |
| `/ready` | GET | `200 ok` after the first frame is processed, else `503 not ready` |

The WebCodecs WebSocket server listens on `0.0.0.0:<ws-port>` (default `port + 1`) and is only connected to by the player on secure contexts.

## Performance

Measured at 1280×772 @ 30fps with VideoToolbox hardware encoding on Apple Silicon (macOS 26, release build, Chrome window ID 61):

| Metric | Value |
|--------|-------|
| Pipeline latency (capture → send, server-side) | median 10ms, p95 20ms (range 4–23ms over 49 `/latency` samples) |
| CPU usage | ~4% of one core |
| Memory | ~20 MB RSS (~24 MB after a WebRTC handle is initialized) |
| Frame rate | ~24 fps captured / ~23 fps sent median on this window (target 30 fps; content and fallback mode dependent, debug builds lower) |

The pipeline is mostly GPU-accelerated: ScreenCaptureKit delivers GPU-resident buffers, VideoToolbox encodes on the media engine, and the CPU handles packetization with pooled FU-A buffers (typically well under 1ms per frame). WebCodecs + WebSocket on `localhost` or HTTPS avoids SDP/ICE/DTLS/SRTP and the WebRTC jitter buffer; WebRTC remains the fallback for plain LAN HTTP and unsupported browsers. Parallel `--windows` streams run in separate processes and scale independently until shared limits (hardware encoder sessions, capture bandwidth, network, memory) are reached.

> `/latency` and the player's `…ms` status display measure only server-side capture → encode → publish/send time. They do **not** include USB/WLAN transfer, browser decode, or display latency, so compare the two delivery paths with a glass-to-glass test (below).

### Measured benchmark results

Criterion (`cargo bench --bench packetization`, release build, Apple Silicon):

| Operation | Legacy path | Optimized path | Speedup |
|-----------|-------------|----------------|---------|
| Small NAL ≤ MTU (1 KB) | 159 ns (`packetize_nal`, including input `Vec` clone and per-packet allocations) | 19.4 ns (`packetize_nal_bytes_into`, reused output `Vec` + zero-copy `Bytes`) | **~8.2×** |
| 50 KB FU-A NAL (42 fragments) | 7.59 µs (`packetize_nal`) | 3.20 µs (`packetize_nal_bytes_into`, single contiguous buffer + reused output) | **~2.4×** |
| AVCC keyframe parse (SPS+PPS+IDR) | 256 ns (`avcc_nal_units`, allocating `Vec<Vec<u8>>`) | 19.9 ns (`AvccNalRanges`, zero-allocation ranges) | **~12.9×** |

These are parsing/packetization microbenchmarks, not end-to-end latency. Production `FrameSamples` additionally avoids the intermediate `Vec<(Bytes, bool)>`/mpsc/Tokio sender task and feeds rustrtc directly; the remaining `RtpPacket` payload copy is inside rustrtc. In the release pipeline above, median `/latency` was 10ms without a WebRTC handle; initializing one kept the median at 10ms (mean 10.1ms → 11.7ms) and raised RSS from ~20 MB to ~24 MB. A two-window release test (Chrome 61 + Ghostty 2640, the latter on polling fallback) had both `/ready` endpoints return 200: `/latency` medians 5ms and 6ms (p95 14ms), ~3.9%/3.6% CPU and ~19.5 MB RSS per child process, and stopped cleanly in 0.31s. The 2.4–12.9× figures apply to the hot parsing/packetization step only; server-side frame latency is dominated by capture/encode scheduling, so end-to-end gains are primarily from the WebCodecs transport path rather than this CPU saving.

### How to measure

Build the release binary first; debug builds are CPU-heavy enough to skew frame rate and latency results:

```bash
cargo build --release
```

**1. Packetization / AVCC microbenchmarks**

```bash
cargo bench --bench packetization

# quick smoke run without full statistical sampling
cargo bench --bench packetization -- --test
```

Criterion benchmarks cover the legacy `Vec` packetizer, the optimized `packetize_nal_bytes_into` path (reusable output buffer, contiguous FU-A), and zero-allocation `AvccNalRanges` parsing. Run on an idle Mac and compare like-for-like hardware/power modes.

**2. Server pipeline (capture → send)**

```bash
./target/release/mac-screen-cast -w <window-id> --fps 30 --width 1280 --port 8080
```

Watch the terminal's `cap: …fps  send: …fps  lat: …ms` line and poll `/latency`:

```bash
curl http://localhost:8080/latency
```

This measures capture, encode, queueing, WebCodecs publish, and WebRTC send overhead on the Mac; it is independent of which browser transport is used.

**3. End-to-end WebCodecs vs WebRTC**

Use the same phone, cast window, resolution/FPS, and network conditions:

- **WebRTC:** open `http://<Mac-LAN-IP>:8080/` (plain HTTP is an insecure context, so the player falls back to WebRTC).
- **WebCodecs:** reverse-forward the ports over USB — Android: `adb reverse tcp:8080 tcp:8080` and `adb reverse tcp:8081 tcp:8081`; HarmonyOS: DevEco Studio's `hdc rport tcp:8080 tcp:8080` and `hdc rport tcp:8081 tcp:8081` — then open `http://localhost:8080/` and confirm the status bar shows `WebCodecs`.

For true glass-to-glass latency, put a running millisecond timer in the captured window, point a slow-motion camera (or take repeated stills) at both the Mac screen and the phone screen, and compare the source clock with the phone display clock. Take 10+ samples per path and compare median/p95; display refresh and camera capture interval add a few milliseconds of measurement noise. For WebRTC receiver-side internals, `chrome://webrtc-internals` exposes `jitterBufferDelay`, `totalDecodeTime`, and `framesDecoded`; WebCodecs has no equivalent stats page, so use the timer test for a fair comparison.

**4. Multi-window scaling**

```bash
./target/release/mac-screen-cast --windows 12345,67890 --fps 30 --width 1280 --port 8080
```

Stream 0 uses HTTP `8080` / WebSocket `8081`; stream 1 uses `8082` / `8083`. Verify readiness, sample latency, and inspect CPU/RSS:

```bash
curl http://localhost:8080/ready
curl http://localhost:8082/ready
for p in 8080 8082; do curl -s http://localhost:$p/latency; echo; done
ps -o pid,%cpu,rss,command -p $(pgrep -f mac-screen-cast | paste -sd, -)
```

Compare each stream's `cap/send fps`, `/latency`, and aggregate process CPU/RSS as window count grows; per-stream fps should stay near target until hardware encoder sessions, capture bandwidth, network, or memory become the bottleneck.

## Dependencies

- [rustrtc](https://github.com/restsend/rustrtc) — pure Rust WebRTC
- [screencapturekit-rs](https://github.com/doom-fish/screencapturekit-rs) — ScreenCaptureKit bindings
- [videotoolbox-rs](https://github.com/doom-fish/videotoolbox-rs) — VideoToolbox bindings
- [bytes](https://crates.io/crates/bytes) — zero-copy AVCC/RTP payload slices and pooled FU-A ownership
- [tiny_http](https://crates.io/crates/tiny_http) — local HTTP server for the player and signaling
- [sha1](https://crates.io/crates/sha1) + [base64](https://crates.io/crates/base64) — WebSocket handshake accept key
- [tokio](https://crates.io/crates/tokio) — async runtime for WebRTC peer/track handling
- [clap](https://crates.io/crates/clap) + [qrcode](https://crates.io/crates/qrcode) — CLI parsing and terminal QR code

## License

MIT
