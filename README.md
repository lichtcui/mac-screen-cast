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

After selecting a window, open the printed URL (e.g. `http://192.168.1.100:8080`) in any browser on the same network. On `localhost` or **HTTPS** the player uses WebCodecs decoding over a WebSocket to a canvas; on plain LAN HTTP / browsers without WebCodecs it automatically falls back to WebRTC (`<video>`). Reloading the page recreates the WebRTC session if used, so refreshing or retrying works without restarting the broadcaster.

> No TURN server is configured, so WebRTC streams only work within the local network. The HTTP/HTTPS and WebSocket/WSS servers have no authentication — use them only on trusted LANs. WebCodecs requires a secure context, so use **HTTPS** (`--tls-cert`/`--tls-key`) or `localhost`; plain LAN HTTP uses the WebRTC fallback.

#### Phone WebCodecs over LAN HTTPS: full certificate setup

On plain LAN HTTP phones use the WebRTC fallback. For the faster WebCodecs path over Wi-Fi, the phone must open an HTTPS URL whose certificate it trusts; merely dismissing a browser certificate warning does **not** make the page a secure context.

End-to-end flow:

1. Find the Mac's LAN IP and create a local CA + server certificate.
2. Transfer the **CA certificate** (not the server certificate) to the phone.
3. Install and trust the CA on the phone.
4. Start `mac-screen-cast` with `--tls-cert`/`--tls-key`.
5. Scan the terminal QR code (recommended, avoids URL typos) or open the HTTPS URL.
6. Confirm the status bar shows `WebCodecs`; re-sign the server certificate if the Mac's IP changes.

##### 1. Create the CA and server certificate

Find the Mac's LAN IP (`ipconfig getifaddr en0`) and use that exact IP in the certificate SAN. Generate the files once and keep them outside the repository (replace `192.168.1.100` below with your Mac's IP):

```bash
TLS_DIR="$HOME/Library/Application Support/mac-screen-cast/tls"
mkdir -p "$TLS_DIR" && chmod 700 "$TLS_DIR"
cd "$TLS_DIR"

# Local root CA (10 years; only used to sign this Mac's TLS server certs)
openssl req -x509 -newkey rsa:2048 -sha256 -nodes \
  -keyout ca.key -out ca.pem -days 3650 \
  -subj "/CN=mac-screen-cast Local CA/O=mac-screen-cast" \
  -addext "basicConstraints=critical,CA:TRUE,pathlen:0" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" \
  -addext "subjectKeyIdentifier=hash"

# Server cert (825 days; SAN must contain the exact IP used in the phone URL)
cat > server.ext <<'EOF'
subjectAltName=IP:192.168.1.100,IP:127.0.0.1,DNS:localhost
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectKeyIdentifier=hash
authorityKeyIdentifier=keyid,issuer
EOF

openssl req -newkey rsa:2048 -sha256 -nodes \
  -keyout server.key -out server.csr -subj "/CN=192.168.1.100/O=mac-screen-cast"
openssl x509 -req -sha256 -days 825 -in server.csr \
  -CA ca.pem -CAkey ca.key -CAcreateserial \
  -out server.pem -extfile server.ext

openssl verify -CAfile ca.pem server.pem
# Phone-installable copies of the CA (PEM .crt and DER .cer)
cp ca.pem mac-screen-cast-ca.crt
openssl x509 -in ca.pem -outform DER -out mac-screen-cast-ca.cer
chmod 600 ca.key server.key
```

The persistent directory then looks like:

```text
~/Library/Application Support/mac-screen-cast/tls/
├── ca.key                  # private; never share (0600)
├── ca.pem                  # local root CA
├── mac-screen-cast-ca.crt # CA in PEM format, for the phone
├── mac-screen-cast-ca.cer # CA in DER format, for the phone
├── server.key             # private; never share (0600)
├── server.pem             # server cert + SAN (given to the app)
└── server.ext
```

##### 2. Transfer the CA to the phone

