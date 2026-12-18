use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use rustrtc::config::MediaCapabilities;
use rustrtc::media::{MediaKind, MediaSample, VideoFrame, sample_track};
use rustrtc::{
    IceCandidate, PeerConnection, RtcConfiguration, RtpCodecParameters,
    SdpType, SessionDescription,
};
use tokio::runtime::Handle;

use crate::h264::{AvccNalRanges, H264Frame};

const RTP_CLOCK_RATE: u32 = 90000;
const RTP_MTU: usize = 1200;
const RTP_BATCH_CAPACITY: usize = 64;
const SEND_ERROR_THROTTLE: Duration = Duration::from_secs(5);

/// RTP packets for one frame — sent from caller thread to WebRTC Tokio task.
struct RtpBatch {
    ts: u32,
    packets: Vec<(Bytes, bool)>,
}

/// Closes the underlying `PeerConnection` once the last `WebRtcHandle` clone
/// is dropped. Explicit `close()` still closes it immediately.
struct CloseGuard {
    pc: PeerConnection,
    rt: Handle,
}

impl Drop for CloseGuard {
    fn drop(&mut self) {
        let _guard = self.rt.enter();
        self.pc.close();
    }
}

pub struct WebRtcHandle {
    pub offer: String,
    pc: PeerConnection,
    rtp_timestamp: Arc<AtomicU32>,
    rtp_ts_per_frame: u32,
    rt: Handle,
    close_guard: Arc<CloseGuard>,
    rtp_tx: tokio::sync::mpsc::Sender<RtpBatch>,
    rtp_buf: Vec<(Bytes, bool)>,
}

impl Clone for WebRtcHandle {
    fn clone(&self) -> Self {
        WebRtcHandle {
            offer: self.offer.clone(),
            pc: self.pc.clone(),
            rtp_timestamp: self.rtp_timestamp.clone(),
            rtp_ts_per_frame: self.rtp_ts_per_frame,
            rt: self.rt.clone(),
            close_guard: self.close_guard.clone(),
            rtp_tx: self.rtp_tx.clone(),
            rtp_buf: Vec::with_capacity(RTP_BATCH_CAPACITY),
        }
    }
}

impl WebRtcHandle {
    pub fn new(rt: Handle, fps: u32, width: u32, height: u32) -> Result<Self, String> {
        let level = |pixels: u32| -> &str {
            match pixels {
                p if p <= 1280 * 720 => "1f", // Level 3.1
                p if p <= 1920 * 1080 => "29", // Level 4.1
                _ => "32",                     // Level 5.0
            }
        };
        let profile_level_id = format!("42e0{}", level(width * height));

        let (pc, sample_source, offer_sdp) = rt.block_on({
            async move {
                let mut h264 = rustrtc::config::VideoCapability::h264();
                h264.fmtp = Some(format!(
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={}",
                    profile_level_id,
                ));

                let caps = MediaCapabilities {
                    video: vec![h264],
                    ..Default::default()
                };

                let config = RtcConfiguration {
                    ice_servers: vec![],
                    media_capabilities: Some(caps),
                    ..Default::default()
                };

                let pc = PeerConnection::new(config);

                let (source, track, feedback_rx) = sample_track(MediaKind::Video, 120);

                // Drain the feedback channel to prevent backpressure on the sender side.
                tokio::spawn(async move {
                    let mut rx = feedback_rx;
                    while rx.recv().await.is_some() {}
                });

                pc.add_track(
                    track,
                    RtpCodecParameters {
                        payload_type: 96,
                        clock_rate: RTP_CLOCK_RATE,
                        channels: 0,
                    },
                )
                .map_err(|e| e.to_string())?;

                let offer = pc.create_offer().await.map_err(|e| e.to_string())?;
                pc.set_local_description(offer)
                    .map_err(|e| e.to_string())?;

                if tokio::time::timeout(Duration::from_secs(3), pc.wait_for_gathering_complete())
                    .await
                    .is_err()
                {
                    eprintln!("  ICE gathering timed out after 3s — offer may lack full candidates");
                }

                let offer_sdp = pc
                    .local_description()
                    .ok_or("no local desc")?
                    .to_sdp_string();

                Ok::<_, String>((pc, source, offer_sdp))
            }
        })?;

        let close_guard = Arc::new(CloseGuard {
            pc: pc.clone(),
            rt: rt.clone(),
        });

        // Channel for RTP batches: caller thread → Tokio WebRTC send task.
        // Capacity 8 keeps latency bounded while smoothing brief send bursts.
        let (rtp_tx, mut rtp_rx) = tokio::sync::mpsc::channel::<RtpBatch>(8);

        let source_for_task = sample_source.clone();
        rt.spawn(async move {
            let mut last_error_log: Option<Instant> = None;
            while let Some(batch) = rtp_rx.recv().await {
                let samples = batch.packets.into_iter().map(|(payload, is_last)| {
                    MediaSample::Video(VideoFrame {
                        rtp_timestamp: batch.ts,
                        data: payload,
                        is_last_packet: is_last,
                        ..Default::default()
                    })
                });
                if let Err(e) = source_for_task.send_many(samples).await {
                    let should_log = last_error_log
                        .is_none_or(|t| t.elapsed() >= SEND_ERROR_THROTTLE);
                    if should_log {
                        eprintln!("\n  WebRTC send error: {}", e);
                        last_error_log = Some(Instant::now());
                    }
                }
            }
        });

        Ok(WebRtcHandle {
            offer: offer_sdp,
            pc,
            rtp_timestamp: Arc::new(AtomicU32::new(0)),
            rtp_ts_per_frame: RTP_CLOCK_RATE / fps.max(1),
            rt,
            close_guard,
            rtp_tx,
            rtp_buf: Vec::with_capacity(RTP_BATCH_CAPACITY),
        })
    }

