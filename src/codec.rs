use std::collections::VecDeque;
use std::fmt;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use bytes::{Bytes, BytesMut};
use sha1::{Digest, Sha1};

use crate::h264::{AvccNalRanges, H264Frame};

use crate::tls::TlsConfig;

const WS_MAGIC: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HANDSHAKE_BYTES: usize = 16 * 1024;
const CLIENT_QUEUE_CAPACITY: usize = 32;
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

// Binary protocol sent inside WebSocket binary messages:
//   Config (type 1): [u8 type][u32 width][u32 height][u32 fps][3 profile bytes][u32 avcc_len][avcc]
//   Frame  (type 2): [u8 type][u8 flags (bit0=key)][u64 timestamp_us][u32 data_len][AVCC data]
// All integers are big-endian. Keep these offsets in sync with player.html
// (locked by tests/ws_protocol.rs).

const MSG_CONFIG: u8 = 1;
const MSG_FRAME: u8 = 2;
const FRAME_FLAG_KEY: u8 = 1;

/// Fixed prefix of a config message before the avcC bytes:
/// type(1) + width(4) + height(4) + fps(4) + profile(3) + avcc_len(4).
pub const CONFIG_HEADER_LEN: usize = 20;
/// Fixed prefix of a frame message before the AVCC bytes:
/// type(1) + flags(1) + timestamp(8) + data_len(4).
pub const FRAME_HEADER_LEN: usize = 14;

/// Errors from binding or starting the WebCodecs WebSocket server.
#[derive(Debug)]
pub enum CodecError {
    Bind { port: u16, source: String },
    Listener(String),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::Bind { port, source } => {
                write!(f, "WebCodecs port {port} in use: {source}")
            }
            CodecError::Listener(e) => write!(f, "WebCodecs listener setup failed: {e}"),
        }
    }
}

impl std::error::Error for CodecError {}

#[derive(Clone)]
struct ConfigCache {
    profile: [u8; 3],
    avcc: Vec<u8>,
    ws_frame: Bytes,
}

struct Client {
    queue: Mutex<VecDeque<Bytes>>,
    ready: Condvar,
    closed: AtomicBool,
    awaiting_keyframe: AtomicBool,
}

