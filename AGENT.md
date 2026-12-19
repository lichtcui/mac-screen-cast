# mac-screen-cast

macOS screen capture + H.264 encoding + WebCodecs/WebSocket (preferred on
localhost/HTTPS) or WebRTC fallback. macOS-only on `master`.

## Commands

- `cargo fmt --all -- --check` / `cargo clippy --all-targets -- -D warnings` / `cargo test`
- `cargo bench --bench packetization -- --test` (benchmark smoke)
- `cargo test -- --ignored` requires Screen Recording permission; all other tests do not
- `bash -n docs/scripts/*.sh`

CI (`.github/workflows/ci.yml`) runs fmt, clippy, unit/integration tests, the
benchmark smoke test, and shell syntax checks, plus a RustSec audit action
(ignored tests are not run in CI). Lints live in `Cargo.toml` `[lints]` and
`clippy.toml` — fix the code, do not add prose rules or weaken lint config for
one-off violations.

## Non-obvious decisions (judgment calls / anti-jobs)

- **Capture fallback is intentional**: persistent `SCStream` is probed for
  500 ms / 3 blank frames, then falls back to `SCScreenshotManager` polling
  for macOS 26 native-app windows (Ghostty, Clash Verge, etc.). Do not remove
  the probe or fallback; `capture.rs` owns this state machine.
- **Delivery order**: WebCodecs only on secure contexts (`localhost` or
  trusted HTTPS); everything else uses WebRTC. LAN HTTP/HTTPS/WSS servers have
  no authentication and no TURN server by design — do not expose them publicly.
- **Protocol single source**: `codec.rs` message layouts (`CONFIG_HEADER_LEN`,
  `FRAME_HEADER_LEN`, type/flags) and `docs/resources/player.html` must stay in
  sync; `tests/ws_protocol.rs` locks the offsets. Update both and the test.
- **HTTP**: plain (`tiny_http`) and TLS listeners share `server::handle_request`
  (method matching, 1 MB body cap, `Cache-Control: no-store`). Do not fork
  routing or skip the cap on one transport.
- **State invariants**: `SharedState` fields are private; use its methods
  (`offer_sdp`, `refresh_webrtc`, `mark_signal_complete`, …) instead of adding
  public atomics/locks. WebRTC session version bumps on failure too.
- **Errors/exit**: module boundaries use typed error enums; `main` returns
  `ExitCode`. Do not call `std::process::exit` in business code (clippy
  disallows it); the Ctrl+C handler's `force_exit()` is the documented exception.
- **Encoder profile fallback**: `h264.rs` tries Constrained Baseline, then
  Baseline, then the encoder default because Intel GPUs reject Constrained
  Baseline for small windows; keep all three attempts.
- **TLS**: `--tls-cert`/`--tls-key` must be supplied together; the server cert
  SAN must contain the Mac's LAN IP and the phone must trust the CA for a
  secure context. `insecure_client_config` is loopback readiness probing only.
- **Accepted sockets**: macOS accepted sockets inherit `O_NONBLOCK`; HTTP/TLS and
  WebSocket handlers must switch to blocking mode before I/O.
- **Multi-window**: `--windows` starts one process per window sequentially,
  waiting for each child's `/ready`, to avoid macOS 26 capture startup hangs.
- **HTML template**: `server::html` replaces `{{FPS}}`, `{{WS_PORT}}`, then
  `{{TITLE}}` (title escaped last); tests cover this ordering.
- **Update check**: cache path is per-user (`MSC_VERSION_CACHE` overrides);
  spawned for streaming invocations (including `--windows` children) before
  capture setup, never on `--list`/`--help`.
- **Packaging**: `build.rs` adds the Swift rpath for crates.io installs (which
  do not carry `.cargo/config.toml`).

## Cross-platform docs

`docs/superpowers/specs/` and `docs/superpowers/plans/` describe the unmerged
`feat/cross-platform-linux` branch. They are design references only; master
does not contain Linux/Windows capture code or Linux dependencies.