    pub fn set_answer(&self, answer_sdp: String) -> Result<(), String> {
        let pc = self.pc.clone();
        self.rt.block_on(async {
            let answer =
                SessionDescription::parse(SdpType::Answer, &answer_sdp).map_err(|e| e.to_string())?;
            pc.set_remote_description(answer)
                .await
                .map_err(|e| e.to_string())
        })
    }

    pub fn add_candidate(&self, candidate: &str) -> Result<(), String> {
        let ice_candidate =
            IceCandidate::from_sdp(candidate).map_err(|e| format!("ICE parse error: {}", e))?;
        self.pc
            .add_ice_candidate(ice_candidate)
            .map_err(|e| e.to_string())
    }

    /// Close the PeerConnection. Safe to call from any thread.
    pub fn close(&self) {
        let _guard = self.rt.enter();
        self.pc.close();
    }

    /// Packetize and enqueue one encoded frame for WebRTC delivery.
    pub fn send_frame(&mut self, frame: H264Frame) -> Result<(), String> {
        self.rtp_buf.clear();

        let H264Frame {
            data,
            is_keyframe,
            sps,
            pps,
        } = frame;

        if is_keyframe {
            if let Some(sps) = sps {
                packetize_nal_bytes_into(sps, false, RTP_MTU, &mut self.rtp_buf);
            }
            if let Some(pps) = pps {
                packetize_nal_bytes_into(pps, false, RTP_MTU, &mut self.rtp_buf);
            }
        }

        for (range, is_last) in AvccNalRanges::new(&data) {
            let nal = data.slice(range);
            if is_keyframe {
                if let Some(7 | 8) = nal.first().map(|b| b & 0x1f) {
                    continue;
                }
            }
            packetize_nal_bytes_into(nal, is_last, RTP_MTU, &mut self.rtp_buf);
        }

        let ts = self
            .rtp_timestamp
            .fetch_add(self.rtp_ts_per_frame, Ordering::Relaxed);

        // Move the packet list into the channel and start the next frame with
        // a pre-sized reusable buffer (avoid per-NAL temporary allocations).
        let packets = std::mem::replace(
            &mut self.rtp_buf,
            Vec::with_capacity(RTP_BATCH_CAPACITY),
        );
        let batch = RtpBatch { ts, packets };

        self.rtp_tx
            .blocking_send(batch)
            .map_err(|e| format!("RTP channel closed: {}", e))
    }
}

// WebRtcHandle is stored inside Arc<RwLock<Option<...>>> and shared across
// threads (main pipeline + HTTP server). The Send assertion catches any
// future field additions that might break thread safety.
static_assertions::assert_impl_all!(WebRtcHandle: Send);