impl Client {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::with_capacity(8)),
            ready: Condvar::new(),
            closed: AtomicBool::new(false),
            awaiting_keyframe: AtomicBool::new(true),
        }
    }

    fn lock_queue(&self) -> std::sync::MutexGuard<'_, VecDeque<Bytes>> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push_initial(&self, msg: Bytes) {
        let mut queue = self.lock_queue();
        queue.push_back(msg);
        self.ready.notify_one();
    }

    fn next_message(&self) -> Option<Bytes> {
        let mut queue = self.lock_queue();
        loop {
            if let Some(msg) = queue.pop_front() {
                return Some(msg);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            queue = self.ready.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.ready.notify_all();
    }
}

pub struct CodecHub {
    fps: u32,
    width: u32,
    height: u32,
    clients: Mutex<Vec<Arc<Client>>>,
    last_config: Mutex<Option<ConfigCache>>,
    next_ts_us: AtomicU64,
}

impl CodecHub {
    pub fn new(fps: u32, width: u32, height: u32) -> Self {
        Self {
            fps: fps.max(1),
            width,
            height,
            clients: Mutex::new(Vec::new()),
            last_config: Mutex::new(None),
            next_ts_us: AtomicU64::new(0),
        }
    }

    fn cached_config_frame(&self) -> Option<Bytes> {
        self.last_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|c| c.ws_frame.clone())
    }

    fn update_config(&self, sps: &[u8], pps: &[u8]) -> Option<Bytes> {
        if sps.len() < 4 || sps.len() > u16::MAX as usize || pps.len() > u16::MAX as usize {
            return None;
        }
        let avcc = build_avcc(sps, pps);
        let profile = [sps[1], sps[2], sps[3]];
        let mut cache = self.last_config.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = cache.as_ref() {
            if existing.profile == profile && existing.avcc == avcc {
                return Some(existing.ws_frame.clone());
            }
        }
        let payload = config_payload(self.width, self.height, self.fps, profile, &avcc);
        let ws_frame = encode_ws_frame(0x2, &payload);
        *cache = Some(ConfigCache {
            profile,
            avcc,
            ws_frame: ws_frame.clone(),
        });
        Some(ws_frame)
    }

    /// Publish one encoded frame to all connected WebCodecs clients.
    ///
    /// The protocol data is serialized and wrapped in a WebSocket frame once,
    /// then shared as `Bytes` across clients. Slow clients drop queued deltas
    /// and wait for the next keyframe instead of receiving a broken delta chain.
    pub fn publish(&self, frame: &H264Frame) {
        let mut config_frame = None;
        if frame.is_keyframe {
            if let (Some(sps), Some(pps)) = (&frame.sps, &frame.pps) {
                config_frame = self.update_config(sps, pps);
            }
        }

        let clients: Vec<Arc<Client>> = {
            let guard = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_empty() {
                return;
            }
            guard.clone()
        };

        let any_active = frame.is_keyframe
            || clients
                .iter()
                .any(|c| !c.awaiting_keyframe.load(Ordering::Acquire));
        if !any_active {
            return;
        }

        let ts_us = self
            .next_ts_us
            .fetch_add((1_000_000 / u64::from(self.fps)).max(1), Ordering::Relaxed);
        let data = if frame.is_keyframe {
            avcc_for_webcodecs(frame)
        } else {
            frame.data.clone()
        };
        let frame_ws = encode_ws_frame(0x2, &frame_payload(&data, frame.is_keyframe, ts_us));

        let config_frame = if frame.is_keyframe {
            config_frame.or_else(|| self.cached_config_frame())
        } else {
            None
        };

        for client in clients {
            if client.closed.load(Ordering::Acquire) {
                continue;
            }
            let mut queue = client.lock_queue();
            if frame.is_keyframe {
                if queue.len() >= CLIENT_QUEUE_CAPACITY {
                    queue.clear();
                }
                if let Some(cfg) = &config_frame {
                    queue.push_back(cfg.clone());
                }
                queue.push_back(frame_ws.clone());
                client.awaiting_keyframe.store(false, Ordering::Release);
                client.ready.notify_one();
            } else {
                if client.awaiting_keyframe.load(Ordering::Acquire) {
                    continue;
                }
                if queue.len() >= CLIENT_QUEUE_CAPACITY {
                    queue.clear();
                    client.awaiting_keyframe.store(true, Ordering::Release);
                    continue;
                }
                queue.push_back(frame_ws.clone());
                client.ready.notify_one();
            }
        }
    }

    fn register(&self) -> Arc<Client> {
        let client = Arc::new(Client::new());
        // Queue the latest config before the client becomes visible to
        // `publish`, so a keyframe can never beat its config message.
        if let Some(cfg) = self.cached_config_frame() {
            client.push_initial(cfg);
        }
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        clients.push(client.clone());
        client
    }

    fn unregister(&self, target: &Arc<Client>) {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        clients.retain(|c| !Arc::ptr_eq(c, target));
    }

    /// Number of currently connected clients (used by integration tests to
    /// wait until a WebSocket handshake has registered).
    pub fn client_count(&self) -> usize {
        self.clients.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn close_all(&self) {
        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        for client in clients.iter() {
            client.close();
        }
    }
}

fn build_avcc(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.extend_from_slice(&sps[1..4]); // profile, compatibility, level
    out.push(0xFF); // 6 reserved bits + lengthSizeMinusOne = 3
    out.push(0xE1); // 3 reserved bits + numOfSequenceParameterSets = 1
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1); // numOfPictureParameterSets
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    out
}

fn config_payload(width: u32, height: u32, fps: u32, profile: [u8; 3], avcc: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(CONFIG_HEADER_LEN + avcc.len());
    payload.push(MSG_CONFIG);
    payload.extend_from_slice(&width.to_be_bytes());
    payload.extend_from_slice(&height.to_be_bytes());
    payload.extend_from_slice(&fps.to_be_bytes());
    payload.extend_from_slice(&profile);
    payload.extend_from_slice(&(avcc.len() as u32).to_be_bytes());
    payload.extend_from_slice(avcc);
    debug_assert_eq!(payload.len(), CONFIG_HEADER_LEN + avcc.len());
    payload
}

