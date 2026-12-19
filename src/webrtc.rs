use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use rustrtc::config::MediaCapabilities;
use rustrtc::media::{sample_track, MediaKind, MediaSample, SampleStreamSource, VideoFrame};
use rustrtc::{
    IceCandidate, PeerConnection, RtcConfiguration, RtpCodecParameters, SdpType, SessionDescription,
};
use tokio::runtime::Handle;

use crate::h264::{next_avcc_nal_range, H264Frame};

/// Errors from WebRTC session setup or frame delivery.
#[derive(Debug)]
pub enum WebRtcError {
    New(String),
    Sdp(String),
    Ice(String),
    Send(String),
}

impl fmt::Display for WebRtcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WebRtcError::New(e) => write!(f, "{e}"),
            WebRtcError::Sdp(e) => write!(f, "{e}"),
            WebRtcError::Ice(e) => write!(f, "{e}"),
            WebRtcError::Send(e) => write!(f, "WebRTC send error: {e}"),
        }
    }
}

impl std::error::Error for WebRtcError {}

const RTP_CLOCK_RATE: u32 = 90000;
const RTP_MTU: usize = 1200;
/// Enough headroom for a full keyframe plus several queued frames before
/// rustrtc's drop-oldest logic starts dropping packets.
const SAMPLE_QUEUE_CAPACITY: usize = 1024;
/// Recycle at most this many FU-A staging buffers; avoids unbounded retention
/// if the RTP task falls behind briefly.
const FU_A_POOL_CAPACITY: usize = 8;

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
    source: SampleStreamSource,
    fua_pool: BufferPool,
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
            source: self.source.clone(),
            fua_pool: self.fua_pool.clone(),
        }
    }
}

impl WebRtcHandle {
    pub fn new(rt: Handle, fps: u32, width: u32, height: u32) -> Result<Self, WebRtcError> {
        let level = |pixels: u32| -> &str {
            match pixels {
                p if p <= 1280 * 720 => "1f",  // Level 3.1
                p if p <= 1920 * 1080 => "29", // Level 4.1
                _ => "32",                     // Level 5.0
            }
        };
        let profile_level_id = format!("42e0{}", level(width * height));

        let (pc, sample_source, offer_sdp) = rt
            .block_on({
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

                    let (source, track, feedback_rx) =
                        sample_track(MediaKind::Video, SAMPLE_QUEUE_CAPACITY);

                    // Drain the feedback channel to prevent backpressure on the sender side.
                    tokio::spawn(async move {
                        let mut rx = feedback_rx;
                        while rx.recv().await.is_some() {}
                    });

                    pc.add_track(
                        track,
                        RtpCodecParameters {
                            payload_type: 96,
                            name: "H264".to_string(),
                            clock_rate: RTP_CLOCK_RATE,
                            channels: 0,
                        },
                    )
                    .map_err(|e| e.to_string())?;

                    let offer = pc.create_offer().await.map_err(|e| e.to_string())?;
                    pc.set_local_description(offer).map_err(|e| e.to_string())?;

                    if tokio::time::timeout(
                        Duration::from_secs(3),
                        pc.wait_for_gathering_complete(),
                    )
                    .await
                    .is_err()
                    {
                        eprintln!(
                            "  ICE gathering timed out after 3s — offer may lack full candidates"
                        );
                    }

                    let offer_sdp = pc
                        .local_description()
                        .ok_or("no local desc")?
                        .to_sdp_string();

                    Ok::<_, String>((pc, source, offer_sdp))
                }
            })
            .map_err(WebRtcError::New)?;

        let close_guard = Arc::new(CloseGuard {
            pc: pc.clone(),
            rt: rt.clone(),
        });