Transfer `mac-screen-cast-ca.crt`, `mac-screen-cast-ca.cer`, or `mac-screen-cast-ca.pem` — **do not install `server.pem` on the phone** — using whichever method is available: USB file transfer, AirDrop, cloud drive, etc.

For HarmonyOS 7 via `hdc` (bundled with DevEco Studio), push the CA into the phone's Download folder:

```bash
HDC=/Applications/DevEco-Studio.app/Contents/sdk/default/openharmony/toolchains/hdc
TLS_DIR="$HOME/Library/Application Support/mac-screen-cast/tls"

"$HDC" list targets
"$HDC" file send "$TLS_DIR/ca.pem" \
  /storage/media/100/local/files/Docs/Download/mac-screen-cast-ca.pem
"$HDC" file send "$TLS_DIR/mac-screen-cast-ca.cer" \
  /storage/media/100/local/files/Docs/Download/mac-screen-cast-ca.cer
```

If the download directory differs on your device, locate it in the phone's Files app or with `hdc shell ls`. For Android, copy the CA with a USB connection or `adb push` instead.

##### 3. Install and trust the CA on the phone

- **HarmonyOS 7:** open the system Certificate Manager directly (using the `HDC` path from step 2):
  ```bash
  "$HDC" shell aa start -a MainAbility -b com.ohos.certmanager
  ```
  Choose **Install from storage → CA certificate → Download**, select `mac-screen-cast-ca.pem` (or `.crt`/`.cer`), and complete the screen-lock/PIN prompt. Menu labels can vary: `设置 → 隐私和安全 → 高级 → 证书与凭据 → 从存储安装 → CA 证书`.
  After installation, verify under **Trusted credentials → User** (受信任的凭据 → 用户) that **`mac-screen-cast Local CA`** is listed.
- **Android (may vary by vendor):** Settings → Security → More security settings → Encryption & credentials → Install a certificate → CA certificate, choose `mac-screen-cast-ca.cer`/`.crt` (set a screen-lock PIN first if prompted).
- **iOS:** install the profile, then enable full trust under Settings → General → About → Certificate Trust Settings.

If the browser still reports an untrusted certificate after installing, re-check that the CA (not `server.pem`) is present under user-trusted credentials, the phone date/time is correct, and the browser was restarted. Some HarmonyOS versions may restrict user-installed CAs for certain apps; if this browser cannot trust it, use the USB `localhost` flow below or another browser that honors user CAs.

##### 4. Start HTTPS + WSS and scan the QR code

```bash
TLS_DIR="$HOME/Library/Application Support/mac-screen-cast/tls"
mac-screen-cast -w 12345 --port 8080 \
  --tls-cert "$TLS_DIR/server.pem" --tls-key "$TLS_DIR/server.key"
```

The app starts the HTTPS player server and WSS WebCodecs server, and prints an ASCII QR code in the terminal encoding `https://<Mac-LAN-IP>:8080/`. Scan that QR code with the phone's camera/browser instead of typing the address — it avoids IP/port typos and automatically uses the right scheme. The page connects to `wss://<Mac-LAN-IP>:8081` automatically.

`--windows` validates and forwards both TLS flags to every child and probes `/ready` over HTTPS. With TLS enabled, plain `http://...:8080` no longer works; use `https://`.

##### 5. Verify from the Mac and the phone

```bash
TLS_DIR="$HOME/Library/Application Support/mac-screen-cast/tls"
MAC_IP=192.168.1.100  # the same IP included in server.ext
openssl x509 -in "$TLS_DIR/server.pem" -noout -subject -issuer -dates -ext subjectAltName
curl --cacert "$TLS_DIR/ca.pem" "https://$MAC_IP:8080/ready"
curl --cacert "$TLS_DIR/ca.pem" "https://$MAC_IP:8080/latency"
```