fn frame_payload(data: &[u8], is_keyframe: bool, ts_us: u64) -> Vec<u8> {
    let mut payload = Vec::with_capacity(FRAME_HEADER_LEN + data.len());
    payload.push(MSG_FRAME);
    payload.push(if is_keyframe { FRAME_FLAG_KEY } else { 0 });
    payload.extend_from_slice(&ts_us.to_be_bytes());
    payload.extend_from_slice(&(data.len() as u32).to_be_bytes());
    payload.extend_from_slice(data);
    debug_assert_eq!(payload.len(), FRAME_HEADER_LEN + data.len());
    payload
}

/// Convert an AVCC frame into WebCodecs decoder input.
///
/// With an explicit AVC `description` (avcC), WebCodecs expects each chunk to
/// be AVCC length-prefixed NAL units. On keyframes prepend SPS/PPS if present
/// and drop duplicate parameter-set NALs already embedded in `frame.data`.
fn avcc_for_webcodecs(frame: &H264Frame) -> Bytes {
    if !frame.is_keyframe {
        return frame.data.clone();
    }
    let mut out = BytesMut::new();
    let mut append = |nal: &[u8]| {
        if !nal.is_empty() {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
    };
    let prepend_sps = frame.sps.as_ref().is_some_and(|s| !s.is_empty());
    let prepend_pps = frame.pps.as_ref().is_some_and(|s| !s.is_empty());
    if let Some(sps) = &frame.sps {
        append(sps);
    }
    if let Some(pps) = &frame.pps {
        append(pps);
    }
    for (range, _) in AvccNalRanges::new(&frame.data) {
        let nal = &frame.data[range];
        let nal_type = nal.first().map(|b| b & 0x1f);
        if (prepend_sps && nal_type == Some(7)) || (prepend_pps && nal_type == Some(8)) {
            continue;
        }
        append(nal);
    }
    out.freeze()
}

/// Encode a payload as a complete unmasked server-to-client WebSocket frame.
fn encode_ws_frame(opcode: u8, payload: &[u8]) -> Bytes {
    let len = payload.len();
    let header_len = if len < 126 {
        2
    } else if len <= u16::MAX as usize {
        4
    } else {
        10
    };
    let mut out = Vec::with_capacity(header_len + len);
    out.push(0x80 | (opcode & 0x0f));
    if len < 126 {
        out.push(len as u8);
    } else if len <= u16::MAX as usize {
        out.push(126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(payload);
    Bytes::from(out)
}

fn accept_key(key: &str) -> String {
    let mut sha = Sha1::new();
    sha.update(key.as_bytes());
    sha.update(WS_MAGIC.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(sha.finalize())
}

fn websocket_accept(request: &str) -> Option<String> {
    for line in request.lines().skip(1) {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("sec-websocket-key") {
            let key = value.trim();
            if !key.is_empty() {
                return Some(accept_key(key));
            }
        }
    }
    None
}

fn read_handshake<S: Read>(stream: &mut S) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return String::from_utf8(buf).ok();
        }
        if buf.len() >= MAX_HANDSHAKE_BYTES {
            return None;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return None,
        }
    }
}

fn configure_tcp(stream: &TcpStream) -> std::io::Result<()> {
    // Accepted sockets inherit O_NONBLOCK from the listener on macOS; the
    // per-client thread uses blocking reads/writes with timeouts.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(CLIENT_WRITE_TIMEOUT))?;
    stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT))?;
    stream.set_nodelay(true)
}

fn handle_client<S: Read + Write>(mut stream: S, hub: Arc<CodecHub>) {
    let Some(request) = read_handshake(&mut stream) else {
        return;
    };
    let Some(accept) = websocket_accept(&request) else {
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        return;
    };
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {}\r\n\r\n",
        accept
    );
    if stream.write_all(response.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    let client = hub.register();
    while let Some(msg) = client.next_message() {
        if stream.write_all(&msg).is_err() || stream.flush().is_err() {
            break;
        }
    }
    hub.unregister(&client);
    client.close();
}

fn serve_client_thread(stream: TcpStream, hub: Arc<CodecHub>, tls: Option<TlsConfig>) {
    if configure_tcp(&stream).is_err() {
        return;
    }
    if let Some(config) = tls {
        match rustls::ServerConnection::new(config) {
            Ok(conn) => handle_client(rustls::StreamOwned::new(conn, stream), hub),
            Err(e) => eprintln!("\n  WebCodecs TLS handshake setup failed: {}", e),
        }
    } else {
        handle_client(stream, hub);
    }
}