/// Packetize a NAL unit into RTP payloads, sharing slices of the input
/// `Bytes` when possible, and append them to `out`.
///
/// - NAL units that fit in one packet are appended as a single zero-copy
///   `Bytes` slice.
/// - Larger NAL units are FU-A fragmented (RFC 6184) into one contiguous
///   allocation; each packet is a zero-copy slice of that buffer.
pub fn packetize_nal_bytes_into(
    data: Bytes,
    is_last_nal: bool,
    mtu: usize,
    out: &mut Vec<(Bytes, bool)>,
) {
    if data.is_empty() {
        return;
    }
    if data.len() <= mtu {
        out.push((data, is_last_nal));
        return;
    }

    let max_chunk = mtu - 2;
    let nal_header = data[0];
    let fu_indicator = 0x1c | (nal_header & 0x60);
    let nal_type = nal_header & 0x1f;
    let payload_len = data.len() - 1;
    let num_fragments = payload_len.div_ceil(max_chunk);

    let mut buf = Vec::with_capacity(2 * num_fragments + payload_len);
    let mut offset = 1;
    while offset < data.len() {
        let chunk_end = (offset + max_chunk).min(data.len());
        let is_first = offset == 1;
        let is_last_fragment = chunk_end >= data.len();
        let fu_header = (if is_first { 0x80 } else { 0 })
            | (if is_last_fragment { 0x40 } else { 0 })
            | nal_type;
        buf.push(fu_indicator);
        buf.push(fu_header);
        buf.extend_from_slice(&data[offset..chunk_end]);
        offset = chunk_end;
    }

    let buf = Bytes::from(buf);
    out.reserve(num_fragments);
    let mut pos = 0;
    let mut remaining = payload_len;
    while remaining > 0 {
        let chunk_len = remaining.min(max_chunk);
        let total = 2 + chunk_len;
        let is_last_fragment = remaining <= max_chunk;
        out.push((
            buf.slice(pos..pos + total),
            is_last_fragment && is_last_nal,
        ));
        pos += total;
        remaining -= chunk_len;
    }
}

/// Packetize a NAL unit into RTP payloads, sharing slices of the input
/// `Bytes` when possible.
///
/// - NAL units that fit in one packet are returned as a single zero-copy
///   `Bytes` slice.
/// - Larger NAL units are FU-A fragmented (RFC 6184) into one contiguous
///   allocation; each packet is a zero-copy slice of that buffer.
pub fn packetize_nal_bytes(
    data: Bytes,
    is_last_nal: bool,
    mtu: usize,
) -> Vec<(Bytes, bool)> {
    let mut packets = Vec::new();
    packetize_nal_bytes_into(data, is_last_nal, mtu, &mut packets);
    packets
}