        Ok(WebRtcHandle {
            offer: offer_sdp,
            pc,
            rtp_timestamp: Arc::new(AtomicU32::new(0)),
            rtp_ts_per_frame: RTP_CLOCK_RATE / fps.max(1),
            rt,
            close_guard,
            source: sample_source,
            fua_pool: BufferPool::default(),
        })
    }

    pub fn set_answer(&self, answer_sdp: String) -> Result<(), WebRtcError> {
        let pc = self.pc.clone();
        self.rt.block_on(async {
            let answer = SessionDescription::parse(SdpType::Answer, &answer_sdp)
                .map_err(|e| WebRtcError::Sdp(e.to_string()))?;
            pc.set_remote_description(answer)
                .await
                .map_err(|e| WebRtcError::Sdp(e.to_string()))
        })
    }

    pub fn add_candidate(&self, candidate: &str) -> Result<(), WebRtcError> {
        let ice_candidate = IceCandidate::from_sdp(candidate)
            .map_err(|e| WebRtcError::Ice(format!("ICE parse error: {e}")))?;
        self.pc
            .add_ice_candidate(ice_candidate)
            .map_err(|e| WebRtcError::Ice(e.to_string()))
    }

    /// Close the PeerConnection. Safe to call from any thread.
    pub fn close(&self) {
        let _guard = self.rt.enter();
        self.pc.close();
    }

    /// Packetize and hand one encoded frame directly to rustrtc.
    ///
    /// The payload iterator is consumed by `send_many` in one call on the
    /// pipeline thread, avoiding the per-frame channel handoff and temporary
    /// packet vector. Large NAL units reuse pooled FU-A staging buffers.
    pub fn send_frame(&mut self, frame: H264Frame) -> Result<(), WebRtcError> {
        let ts = self
            .rtp_timestamp
            .fetch_add(self.rtp_ts_per_frame, Ordering::Relaxed);
        let samples = FrameSamples::new(frame, ts, &self.fua_pool);
        self.source
            .send_many(samples)
            .map_err(|e| WebRtcError::Send(e.to_string()))
    }
}

// WebRtcHandle is stored inside Arc<RwLock<Option<...>>> and shared across
// threads (main pipeline + HTTP server). The Send assertion catches any
// future field additions that might break thread safety.
static_assertions::assert_impl_all!(WebRtcHandle: Send);

/// Pool of reusable Vec buffers backing FU-A fragments. rustrtc copies each
/// payload into its own `RtpPacket`, so once the `MediaSample` is consumed the
/// staging buffer can return here and be reused by a later frame.
#[derive(Clone, Default)]
struct BufferPool {
    free: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl BufferPool {
    fn take(&self, capacity: usize) -> PooledBuffer {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        let mut buf = free.pop().unwrap_or_default();
        drop(free);
        buf.clear();
        if buf.capacity() < capacity {
            buf.reserve(capacity);
        }
        PooledBuffer {
            buf,
            pool: self.free.clone(),
        }
    }
}

struct PooledBuffer {
    buf: Vec<u8>,
    pool: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl AsRef<[u8]> for PooledBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.buf
    }
}

impl Drop for PooledBuffer {
    fn drop(&mut self) {
        self.buf.clear();
        if self.buf.capacity() == 0 {
            return;
        }
        let mut free = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if free.len() < FU_A_POOL_CAPACITY {
            free.push(std::mem::take(&mut self.buf));
        }
    }
}

/// Write the RFC 6184 FU-A representation of one oversized NAL unit into
/// `buf`: each fragment is a 2-byte FU indicator/header followed by payload.
///
/// This is the single fragmentation algorithm shared by the pooled pipeline
/// path (`FragmentState`), the `Bytes` packetizer, and the legacy `Vec`
/// packetizer so fixes cannot drift between copies.
fn write_fua_fragments(data: &[u8], max_chunk: usize, buf: &mut Vec<u8>) {
    let nal_header = data[0];
    let fu_indicator = 0x1c | (nal_header & 0x60);
    let nal_type = nal_header & 0x1f;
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
}

/// Lazily yields FU-A fragments from one contiguous pooled buffer.
struct FragmentState {
    buf: Bytes,
    pos: usize,
    remaining: usize,
    max_chunk: usize,
    is_last_nal: bool,
}

