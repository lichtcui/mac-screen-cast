#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use mac_screen_cast::codec::{spawn_codec_server, CodecHub, CONFIG_HEADER_LEN, FRAME_HEADER_LEN};
use mac_screen_cast::h264::H264Frame;
use mac_screen_cast::tls;

fn key_frame() -> H264Frame {
    let sps = Bytes::from_static(&[0x67, 0x42, 0xC0, 0x1F, 0xAA]);
    let pps = Bytes::from_static(&[0x68, 0xCE, 0x38, 0x80]);
    let mut data = Vec::new();
    data.extend_from_slice(&[0, 0, 0, 6, 0x67, 0x42, 0xC0, 0x1F, 0xAA, 0xBB]);
    data.extend_from_slice(&[0, 0, 0, 4, 0x68, 0xCE, 0x38, 0x80]);
    data.extend_from_slice(&[0, 0, 0, 4, 0x65, 1, 2, 3]);
    H264Frame {
        data: Bytes::from(data),
        is_keyframe: true,
        sps: Some(sps),
        pps: Some(pps),
    }
}

fn delta_frame() -> H264Frame {
    H264Frame {
        data: Bytes::from_static(&[0, 0, 0, 4, 0x41, 9, 8, 7]),
        is_keyframe: false,
        sps: None,
        pps: None,
    }
}

fn read_ws_frame<S: Read>(stream: &mut S) -> (u8, Vec<u8>) {
    let mut header = [0u8; 2];
    stream.read_exact(&mut header).unwrap();
    assert_eq!(header[1] & 0x80, 0, "server frames must be unmasked");
    let len = match header[1] & 0x7f {
        126 => {
            let mut b = [0u8; 2];
            stream.read_exact(&mut b).unwrap();
            u16::from_be_bytes(b) as usize
        }
        127 => {
            let mut b = [0u8; 8];
            stream.read_exact(&mut b).unwrap();
            u64::from_be_bytes(b) as usize
        }
        n => n as usize,
    };
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).unwrap();
    (header[0] & 0x0f, payload)
}

fn handshake<S: Read + Write>(stream: &mut S) {
    let request = "GET / HTTP/1.1\r\n\
                   Host: localhost\r\n\
                   Upgrade: websocket\r\n\
                   Connection: Upgrade\r\n\
                   Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                   Sec-WebSocket-Version: 13\r\n\r\n";
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut response = Vec::new();
    let mut byte = [0u8; 1];
    while !response.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        response.push(byte[0]);
    }
    let response = String::from_utf8(response).unwrap();
    assert!(response.starts_with("HTTP/1.1 101"), "{response}");
    assert!(
        response.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
        "{response}"
    );
}

fn wait_for_client(hub: &CodecHub) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while hub.client_count() == 0 {
        assert!(Instant::now() < deadline, "client never registered");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn assert_protocol_sequence<S: Read + Write>(stream: &mut S, hub: &CodecHub) {
    handshake(stream);
    wait_for_client(hub);

    // Delta before the first keyframe must be dropped.
    hub.publish(&delta_frame());
    hub.publish(&key_frame());

    let (opcode, config) = read_ws_frame(stream);
    assert_eq!(opcode, 2);
    assert_eq!(config[0], 1, "config message type");
    assert!(config.len() >= CONFIG_HEADER_LEN);
    assert_eq!(u32::from_be_bytes(config[1..5].try_into().unwrap()), 1280);
    assert_eq!(u32::from_be_bytes(config[5..9].try_into().unwrap()), 720);
    assert_eq!(u32::from_be_bytes(config[9..13].try_into().unwrap()), 30);
    assert_eq!(&config[13..16], &[0x42, 0xC0, 0x1F]);
    let avcc_len = u32::from_be_bytes(config[16..20].try_into().unwrap()) as usize;
    assert_eq!(config.len(), CONFIG_HEADER_LEN + avcc_len);

    let (opcode, frame) = read_ws_frame(stream);
    assert_eq!(opcode, 2);
    assert_eq!(frame[0], 2, "frame message type");
    assert_eq!(frame[1] & 1, 1, "keyframe flag");
    let data_len = u32::from_be_bytes(frame[10..14].try_into().unwrap()) as usize;
    assert_eq!(frame.len(), FRAME_HEADER_LEN + data_len);

    hub.publish(&delta_frame());
    let (opcode, delta) = read_ws_frame(stream);
    assert_eq!(opcode, 2);
    assert_eq!(delta[0], 2);
    assert_eq!(delta[1] & 1, 0, "delta flag");
    assert_eq!(
        u32::from_be_bytes(delta[10..14].try_into().unwrap()) as usize,
        delta.len() - FRAME_HEADER_LEN
    );
}

#[test]
fn ws_protocol_config_then_keyframe_then_delta() {
    let hub = Arc::new(CodecHub::new(30, 1280, 720));
    let srv = spawn_codec_server(0, hub.clone(), None).unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", srv.port())).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    assert_protocol_sequence(&mut stream, &hub);
    srv.stop();
}

#[test]
fn wss_protocol_matches_plain_ws_layout() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let tls_cfg =
        tls::load_server_config(&dir.join("test-cert.pem"), &dir.join("test-key.pem")).unwrap();
    let hub = Arc::new(CodecHub::new(30, 1280, 720));
    let srv = spawn_codec_server(0, hub.clone(), Some(tls_cfg)).unwrap();

    let tcp = TcpStream::connect(("127.0.0.1", srv.port())).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let cfg = tls::insecure_client_config().unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(cfg, name).unwrap();
    let mut stream = rustls::StreamOwned::new(conn, tcp);

    assert_protocol_sequence(&mut stream, &hub);
    srv.stop();
}

#[test]
fn player_html_uses_the_same_protocol_offsets() {
    let html = include_str!("../docs/resources/player.html");
    assert!(html.contains(&format!("u8.length<{CONFIG_HEADER_LEN}")));
    assert!(html.contains(&format!("u8.length<{FRAME_HEADER_LEN}")));
    assert!(html.contains("view.getUint32(16)"));
    assert!(html.contains("view.getUint32(10)"));
    assert!(html.contains(&format!("{CONFIG_HEADER_LEN}+avccLen")));
    assert!(html.contains(&format!("{FRAME_HEADER_LEN}+len")));
    assert!(html.contains("type===1"));
    assert!(html.contains("type===2"));
}
