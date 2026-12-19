# Performance details

Detailed measurements, benchmarks, and reproduction steps for `mac-screen-cast`.
Measurements below were taken in December 2026 on Apple Silicon (macOS 26, release build, 1280×772 @ 30 fps target) unless noted.

## Two delivery paths

Capture, hardware encode, and packetization are shared on the Mac; the end-to-end latency difference comes from the browser transport/decode path.

### Path A — secure / faster: HTTPS + WSS → WebCodecs

Activated on `localhost` or trusted `https://` (`--tls-cert`/`--tls-key`) when the browser supports `VideoDecoder`; the status bar shows `WebCodecs`. H.264 AVCC travels over WSS straight into hardware `VideoDecoder` → canvas, with no SDP/ICE/DTLS/SRTP handshake and no WebRTC jitter buffer.

| Metric | Value |
|--------|-------|
| Server-side pipeline (`/latency`) | Active Chrome window: median 10ms, p95 20ms (49 samples). Mostly-static window with built-in HTTPS/WSS: median 13ms, p95 15ms (49 samples) |
| Built-in TLS cost | Same-window A/B: HTTPS median 13ms / p95 15ms vs plain HTTP median 13ms / p95 17ms — within noise, no measurable server-side regression |
| CPU usage | ~4% of one core on an active window (~1% on a mostly-static window) |
| Memory | ~20 MB RSS (HTTPS/WSS run: ~19.6 MB); no WebRTC handle allocated |
| Frame rate | ~24 fps captured / ~23 fps sent median on an active Chrome window (target 30 fps; content-dependent) |
| End-to-end | Faster/lower-latency path: skips WebRTC handshake and jitter buffer. `/latency` excludes Wi-Fi/USB, decode, and display; compare with the glass-to-glass test below |

### Path B — fallback / slower: plain HTTP → WebRTC

Used when the page is opened over plain LAN HTTP, the browser lacks WebCodecs, or WebCodecs initialization fails; the status bar shows `WebRTC`. The player creates a PeerConnection via `/offer` + `/signal`; H.264 goes through RTP/FU-A, DTLS/SRTP, and the browser's WebRTC jitter buffer into `<video>`.

| Metric | Value |
|--------|-------|
| Server-side pipeline (`/latency`) | Shared capture/encode pipeline: active-window release run median 10ms, p95 20ms; mostly-static same-window plain A/B median 13ms, p95 17ms |
| WebRTC handle cost | Initializing the handle kept median at 10ms (mean 10.1ms → 11.7ms) and raised RSS from ~20 MB to ~24 MB |
| CPU usage | ~4% of one core; ~4.4% after the WebRTC handle is initialized |
| Memory | ~24 MB RSS after WebRTC handle initialization (~4 MB more than Path A) |
| Frame rate | Same capture/encode path: ~24/23 fps on an active Chrome window; native-app windows on capture fallback may be lower |
| End-to-end | Slower than Path A because of SDP/ICE/DTLS/SRTP setup and the WebRTC receiver jitter buffer; no TURN server, so LAN-only |

The pipeline is mostly GPU-accelerated: ScreenCaptureKit delivers GPU-resident buffers, VideoToolbox encodes on the media engine, and the CPU handles packetization with pooled FU-A buffers (typically well under 1ms per frame). Parallel `--windows` streams run in separate processes and scale independently until shared limits (hardware encoder sessions, capture bandwidth, network, memory) are reached.

> `/latency` and the player's `…ms` status display measure only server-side capture → encode → publish/send time. They do **not** include USB/WLAN transfer, browser decode, or display latency, so compare the two delivery paths with a glass-to-glass test (below).

## Measured benchmark results

Criterion (`cargo bench --bench packetization`, release build, Apple Silicon):

| Operation | Legacy path | Optimized path | Speedup |
|-----------|-------------|----------------|---------|
| Small NAL ≤ MTU (1 KB) | 159 ns (`packetize_nal`, including input `Vec` clone and per-packet allocations) | 19.4 ns (`packetize_nal_bytes_into`, reused output `Vec` + zero-copy `Bytes`) | **~8.2×** |
| 50 KB FU-A NAL (42 fragments) | 7.59 µs (`packetize_nal`) | 3.20 µs (`packetize_nal_bytes_into`, single contiguous buffer + reused output) | **~2.4×** |
| AVCC keyframe parse (SPS+PPS+IDR) | 256 ns (`avcc_nal_units`, allocating `Vec<Vec<u8>>`) | 19.9 ns (`AvccNalRanges`, zero-allocation ranges) | **~12.9×** |

These are parsing/packetization microbenchmarks, not end-to-end latency. Production `FrameSamples` additionally avoids the intermediate `Vec<(Bytes, bool)>`/mpsc/Tokio sender task and feeds rustrtc directly; the remaining `RtpPacket` payload copy is inside rustrtc. The legacy `packetize_nal` path now shares the FU-A fragment encoder with the optimized paths, so treat its absolute figure as indicative and re-run `cargo bench --bench packetization` when comparing changes. In the release pipeline measurements above, median `/latency` was 10ms without a WebRTC handle; initializing one kept the median at 10ms (mean 10.1ms → 11.7ms) and raised RSS from ~20 MB to ~24 MB. The same-window TLS A/B test kept median `/latency` at 13ms (p95 15ms TLS vs 17ms plain HTTP). A two-window release test (Chrome 61 + Ghostty 2640, the latter on polling fallback) had both `/ready` endpoints return 200: `/latency` medians 5ms and 6ms (p95 14ms), ~3.9%/3.6% CPU and ~19.5 MB RSS per child process, and stopped cleanly in 0.31s. The 2.4–12.9× figures apply to the hot parsing/packetization step only; server-side frame latency is dominated by capture/encode scheduling, so end-to-end gains are primarily from the WebCodecs transport path rather than this CPU saving.

## How to measure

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

- **WebRTC fallback:** open `http://<Mac-LAN-IP>:8080/` (plain HTTP is an insecure context, so the player uses WebRTC; status bar shows `WebRTC`).
- **WebCodecs over LAN HTTPS:** run with `--tls-cert`/`--tls-key` and a phone-trusted certificate containing the Mac's LAN IP, open `https://<Mac-LAN-IP>:8080/`, and confirm the status bar shows `WebCodecs`.
- **WebCodecs over USB (no certificate):** reverse-forward the ports — Android: `adb reverse tcp:8080 tcp:8080` and `adb reverse tcp:8081 tcp:8081`; HarmonyOS: DevEco Studio's `hdc rport tcp:8080 tcp:8080` and `hdc rport tcp:8081 tcp:8081` — then open `http://localhost:8080/` and confirm the status bar shows `WebCodecs`.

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