On the phone: make sure it is on the same Wi-Fi/LAN, scan the QR code, and confirm the status bar shows **`WebCodecs`**. If it shows `WebRTC`, either the browser lacks H.264 `VideoDecoder` support or WebCodecs initialization failed; WebRTC still works as the fallback. If the page cannot connect, verify the scanned URL's IP against `ipconfig getifaddr en0` and check that the phone can reach `https://<Mac-LAN-IP>:8080/ready` (some Wi-Fi networks enable client isolation).

##### 6. When the Mac's LAN IP changes

The server certificate is tied to the SAN; if the router assigns a new IP, re-sign `server.pem` with the **same CA** (no phone CA reinstall needed), add the new IP to `server.ext`, and restart the app:

```bash
cd "$HOME/Library/Application Support/mac-screen-cast/tls"
# Example: update server.ext SAN to include the new IP, e.g.
# subjectAltName=IP:192.168.1.100,IP:10.0.0.25,IP:127.0.0.1,DNS:localhost
NEW_IP=10.0.0.25
openssl req -newkey rsa:2048 -sha256 -nodes \
  -keyout server.key -out server.csr -subj "/CN=$NEW_IP/O=mac-screen-cast"
openssl x509 -req -sha256 -days 825 -in server.csr \
  -CA ca.pem -CAkey ca.key -CAcreateserial \
  -out server.pem -extfile server.ext
openssl verify -CAfile ca.pem server.pem
chmod 600 server.key
```