impl FragmentState {
    fn new(data: &[u8], is_last_nal: bool, mtu: usize, pool: &BufferPool) -> Self {
        debug_assert!(data.len() > mtu);
        let max_chunk = mtu - 2;
        let payload_len = data.len() - 1;
        let num_fragments = payload_len.div_ceil(max_chunk);
        let mut pooled = pool.take(2 * num_fragments + payload_len);
        write_fua_fragments(data, max_chunk, &mut pooled.buf);
        Self {
            buf: Bytes::from_owner(pooled),
            pos: 0,
            remaining: payload_len,
            max_chunk,
            is_last_nal,
        }
    }

    fn next_packet(&mut self) -> Option<(Bytes, bool)> {
        if self.remaining == 0 {
            return None;
        }
        let chunk_len = self.remaining.min(self.max_chunk);
        let total = 2 + chunk_len;
        let is_last_fragment = self.remaining <= self.max_chunk;
        let packet = self.buf.slice(self.pos..self.pos + total);
        self.pos += total;
        self.remaining -= chunk_len;
        Some((packet, is_last_fragment && self.is_last_nal))
    }
}

fn media_sample(payload: Bytes, is_last: bool, ts: u32) -> MediaSample {
    MediaSample::Video(VideoFrame {
        rtp_timestamp: ts,
        data: payload,
        is_last_packet: is_last,
        ..Default::default()
    })
}

/// Iterator of `MediaSample`s for one encoded frame. It walks the AVCC data
/// lazily and slices the original `Bytes` (or a pooled FU-A buffer) directly
/// into rustrtc, eliminating the intermediate packet vector.
struct FrameSamples<'a> {
    ts: u32,
    data: Bytes,
    is_keyframe: bool,
    sps: Option<Bytes>,
    pps: Option<Bytes>,
    pos: usize,
    pool: &'a BufferPool,
    pending_frag: Option<FragmentState>,
}

impl<'a> FrameSamples<'a> {
    fn new(frame: H264Frame, ts: u32, pool: &'a BufferPool) -> Self {
        let H264Frame {
            data,
            is_keyframe,
            sps,
            pps,
        } = frame;
        Self {
            ts,
            data,
            is_keyframe,
            sps,
            pps,
            pos: 0,
            pool,
            pending_frag: None,
        }
    }

    fn next_nal(&mut self) -> Option<(Bytes, bool)> {
        if let Some(sps) = self.sps.take() {
            if !sps.is_empty() {
                return Some((sps, false));
            }
        }
        if let Some(pps) = self.pps.take() {
            if !pps.is_empty() {
                return Some((pps, false));
            }
        }
        loop {
            let (range, is_last) = next_avcc_nal_range(&self.data, &mut self.pos)?;
            if self.is_keyframe {
                if let Some(7 | 8) = self.data.get(range.start).map(|b| b & 0x1f) {
                    continue;
                }
            }
            return Some((self.data.slice(range), is_last));
        }
    }
}

