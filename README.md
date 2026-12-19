# mac-screen-cast

[![Crates.io](https://img.shields.io/crates/v/mac-screen-cast)](https://crates.io/crates/mac-screen-cast)
[![Downloads](https://img.shields.io/crates/d/mac-screen-cast)](https://crates.io/crates/mac-screen-cast)
[![License](https://img.shields.io/crates/l/mac-screen-cast)](LICENSE)

Stream macOS screen to browser over LAN. Persistent ScreenCaptureKit `SCStream` capture with automatic `SCScreenshotManager` fallback, VideoToolbox hardware H.264 encoding, low-allocation pooled FU-A packetization, WebCodecs + WebSocket delivery with automatic WebRTC fallback, and multi-window parallel streaming.

## Demo

<img src="docs/demo.webp" alt="mac-screen-cast demo: CLI → browser streaming" width="100%">

## Performance

Measured at 1280×772 @ 30fps with VideoToolbox hardware encoding on Apple Silicon (M-series):

| Metric | Value |
|--------|-------|
| Pipeline latency (capture → send) | ~10ms typical, ~20ms at p95 (measured via `/latency`) |
| CPU usage | ~3–4% of one core |
| Memory | ~20 MB RSS (~24 MB when the WebRTC fallback is active) |
| Frame rate | 30 fps target; ~23–24 fps on an active Chrome window (content-dependent) |

Capture and encoding are hardware-accelerated (GPU capture → VideoToolbox encode), so CPU and memory usage stay very low.

**Which mode is faster?**

- On `localhost` or a trusted `https://` URL, the player uses **WebCodecs** automatically (status bar shows `WebCodecs`) — the fastest, lowest-latency path.
- On plain `http://<Mac-LAN-IP>` or browsers without WebCodecs, it falls back to **WebRTC** (status bar shows `WebRTC`). It works everywhere on the LAN but adds a little latency.

The latency above only covers the Mac side (capture → send). It does not include Wi-Fi/USB transfer, browser decoding, or display, so what you see on the phone is a bit higher.

For detailed per-path measurements, microbenchmarks, and how to reproduce them, see [docs/performance.md](docs/performance.md).

## Installation

### Requirements

- **macOS 14+ (Sonoma)** — ScreenCaptureKit + `SCScreenshotManager` availability
- **Screen Recording permission** — required by macOS for screen capture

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

### Option A — HTTP: simpler setup, slightly slower (WebRTC)

Just run it — a terminal picker will show all visible windows. Type a number and press Enter to start streaming:

```bash
mac-screen-cast
```

Then open the printed URL (e.g. `http://192.168.1.100:8080`) in any browser on the same network. Plain LAN HTTP is not a secure context, so the player automatically uses the WebRTC fallback (the status bar shows **`WebRTC`**). No certificate setup is needed. Reloading the page recreates the WebRTC session, so refreshing works without restarting the broadcaster.

Press **Ctrl+C** to stop streaming. A second Ctrl+C forces an immediate exit if the first doesn't respond.

> No TURN server is configured, so WebRTC streams only work within the local network. The HTTP/HTTPS and WebSocket/WSS servers have no authentication — use them only on trusted LANs.

### Option B — HTTPS: faster (WebCodecs), one-time CA setup on your phone

On `localhost` or **HTTPS** the player uses WebCodecs decoding over a WebSocket straight to a canvas (the status bar shows **`WebCodecs`**), skipping the WebRTC handshake and jitter buffer for lower latency. For a phone over Wi-Fi, the phone must trust a local HTTPS certificate; merely dismissing a browser certificate warning does **not** activate WebCodecs.

#### Phone WebCodecs over LAN HTTPS: full certificate setup

End-to-end flow:

1. Find the Mac's LAN IP and create a local CA + server certificate.
2. Transfer the **CA certificate** (not the server certificate) to the phone.
3. Install and trust the CA on the phone.
4. Start `mac-screen-cast` with `--tls-cert`/`--tls-key`.
5. Scan the terminal QR code (recommended, avoids URL typos) or open the HTTPS URL.
6. Confirm the status bar shows `WebCodecs`; re-sign the server certificate if the Mac's IP changes.

##### 1. Create the CA and server certificate

The easiest way is to let an AI assistant that can run terminal commands on your Mac do it.

**Recommended: paste this prompt into your AI assistant**

```text
Set up local HTTPS certificates for mac-screen-cast on this Mac.
- Create "$HOME/Library/Application Support/mac-screen-cast/tls" with permissions 700.
- Detect this Mac's current LAN IP (for example with `ipconfig getifaddr en0`); ask me only if none is found.
- Create a local root CA `ca.key` + `ca.pem` in that directory: RSA 2048, SHA-256, 3650 days,
  CN "mac-screen-cast Local CA", basicConstraints CA:TRUE,pathlen:0,
  keyUsage keyCertSign,cRLSign, subjectKeyIdentifier hash.
- Sign a server certificate `server.key` + `server.pem` with that CA: RSA 2048, SHA-256, 825 days,
  CN=<LAN_IP>, SAN "IP:<LAN_IP>,IP:127.0.0.1,DNS:localhost", CA:FALSE,
  keyUsage digitalSignature,keyEncipherment, extendedKeyUsage serverAuth.
- Write `server.ext`, verify with `openssl verify -CAfile ca.pem server.pem`,
  and `chmod 600 ca.key server.key`.
- Copy the CA to `mac-screen-cast-ca.crt` (PEM) and `mac-screen-cast-ca.cer` (DER).
- At the end, print the full path of the CA file I must transfer to my phone,
  and the mac-screen-cast command using --tls-cert and --tls-key with these files.
Do not print private key contents.
```

**CA file to put on your phone:** `~/Library/Application Support/mac-screen-cast/tls/mac-screen-cast-ca.crt` (or the same CA in DER format: `~/Library/Application Support/mac-screen-cast/tls/mac-screen-cast-ca.cer`). Do **not** transfer or install `server.pem` or `server.key` on the phone.

<details>
<summary>Manual certificate generation (without AI)</summary>

Replace `192.168.1.100` with your Mac's LAN IP (`ipconfig getifaddr en0`). The server certificate SAN must contain the exact IP used in the phone URL.

```bash
TLS_DIR="$HOME/Library/Application Support/mac-screen-cast/tls"
mkdir -p "$TLS_DIR" && chmod 700 "$TLS_DIR"
cd "$TLS_DIR"
# Local root CA (10 years)
openssl req -x509 -newkey rsa:2048 -sha256 -nodes \
  -keyout ca.key -out ca.pem -days 3650 \
  -subj "/CN=mac-screen-cast Local CA/O=mac-screen-cast" \
  -addext "basicConstraints=critical,CA:TRUE,pathlen:0" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" \
  -addext "subjectKeyIdentifier=hash"
# Server cert (825 days)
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
cp ca.pem mac-screen-cast-ca.crt
openssl x509 -in ca.pem -outform DER -out mac-screen-cast-ca.cer
chmod 600 ca.key server.key
```

Files created in `~/Library/Application Support/mac-screen-cast/tls/`:

```text
ca.key                  # CA private key; never share (0600)
ca.pem                  # local root CA
mac-screen-cast-ca.crt  # CA in PEM format, for the phone
mac-screen-cast-ca.cer  # CA in DER format, for the phone
server.key              # server private key; never share (0600)
server.pem              # server cert + SAN (given to the app)
server.ext
```

</details>

##### 2. Transfer the CA to the phone

Transfer the CA file to the phone: `~/Library/Application Support/mac-screen-cast/tls/mac-screen-cast-ca.crt` (or `mac-screen-cast-ca.cer`). Use USB file transfer, AirDrop, cloud drive, or any method you have. **Do not install `server.pem` on the phone.**

For HarmonyOS 7 via `hdc` (bundled with DevEco Studio), push the CA into the phone's Download folder:

```bash
HDC=/Applications/DevEco-Studio.app/Contents/sdk/default/openharmony/toolchains/hdc
TLS_DIR="$HOME/Library/Application Support/mac-screen-cast/tls"
"$HDC" list targets
"$HDC" file send "$TLS_DIR/mac-screen-cast-ca.crt" \
  /storage/media/100/local/files/Docs/Download/mac-screen-cast-ca.crt
"$HDC" file send "$TLS_DIR/mac-screen-cast-ca.cer" \
  /storage/media/100/local/files/Docs/Download/mac-screen-cast-ca.cer
```

If the download directory differs on your device, locate it in the phone's Files app or with `hdc shell ls`. For Android, copy the CA with a USB connection or `adb push` instead.

##### 3. Install and trust the CA on the phone

- **HarmonyOS 7:** open the system Certificate Manager directly (using the `HDC` path from step 2):
  ```bash
  "$HDC" shell aa start -a MainAbility -b com.ohos.certmanager
  ```
  Choose **Install from storage → CA certificate → Download**, select `mac-screen-cast-ca.crt` (or `.cer`), and complete the screen-lock/PIN prompt. Menu labels can vary: `设置 → 隐私和安全 → 高级 → 证书与凭据 → 从存储安装 → CA 证书`.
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

The server certificate is tied to the SAN. If the router assigns a new IP, re-sign `server.pem` with the **same CA** (no phone CA reinstall needed), update `server.ext` with the new IP, and restart the app. Paste this prompt into your AI assistant:

```text
The Mac's LAN IP changed. In "$HOME/Library/Application Support/mac-screen-cast/tls",
re-sign server.pem and server.key with the existing ca.pem/ca.key for this Mac's current LAN IP.
Update server.ext so subjectAltName includes the new IP, 127.0.0.1, and localhost.
Keep the existing CA, verify the new certificate, and print the new mac-screen-cast command.
```

Restart `mac-screen-cast` and scan the new QR code (with `--windows`, the parent prints each stream's URL/QR as children start).

<details>
<summary>Manual re-sign command (without AI)</summary>

```bash
cd "$HOME/Library/Application Support/mac-screen-cast/tls"
# Update server.ext SAN to include the new IP, e.g.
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

</details>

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

---

## More details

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
| `-V`, `--version` | Show version | |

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

### How it works

```
ScreenCaptureKit (persistent SCStream, or SCScreenshotManager polling fallback)
    → CMSampleBuffer → IOSurface
    → VideoToolbox (H.264 encode, AVCC) → Bytes-backed NAL slicing
    ├─ WebCodecs path (localhost/HTTPS): AVCC + avcC over WebSocket → VideoDecoder → Canvas
    └─ WebRTC fallback: pooled FU-A RTP packets (RFC 6184) → rustrtc → <video>
```

- **Capture:** Starts with a persistent `SCStream` for lower overhead, probing the first frames for validity. If the stream fails, returns blank/nil pixel buffers, or produces no usable frame within 500ms, capture stops the stream and falls back to drift-compensated `SCScreenshotManager` polling. This keeps the fast path on supported windows while preserving macOS 26 native-app compatibility (e.g. Ghostty, Clash Verge).
- **Encode:** The GPU-resident `IOSurface` is passed zero-copy to VideoToolbox. Encoded AVCC frame data and SPS/PPS parameter sets are stored in `bytes::Bytes`.
- **Deliver (WebCodecs):** A WebSocket server on `--ws-port` (default `port + 1`) sends a binary config (width/height/fps, profile, `avcC` from SPS/PPS) and AVCC frame messages. The hub serializes each message once, gates new/slow clients on the next keyframe, and drops stale deltas for lagging clients. The browser decodes with hardware `VideoDecoder` and draws frames directly to a canvas, skipping SDP/ICE/DTLS/SRTP and WebRTC's jitter buffer. Used automatically on secure contexts (`localhost` or HTTPS via `--tls-cert`/`--tls-key` with a trusted certificate). When TLS is enabled, both the player HTTP server and WebSocket server use rustls (HTTPS + WSS); the player selects `wss://` automatically when loaded over `https://`.
- **Deliver (WebRTC fallback):** `FrameSamples` lazily packetizes SPS/PPS + AVCC NALs into rustrtc `MediaSample`s in one `send_many` call on the pipeline thread (no channel/sender task). Small NALs slice the original `Bytes` zero-copy; large FU-A fragments reuse a bounded buffer pool backed by `Bytes::from_owner`. `PeerConnection` is created lazily on the first `GET /offer`, and a page reload recreates the offer automatically.
- **Parallel streaming:** `--windows a,b,...` launches one independent child process per window (each with its own capture, encoder, HTTP, WebCodecs, and WebRTC pipeline). Stream `i` uses HTTP `port + 2i` and WebCodecs `ws-base + 2i`, where `ws-base` is `--ws-port` (default `port + 1`, giving `port + 2i + 1`). Children start sequentially and the parent waits for each stream's `/ready` endpoint before launching the next to avoid concurrent ScreenCaptureKit startup contention; Ctrl+C stops all streams.
- **Shutdown:** Ctrl+C stops capture, encoder, HTTP server (`tiny_http::Server::unblock()`), and WebCodecs listener cleanly.

Encoded H.264 can be delivered over WebCodecs/WebSocket or [rustrtc](https://github.com/restsend/rustrtc) WebRTC.

### HTTP API

The local server listens on `0.0.0.0:<port>` (default `8080`):

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/` | GET | HTML player page (title and FPS rendered once at startup) |
| `/offer` | GET | SDP offer (`application/sdp`), creating or refreshing the WebRTC session |
| `/signal` | POST | WebRTC answer + ICE candidates (`{"status":"ok"}`) |
| `/latency` | GET | Current capture-to-send latency in milliseconds |
| `/ready` | GET | `200 ok` after the first frame is processed, else `503 not ready` |

The WebCodecs WebSocket server listens on `0.0.0.0:<ws-port>` (default `port + 1`) and is only connected to by the player on secure contexts. With `--tls-cert`/`--tls-key`, all HTTP endpoints are served over HTTPS and the WebCodecs endpoint uses WSS on the same ports.

### Performance details

Detailed per-path measurements, microbenchmarks, and reproduction steps are in [docs/performance.md](docs/performance.md).

### Dependencies

- [rustrtc](https://github.com/restsend/rustrtc) — pure Rust WebRTC
- [screencapturekit-rs](https://github.com/doom-fish/screencapturekit-rs) — ScreenCaptureKit bindings
- [videotoolbox-rs](https://github.com/doom-fish/videotoolbox-rs) — VideoToolbox bindings
- [bytes](https://crates.io/crates/bytes) — zero-copy AVCC/RTP payload slices and pooled FU-A ownership
- [tiny_http](https://crates.io/crates/tiny_http) — local HTTP server for the player and signaling
- [sha1](https://crates.io/crates/sha1) + [base64](https://crates.io/crates/base64) — WebSocket handshake accept key
- [rustls](https://crates.io/crates/rustls) — built-in HTTPS/WSS (enabled by `--tls-cert`/`--tls-key`)
- [tokio](https://crates.io/crates/tokio) — async runtime for WebRTC peer/track handling
- [clap](https://crates.io/crates/clap) + [qrcode](https://crates.io/crates/qrcode) — CLI parsing and terminal QR code

### License

MIT