/// Packetize a NAL unit into one or more RTP payloads.
///
/// NAL units smaller than `mtu` are sent as a single packet.
/// Larger units are fragmented using FU-A (RFC 6184).
pub fn packetize_nal(
    data: Vec<u8>,
    is_last_nal: bool,
    mtu: usize,
) -> Vec<(Vec<u8>, bool)> {
    if data.is_empty() {
        return vec![];
    }
    if data.len() <= mtu {
        return vec![(data, is_last_nal)];
    }
    let nal_header = data[0];
    let fu_indicator = 0x1c | (nal_header & 0x60);
    let nal_type = nal_header & 0x1f;
    let max_chunk = mtu - 2;
    let num_fragments = (data.len() - 1).div_ceil(max_chunk);
    let mut packets = Vec::with_capacity(num_fragments);
    let mut offset = 1;
    while offset < data.len() {
        let chunk_end = (offset + max_chunk).min(data.len());
        let chunk = &data[offset..chunk_end];
        let is_first = offset == 1;
        let is_last_fragment = chunk_end >= data.len();
        let fu_header = (if is_first { 0x80 } else { 0 })
            | (if is_last_fragment { 0x40 } else { 0 })
            | nal_type;
        let mut payload = Vec::with_capacity(2 + chunk.len());
        payload.push(fu_indicator);
        payload.push(fu_header);
        payload.extend_from_slice(chunk);
        packets.push((payload, is_last_fragment && is_last_nal));
        offset = chunk_end;
    }
    packets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packetize_empty() {
        assert!(packetize_nal(vec![], false, 1200).is_empty());
    }

    #[test]
    fn packetize_single_small() {
        let nal = vec![0x41, 0x01, 0x02, 0x03];
        let packets = packetize_nal(nal, true, 1200);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].0, &[0x41, 0x01, 0x02, 0x03]);
        assert!(packets[0].1);
    }

    #[test]
    fn packetize_exact_mtu() {
        let mut nal = vec![0x41];
        nal.extend(std::iter::repeat_n(0xFF, 1199));
        let packets = packetize_nal(nal, true, 1200);
        assert_eq!(packets.len(), 1);
    }

    #[test]
    fn packetize_is_last_propagated() {
        let nal = vec![0x41, 0x01, 0x02, 0x03];
        let packets = packetize_nal(nal, false, 1200);
        assert_eq!(packets.len(), 1);
        assert!(!packets[0].1);
    }

    #[test]
    fn packetize_fua_basic() {
        let nal_type = 0x65;
        let mut nal = vec![nal_type];
        nal.extend(std::iter::repeat_n(0xFF, 2400));
        let packets = packetize_nal(nal, true, 1200);
        assert!(packets.len() >= 2, "should be fragmented into {} packets", packets.len());
        // All packets ≤ MTU
        for p in &packets {
            assert!(p.0.len() <= 1200, "packet too large: {}", p.0.len());
        }
        // First: FU-A start bit
        assert_ne!(packets[0].0[1] & 0x80, 0);
        assert!(!packets[0].1);
        // Last: FU-A end bit
        assert_ne!(packets.last().unwrap().0[1] & 0x40, 0);
        assert!(packets.last().unwrap().1);
    }

    #[test]
    fn packetize_fua_nal_type_preserved() {
        let mut nal = vec![0x21]; // NRI=1, type=1
        nal.extend(std::iter::repeat_n(0xFF, 2000));
        let packets = packetize_nal(nal, true, 1200);
        for p in &packets {
            assert_eq!(p.0[1] & 0x1f, 1, "NAL type should be 1");
        }
    }

    #[test]
    fn packetize_fua_is_last_nal_false() {
        let mut nal = vec![0x65];
        nal.extend(std::iter::repeat_n(0xFF, 2400));
        let packets = packetize_nal(nal, false, 1200);
        assert!(!packets.last().unwrap().1);
    }

    #[test]
    fn packetize_fua_three_fragments() {
        // 2401 byte NAL → 3 FU-A fragments (max_chunk=1198)
        let mut nal = vec![0x41];
        nal.extend(std::iter::repeat_n(0xAA, 2400));
        let packets = packetize_nal(nal, true, 1200);
        assert_eq!(packets.len(), 3);
        assert_ne!(packets[0].0[1] & 0x80, 0); // start
        assert_eq!(packets[0].0[1] & 0x40, 0);
        assert_eq!(packets[1].0[1] & 0xC0, 0); // continuation (no S/E)
        assert_eq!(packets[2].0[1] & 0x80, 0);
        assert_ne!(packets[2].0[1] & 0x40, 0); // end
    }

    #[test]
    fn packetize_fua_large_nal_integrity() {
        // Generate a 10 KB NAL with random payload, fragment it, then
        // verify the FU-A fragments reconstruct the original nal_type + payload.
        let nal_type: u8 = 0x65; // IDR slice
        let payload_size = 10_240;
        let mut nal = vec![nal_type];
        nal.extend((0..payload_size).map(|i| (i % 251) as u8));
        let mtu = 1200;

        let packets = packetize_nal(nal.clone(), true, mtu);
        assert!(packets.len() > 8, "10KB NAL should produce many fragments: {}", packets.len());

        // Reassemble: collect all FU-A payloads
        let mut reconstructed = Vec::new();
        for (i, (payload, _)) in packets.iter().enumerate() {
            assert!(payload.len() <= mtu, "fragment {} exceeds MTU: {}", i, payload.len());
            let fu_indicator = payload[0];
            let fu_header = payload[1];
            // Verify FU-A indicator (NAL type 28 = 0x1c) with same NRI
            assert_eq!(fu_indicator & 0x1f, 28, "fragment {}: not FU-A", i);
            assert_eq!(fu_indicator & 0x60, nal_type & 0x60, "fragment {}: NRI mismatch", i);
            // Verify FU header
            let is_start = (fu_header & 0x80) != 0;
            let is_end = (fu_header & 0x40) != 0;
            assert_eq!(is_start, i == 0, "fragment {}: start bit", i);
            assert_eq!(is_end, i == packets.len() - 1, "fragment {}: end bit", i);
            assert_eq!(fu_header & 0x1f, nal_type & 0x1f, "fragment {}: NAL type", i);
            // Append payload (skipping 2-byte FU-A header)
            reconstructed.extend_from_slice(&payload[2..]);
        }

        // Reconstructed payload should match original (skip nal_type byte)
        assert_eq!(reconstructed, nal[1..], "reconstructed payload mismatch");

        // Last packet should carry is_last_nal flag
        assert!(packets.last().unwrap().1, "last fragment should have is_last=true");
    }

    #[test]
    fn packetize_bytes_small_is_zero_copy() {
        let data = Bytes::from_static(&[0x41, 1, 2, 3]);
        let ptr = data.as_ptr();
        let packets = packetize_nal_bytes(data, true, 1200);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].0.as_ptr(), ptr);
        assert_eq!(&packets[0].0[..], &[0x41, 1, 2, 3]);
        assert!(packets[0].1);
    }

    #[test]
    fn packetize_bytes_matches_vec_path() {
        for len in [1200usize, 1201, 2400, 5000] {
            let mut nal = vec![0x65];
            nal.extend((0..len).map(|i| (i % 251) as u8));
            let expected = packetize_nal(nal.clone(), true, 1200);
            let actual = packetize_nal_bytes(Bytes::from(nal), true, 1200);
            assert_eq!(actual.len(), expected.len(), "len={len}");
            for ((a, al), (e, el)) in actual.iter().zip(expected.iter()) {
                assert_eq!(&a[..], e.as_slice(), "len={len}");
                assert_eq!(al, el, "len={len}");
            }
        }
    }

    #[test]
    fn packetize_bytes_extra_tail_fragment_shares_buffer() {
        // 2401-byte NAL → 3 FU-A fragments; each slice points into one buffer.
        let mut nal = vec![0x65];
        nal.extend(std::iter::repeat_n(0xFF, 2400));
        let packets = packetize_nal_bytes(Bytes::from(nal), true, 1200);
        assert_eq!(packets.len(), 3);
        assert_eq!(packets[0].0.len(), 1200);
        assert_eq!(packets[1].0.len(), 1200);
        assert_eq!(packets[2].0.len(), 6);
        // All fragments are slices of the same contiguous allocation.
        let base = packets[0].0.as_ptr() as usize;
        assert_eq!(packets[1].0.as_ptr() as usize, base + 1200);
        assert_eq!(packets[2].0.as_ptr() as usize, base + 2400);
        assert_ne!(packets[0].0[1] & 0x80, 0);
        assert_ne!(packets[2].0[1] & 0x40, 0);
        assert!(packets[2].1);
    }

    #[test]
    fn packetize_bytes_into_appends_to_existing_vec() {
        let mut out = Vec::with_capacity(8);
        out.push((Bytes::from_static(&[0xFF]), false));

        packetize_nal_bytes_into(Bytes::new(), true, 1200, &mut out);
        assert_eq!(out.len(), 1);

        let small = Bytes::from_static(&[0x41, 1, 2, 3]);
        packetize_nal_bytes_into(small, true, 1200, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(&out[0].0[..], &[0xFF]);
        assert_eq!(&out[1].0[..], &[0x41, 1, 2, 3]);
        assert!(out[1].1);

        let mut nal = vec![0x65];
        nal.extend(std::iter::repeat_n(0xFF, 2400));
        packetize_nal_bytes_into(Bytes::from(nal), true, 1200, &mut out);
        assert_eq!(out.len(), 5);
        assert!(out.last().unwrap().1);
    }

    #[test]
    fn packetize_fua_mtu_plus_one() {
        // NAL exactly 1 byte larger than MTU → two FU-A fragments
        let mut nal = vec![0x65];
        nal.extend(std::iter::repeat_n(0xFF, 1200)); // total 1201 bytes
        let packets = packetize_nal(nal, true, 1200);
        assert_eq!(packets.len(), 2, "MTU+1 should produce 2 fragments");
        // First fragment: FU-A start bit set, max_chunk=1198 bytes + 2 header = 1200
        assert_eq!(packets[0].0.len(), 1200);
        assert_ne!(packets[0].0[1] & 0x80, 0); // start
        assert_eq!(packets[0].0[1] & 0x40, 0);
        // Second fragment: FU-A end bit set, remaining 2 bytes
        assert_eq!(packets[1].0.len(), 2 + 2); // 2 remaining bytes + 2 header
        assert_eq!(packets[1].0[1] & 0x80, 0);
        assert_ne!(packets[1].0[1] & 0x40, 0); // end
        assert!(packets[1].1); // is_last propagated
    }
}