impl Iterator for FrameSamples<'_> {
    type Item = MediaSample;

    fn next(&mut self) -> Option<Self::Item> {
        let ts = self.ts;
        loop {
            if let Some(frag) = self.pending_frag.as_mut() {
                if let Some((payload, is_last)) = frag.next_packet() {
                    return Some(media_sample(payload, is_last, ts));
                }
                self.pending_frag = None;
            }

            let (nal, is_last) = self.next_nal()?;
            if nal.is_empty() {
                continue;
            }
            if nal.len() <= RTP_MTU {
                return Some(media_sample(nal, is_last, ts));
            }

            let mut frag = FragmentState::new(&nal, is_last, RTP_MTU, self.pool);
            if let Some((payload, last)) = frag.next_packet() {
                self.pending_frag = Some(frag);
                return Some(media_sample(payload, last, ts));
            }
        }
    }
}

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
    let payload_len = data.len() - 1;
    let num_fragments = payload_len.div_ceil(max_chunk);

    let mut buf = Vec::with_capacity(2 * num_fragments + payload_len);
    write_fua_fragments(&data, max_chunk, &mut buf);

    let buf = Bytes::from(buf);
    out.reserve(num_fragments);
    let mut pos = 0;
    let mut remaining = payload_len;
    while remaining > 0 {
        let chunk_len = remaining.min(max_chunk);
        let total = 2 + chunk_len;
        let is_last_fragment = remaining <= max_chunk;
        out.push((buf.slice(pos..pos + total), is_last_fragment && is_last_nal));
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
pub fn packetize_nal_bytes(data: Bytes, is_last_nal: bool, mtu: usize) -> Vec<(Bytes, bool)> {
    let mut packets = Vec::new();
    packetize_nal_bytes_into(data, is_last_nal, mtu, &mut packets);
    packets
}

/// Packetize a NAL unit into one or more RTP payloads.
///
/// NAL units smaller than `mtu` are sent as a single packet.
/// Larger units are fragmented using FU-A (RFC 6184).
pub fn packetize_nal(data: Vec<u8>, is_last_nal: bool, mtu: usize) -> Vec<(Vec<u8>, bool)> {
    if data.is_empty() {
        return vec![];
    }
    if data.len() <= mtu {
        return vec![(data, is_last_nal)];
    }
    let max_chunk = mtu - 2;
    let payload_len = data.len() - 1;
    let num_fragments = payload_len.div_ceil(max_chunk);
    let mut contiguous = Vec::with_capacity(2 * num_fragments + payload_len);
    write_fua_fragments(&data, max_chunk, &mut contiguous);

    let mut packets = Vec::with_capacity(num_fragments);
    let mut pos = 0;
    let mut remaining = payload_len;
    while remaining > 0 {
        let chunk_len = remaining.min(max_chunk);
        let total = 2 + chunk_len;
        let is_last_fragment = remaining <= max_chunk;
        packets.push((
            contiguous[pos..pos + total].to_vec(),
            is_last_fragment && is_last_nal,
        ));
        pos += total;
        remaining -= chunk_len;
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
        assert!(
            packets.len() >= 2,
            "should be fragmented into {} packets",
            packets.len()
        );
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
        assert!(
            packets.len() > 8,
            "10KB NAL should produce many fragments: {}",
            packets.len()
        );

        // Reassemble: collect all FU-A payloads
        let mut reconstructed = Vec::new();
        for (i, (payload, _)) in packets.iter().enumerate() {
            assert!(
                payload.len() <= mtu,
                "fragment {} exceeds MTU: {}",
                i,
                payload.len()
            );
            let fu_indicator = payload[0];
            let fu_header = payload[1];
            // Verify FU-A indicator (NAL type 28 = 0x1c) with same NRI
            assert_eq!(fu_indicator & 0x1f, 28, "fragment {}: not FU-A", i);
            assert_eq!(
                fu_indicator & 0x60,
                nal_type & 0x60,
                "fragment {}: NRI mismatch",
                i
            );
            // Verify FU header
            let is_start = (fu_header & 0x80) != 0;
            let is_end = (fu_header & 0x40) != 0;
            assert_eq!(is_start, i == 0, "fragment {}: start bit", i);
            assert_eq!(is_end, i == packets.len() - 1, "fragment {}: end bit", i);
            assert_eq!(
                fu_header & 0x1f,
                nal_type & 0x1f,
                "fragment {}: NAL type",
                i
            );
            // Append payload (skipping 2-byte FU-A header)
            reconstructed.extend_from_slice(&payload[2..]);
        }

        // Reconstructed payload should match original (skip nal_type byte)
        assert_eq!(reconstructed, nal[1..], "reconstructed payload mismatch");

        // Last packet should carry is_last_nal flag
        assert!(
            packets.last().unwrap().1,
            "last fragment should have is_last=true"
        );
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

    fn avcc_nal(nal_type: u8, payload: &[u8]) -> Vec<u8> {
        let len = (1 + payload.len()) as u32;
        let mut out = len.to_be_bytes().to_vec();
        out.push(nal_type);
        out.extend_from_slice(payload);
        out
    }

    fn sample_parts(samples: Vec<MediaSample>) -> Vec<(Bytes, bool, u32)> {
        samples
            .into_iter()
            .map(|sample| match sample {
                MediaSample::Video(frame) => {
                    (frame.data, frame.is_last_packet, frame.rtp_timestamp)
                }
                MediaSample::Audio(_) => panic!("unexpected audio sample"),
            })
            .collect()
    }

    #[test]
    fn frame_samples_match_packetizer_and_preserve_zero_copy() {
        let sps = Bytes::from_static(&[0x67, 0x42, 0xC0, 0x1F]);
        let pps = Bytes::from_static(&[0x68, 0xCE, 0x38, 0x80]);
        let mut data = Vec::new();
        data.extend_from_slice(&avcc_nal(0x67, &[0xAA; 8]));
        data.extend_from_slice(&avcc_nal(0x68, &[0xBB; 4]));
        let idr_payload = vec![0xCC; 3000];
        data.extend_from_slice(&avcc_nal(0x65, &idr_payload));
        let data = Bytes::from(data);
        let sps_ptr = sps.as_ptr();

        let frame = H264Frame {
            data: data.clone(),
            is_keyframe: true,
            sps: Some(sps.clone()),
            pps: Some(pps.clone()),
        };
        let pool = BufferPool::default();
        let actual = sample_parts(FrameSamples::new(frame, 1234, &pool).collect());

        let mut expected = Vec::new();
        let idr = avcc_nal(0x65, &idr_payload);
        let idr_slice = data.slice(data.len() - idr.len() + 4..data.len());
        expected.extend(packetize_nal_bytes(sps, false, RTP_MTU));
        expected.extend(packetize_nal_bytes(pps, false, RTP_MTU));
        expected.extend(packetize_nal_bytes(idr_slice, true, RTP_MTU));

        assert_eq!(actual.len(), expected.len());
        for (i, ((payload, is_last, ts), (exp_payload, exp_last))) in
            actual.iter().zip(expected.iter()).enumerate()
        {
            assert_eq!(&payload[..], &exp_payload[..], "packet {i}");
            assert_eq!(is_last, exp_last, "packet {i}");
            assert_eq!(*ts, 1234);
        }
        // SPS still points at the original Bytes allocation (zero-copy).
        assert_eq!(actual[0].0.as_ptr(), sps_ptr);

        // Fragmented IDR packets share one contiguous pooled allocation.
        let frag_start = 2;
        let base = actual[frag_start].0.as_ptr() as usize;
        assert_eq!(actual[frag_start + 1].0.as_ptr() as usize, base + 1200);
    }

    #[test]
    fn fua_pool_reuses_buffers() {
        let pool = BufferPool::default();
        let mut pooled = pool.take(4096);
        let ptr = pooled.buf.as_ptr();
        pooled.buf.extend_from_slice(&[1, 2, 3]);
        drop(pooled);

        let reused = pool.take(2);
        assert_eq!(reused.buf.as_ptr(), ptr);
        assert!(reused.buf.is_empty());
        assert!(reused.buf.capacity() >= 4096);
    }

    #[test]
    fn fua_pool_retention_is_bounded() {
        let pool = BufferPool::default();
        let buffers: Vec<_> = (0..(FU_A_POOL_CAPACITY * 2))
            .map(|_| {
                let mut buf = pool.take(64);
                buf.buf.resize(64, 0xAB);
                buf
            })
            .collect();
        drop(buffers);
        assert_eq!(
            pool.free.lock().unwrap_or_else(|e| e.into_inner()).len(),
            FU_A_POOL_CAPACITY
        );
    }
}