pub struct CodecServer {
    stop: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
    hub: Arc<CodecHub>,
    port: u16,
}

impl CodecServer {
    /// Actual bound port (useful when constructed with port 0 in tests).
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::Release);
        self.hub.close_all();
        let _ = self.thread.join();
    }
}

/// Spawn the WebCodecs WebSocket server on `0.0.0.0:<port>`.
///
/// When `tls` is set, connections are accepted with TLS (`wss://`).
pub fn spawn_codec_server(
    port: u16,
    hub: Arc<CodecHub>,
    tls: Option<TlsConfig>,
) -> Result<CodecServer, CodecError> {
    let listener = TcpListener::bind(("0.0.0.0", port)).map_err(|e| CodecError::Bind {
        port,
        source: e.to_string(),
    })?;
    let bound_port = listener
        .local_addr()
        .map(|addr| addr.port())
        .unwrap_or(port);
    listener
        .set_nonblocking(true)
        .map_err(|e| CodecError::Listener(e.to_string()))?;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let hub_thread = hub.clone();
    let thread = thread::spawn(move || {
        while !stop_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let hub = hub_thread.clone();
                    let tls = tls.clone();
                    thread::spawn(move || serve_client_thread(stream, hub, tls));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(ACCEPT_POLL_INTERVAL);
                }
                Err(_) => thread::sleep(ACCEPT_POLL_INTERVAL),
            }
        }
        hub_thread.close_all();
    });

    Ok(CodecServer {
        stop,
        thread,
        hub,
        port: bound_port,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn test_frame(key: bool) -> H264Frame {
        let sps = Bytes::from_static(&[0x67, 0x42, 0xC0, 0x1F, 0xAA]);
        let pps = Bytes::from_static(&[0x68, 0xCE, 0x38, 0x80]);
        let mut data = Vec::new();
        if key {
            data.extend_from_slice(&[0, 0, 0, 6, 0x67, 0x42, 0xC0, 0x1F, 0xAA, 0xBB]);
            data.extend_from_slice(&[0, 0, 0, 4, 0x68, 0xCE, 0x38, 0x80]);
        }
        data.extend_from_slice(&[0, 0, 0, 4, 0x65, 1, 2, 3]);
        H264Frame {
            data: Bytes::from(data),
            is_keyframe: key,
            sps: key.then_some(sps),
            pps: key.then_some(pps),
        }
    }

    #[test]
    fn avcc_for_webcodecs_prepends_params_once() {
        let frame = test_frame(true);
        let out = avcc_for_webcodecs(&frame);
        // SPS (5 bytes) + PPS (4) + IDR slice (4), each with 4-byte prefix.
        let mut expected = Vec::new();
        for nal in [
            &[0x67, 0x42, 0xC0, 0x1F, 0xAA][..],
            &[0x68, 0xCE, 0x38, 0x80],
            &[0x65, 1, 2, 3],
        ] {
            expected.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            expected.extend_from_slice(nal);
        }
        assert_eq!(&out[..], &expected);
    }

    #[test]
    fn avcc_for_webcodecs_delta_is_unchanged() {
        let frame = test_frame(false);
        assert_eq!(avcc_for_webcodecs(&frame), frame.data);
    }

    #[test]
    fn avcc_config_matches_spec_layout() {
        let sps = [0x67, 0x42, 0xC0, 0x1F, 0xAA];
        let pps = [0x68, 0xCE, 0x38, 0x80];
        let avcc = build_avcc(&sps, &pps);
        assert_eq!(
            &avcc[..],
            &[
                1, 0x42, 0xC0, 0x1F, 0xFF, 0xE1, 0, 5, 0x67, 0x42, 0xC0, 0x1F, 0xAA, 1, 0, 4, 0x68,
                0xCE, 0x38, 0x80
            ]
        );
    }

    #[test]
    fn websocket_accept_matches_rfc_example() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn websocket_headers_are_unmasked_and_length_encoded() {
        for len in [5usize, 126, 65_535, 70_000] {
            let payload = vec![0x5A; len];
            let frame = encode_ws_frame(0x2, &payload);
            assert_eq!(frame[0], 0x82);
            if len < 126 {
                assert_eq!(frame[1] as usize, len);
            } else if len <= 65_535 {
                assert_eq!(frame[1], 126);
                assert_eq!(u16::from_be_bytes([frame[2], frame[3]]) as usize, len);
            } else {
                assert_eq!(frame[1], 127);
                assert_eq!(
                    u64::from_be_bytes(frame[2..10].try_into().unwrap()) as usize,
                    len
                );
            }
        }
    }

    #[test]
    fn hub_waits_for_keyframe_and_bundles_config() {
        let hub = CodecHub::new(30, 1280, 720);
        let client = hub.register();
        assert!(client.lock_queue().is_empty());

        hub.publish(&test_frame(false));
        assert!(client.lock_queue().is_empty());

        hub.publish(&test_frame(true));
        let messages: Vec<Bytes> = client.lock_queue().iter().cloned().collect();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0][0], 0x82);
        assert_eq!(messages[1][0], 0x82);
        assert!(!client.awaiting_keyframe.load(Ordering::Acquire));

        client.lock_queue().clear();
        hub.publish(&test_frame(false));
        assert_eq!(client.lock_queue().len(), 1);
    }

    #[test]
    fn hub_new_client_gets_cached_config_before_keyframe() {
        let hub = CodecHub::new(30, 1280, 720);
        hub.publish(&test_frame(true));
        let client = hub.register();
        assert_eq!(client.lock_queue().len(), 1);
        assert!(client.awaiting_keyframe.load(Ordering::Acquire));
    }

    #[test]
    fn hub_overflow_drops_backlog_and_waits_for_keyframe() {
        let hub = CodecHub::new(30, 1280, 720);
        let client = hub.register();
        hub.publish(&test_frame(true));
        client.lock_queue().clear();
        let delta = test_frame(false);
        for _ in 0..(CLIENT_QUEUE_CAPACITY + 2) {
            hub.publish(&delta);
        }
        assert!(client.awaiting_keyframe.load(Ordering::Acquire));
        assert!(client.lock_queue().is_empty());
        hub.publish(&test_frame(true));
        assert!(!client.awaiting_keyframe.load(Ordering::Acquire));
        assert_eq!(client.lock_queue().len(), 2);
    }

    #[test]
    fn protocol_payloads_include_dimensions_and_frame_header() {
        let cfg = config_payload(1280, 720, 30, [0x42, 0xC0, 0x1F], &[1, 2, 3]);
        assert_eq!(cfg[0], MSG_CONFIG);
        assert_eq!(u32::from_be_bytes(cfg[1..5].try_into().unwrap()), 1280);
        assert_eq!(u32::from_be_bytes(cfg[5..9].try_into().unwrap()), 720);
        assert_eq!(u32::from_be_bytes(cfg[9..13].try_into().unwrap()), 30);
        assert_eq!(&cfg[13..16], &[0x42, 0xC0, 0x1F]);
        assert_eq!(u32::from_be_bytes(cfg[16..20].try_into().unwrap()), 3);
        assert_eq!(CONFIG_HEADER_LEN, 20);
        assert_eq!(&cfg[CONFIG_HEADER_LEN..], &[1, 2, 3]);

        let frame = frame_payload(&[9, 8, 7], true, 42);
        assert_eq!(frame[0], MSG_FRAME);
        assert_eq!(frame[1], FRAME_FLAG_KEY);
        assert_eq!(u64::from_be_bytes(frame[2..10].try_into().unwrap()), 42);
        assert_eq!(u32::from_be_bytes(frame[10..14].try_into().unwrap()), 3);
        assert_eq!(FRAME_HEADER_LEN, 14);
        assert_eq!(&frame[FRAME_HEADER_LEN..], &[9, 8, 7]);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn ws_frame_length_encoding_round_trips(
            payload in prop::collection::vec(any::<u8>(), 0..70_000),
        ) {
            let frame = encode_ws_frame(0x2, &payload);
            prop_assert_eq!(frame[0], 0x82);
            let (header_len, encoded_len) = match frame[1] {
                126 => (4usize, u16::from_be_bytes([frame[2], frame[3]]) as usize),
                127 => (
                    10usize,
                    u64::from_be_bytes(frame[2..10].try_into().unwrap()) as usize,
                ),
                n => (2usize, n as usize),
            };
            prop_assert_eq!(encoded_len, payload.len());
            prop_assert_eq!(&frame[header_len..], &payload[..]);
            prop_assert_eq!(frame.len(), header_len + payload.len());
        }
    }
}