Restart `mac-screen-cast` and scan the new QR code (with `--windows`, the parent prints each stream's URL/QR as children start).

Safety and renewal notes:

- Keep `ca.key` and `server.key` private (`chmod 600`) and out of git. Back up `ca.key`: if it is lost, you must create a new CA and install/trust it on the phone again.
- The leaf certificate expires after 825 days and the CA after 10 years; renew the leaf with the same CA before expiry.
- The HTTPS/WSS servers have no authentication; only run them on a trusted LAN and do not expose the ports to the internet.
- Clicking through a certificate warning does not grant a secure context; the CA must be properly trusted for WebCodecs to activate.

#### Testing WebCodecs on a phone via USB (no certificate)

To test the WebCodecs path without HTTPS, reverse-forward the two ports so the phone can open `http://localhost:8080/` (localhost is a secure context). Keep the USB cable connected while testing. Both Android and HarmonyOS (Huawei browser) have been verified with this flow; the status bar shows `WebCodecs` when active.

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
| `--port` | HTTP/HTTPS server port | `8080` |
| `--ws-port` | WebCodecs WebSocket/WSS port | `--port` + 1 |
| `--tls-cert` | PEM certificate chain for built-in HTTPS + WSS (requires `--tls-key`) | plain HTTP |
| `--tls-key` | PEM private key (PKCS#8, PKCS#1 RSA, or SEC1 EC) for built-in TLS | plain HTTP |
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

# Stream with built-in HTTPS + WSS for low-latency WebCodecs on a phone
TLS_DIR="$HOME/Library/Application Support/mac-screen-cast/tls"
mac-screen-cast -w 12345 \
  --tls-cert "$TLS_DIR/server.pem" --tls-key "$TLS_DIR/server.key"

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
- **Deliver (WebCodecs):** A WebSocket server on `port + 1` sends a binary config (width/height/fps, profile, `avcC` from SPS/PPS) and AVCC frame messages. The hub serializes each message once, gates new/slow clients on the next keyframe, and drops stale deltas for lagging clients. The browser decodes with hardware `VideoDecoder` and draws frames directly to a canvas, skipping SDP/ICE/DTLS/SRTP and WebRTC's jitter buffer. Used automatically on secure contexts (`localhost` or HTTPS via `--tls-cert`/`--tls-key` with a trusted certificate). When TLS is enabled, both the player HTTP server and WebSocket server use rustls (HTTPS + WSS); the player selects `wss://` automatically when loaded over `https://`.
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

The WebCodecs WebSocket server listens on `0.0.0.0:<ws-port>` (default `port + 1`) and is only connected to by the player on secure contexts. With `--tls-cert`/`--tls-key`, all HTTP endpoints are served over HTTPS and the WebCodecs endpoint uses WSS on the same ports.

## Performance

There are two delivery paths. Capture, hardware encode, and packetization are shared on the Mac; the end-to-end latency difference comes from the browser transport/decode path.

### Path A — secure / faster: HTTPS + WSS → WebCodecs

Activated on `localhost` or trusted `https://` (`--tls-cert`/`--tls-key`) when the browser supports `VideoDecoder`; the status bar shows `WebCodecs`. H.264 AVCC travels over WSS straight into hardware `VideoDecoder` → canvas, with no SDP/ICE/DTLS/SRTP handshake and no WebRTC jitter buffer.

Measured on Apple Silicon (macOS 26, release build, 1280×772 @ 30fps target):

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

### Measured benchmark results

Criterion (`cargo bench --bench packetization`, release build, Apple Silicon):

| Operation | Legacy path | Optimized path | Speedup |
|-----------|-------------|----------------|---------|
| Small NAL ≤ MTU (1 KB) | 159 ns (`packetize_nal`, including input `Vec` clone and per-packet allocations) | 19.4 ns (`packetize_nal_bytes_into`, reused output `Vec` + zero-copy `Bytes`) | **~8.2×** |
| 50 KB FU-A NAL (42 fragments) | 7.59 µs (`packetize_nal`) | 3.20 µs (`packetize_nal_bytes_into`, single contiguous buffer + reused output) | **~2.4×** |
| AVCC keyframe parse (SPS+PPS+IDR) | 256 ns (`avcc_nal_units`, allocating `Vec<Vec<u8>>`) | 19.9 ns (`AvccNalRanges`, zero-allocation ranges) | **~12.9×** |

These are parsing/packetization microbenchmarks, not end-to-end latency. Production `FrameSamples` additionally avoids the intermediate `Vec<(Bytes, bool)>`/mpsc/Tokio sender task and feeds rustrtc directly; the remaining `RtpPacket` payload copy is inside rustrtc. In the release pipeline measurements above, median `/latency` was 10ms without a WebRTC handle; initializing one kept the median at 10ms (mean 10.1ms → 11.7ms) and raised RSS from ~20 MB to ~24 MB. The same-window TLS A/B test kept median `/latency` at 13ms (p95 15ms TLS vs 17ms plain HTTP). A two-window release test (Chrome 61 + Ghostty 2640, the latter on polling fallback) had both `/ready` endpoints return 200: `/latency` medians 5ms and 6ms (p95 14ms), ~3.9%/3.6% CPU and ~19.5 MB RSS per child process, and stopped cleanly in 0.31s. The 2.4–12.9× figures apply to the hot parsing/packetization step only; server-side frame latency is dominated by capture/encode scheduling, so end-to-end gains are primarily from the WebCodecs transport path rather than this CPU saving.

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

## Dependencies

- [rustrtc](https://github.com/restsend/rustrtc) — pure Rust WebRTC
- [screencapturekit-rs](https://github.com/doom-fish/screencapturekit-rs) — ScreenCaptureKit bindings
- [videotoolbox-rs](https://github.com/doom-fish/videotoolbox-rs) — VideoToolbox bindings
- [bytes](https://crates.io/crates/bytes) — zero-copy AVCC/RTP payload slices and pooled FU-A ownership
- [tiny_http](https://crates.io/crates/tiny_http) — local HTTP server for the player and signaling
- [sha1](https://crates.io/crates/sha1) + [base64](https://crates.io/crates/base64) — WebSocket handshake accept key
- [rustls](https://crates.io/crates/rustls) — optional built-in HTTPS/WSS (`--tls-cert`/`--tls-key`)
- [tokio](https://crates.io/crates/tokio) — async runtime for WebRTC peer/track handling
- [clap](https://crates.io/crates/clap) + [qrcode](https://crates.io/crates/qrcode) — CLI parsing and terminal QR code

## License

MIT
