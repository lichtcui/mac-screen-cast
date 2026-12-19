use std::ffi::c_void;
use std::fmt;

use bytes::Bytes;
use videotoolbox::compression::{CompressionSession, EncodedFrame, ProfileLevel};
use videotoolbox::ffi::CMTime;
use videotoolbox::session::Codec;

/// Errors from VideoToolbox encoder setup or frame encoding.
#[derive(Debug)]
pub enum EncodeError {
    Init(String),
    Encode(String),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::Init(e) => write!(f, "CompressionSession init failed: {e}"),
            EncodeError::Encode(e) => write!(f, "VT encode failed: {e}"),
        }
    }
}

impl std::error::Error for EncodeError {}

/// An encoded H.264 frame in AVCC format.
///
/// AVCC format uses 4-byte big-endian length prefixes before each NAL unit
/// (as opposed to Annex B's start code `0x00000001`). This is the native
/// output format of VideoToolbox on macOS.
///
/// Frame data and parameter sets use `Bytes` so downstream packetization can
/// slice them zero-copy instead of reallocating each NAL unit.
pub struct H264Frame {
    /// Compressed frame data: AVCC-format bytes
    pub data: Bytes,
    /// `true` if this is an IDR (key) frame
    pub is_keyframe: bool,
    /// Sequence parameter set (present on keyframes only)
    pub sps: Option<Bytes>,
    /// Picture parameter set (present on keyframes only)
    pub pps: Option<Bytes>,
}

pub struct VtEncoder {
    session: CompressionSession,
}

// SAFETY: VideoToolbox CompressionSession handles (`VTCompressionSessionRef`) are
// documented as thread-safe by Apple. All internal state is protected by the
// framework. This is safe even though `CompressionSession` doesn't implement
// `Send`/`Sync` itself.
#[allow(unsafe_code)] // SAFETY: VTCompressionSession handles are documented thread-safe.
unsafe impl Send for VtEncoder {}
#[allow(unsafe_code)] // SAFETY: see above.
unsafe impl Sync for VtEncoder {}

// Compile-time guard: if VtEncoder's fields ever change to include a non-Send/Sync
// type, this assertion will catch it before any threaded usage breaks at runtime.
static_assertions::assert_impl_all!(VtEncoder: Send, Sync);

extern "C" {
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        desc: *mut c_void,
        idx: usize,
        ptr_out: *mut *const u8,
        size_out: *mut usize,
        count_out: *mut usize,
        nal_len_out: *mut i32,
    ) -> i32;
}

impl VtEncoder {
    pub fn new(width: u32, height: u32, fps: u32) -> Result<Self, EncodeError> {
        // Bitrate heuristic: 0.07 bits per pixel per frame ≈ bpp * w * h * fps.
        // 0.07 bpp is a conservative sweet spot for screen content (code UI/text)
        // at 720p–1080p — sharp enough for readable text, no visible banding.
        // Clamped to [500 Kbps, 10 Mbps] to avoid crippling low-res captures
        // or wasting bandwidth on very high-resolution displays.
        //
        // | Resolution | @30fps | @60fps |
        // |------------|--------|--------|
        // | 1280x720   | ~2 Mb  | ~4 Mb  |
        // | 1920x1080  | ~4 Mb  | ~8 Mb  |
        let bitrate = ((width * height * fps * 7) / 100).clamp(500_000, 10_000_000);
        let build = |profile: Option<ProfileLevel>| {
            let mut builder = CompressionSession::builder(width as i32, height as i32, Codec::H264)
                .with_real_time(true)
                .with_allow_frame_reordering(false)
                .with_expected_frame_rate(fps as f64)
                .with_max_keyframe_interval((fps * 2) as i32)
                .with_average_bit_rate(bitrate as i32);
            if let Some(profile) = profile {
                builder = builder.with_profile_level(profile);
            }
            builder.build()
        };

        // Some hardware encoders (notably Intel GPUs on newer macOS) reject
        // Constrained Baseline Auto Level for small windows. Fall back to
        // regular Baseline and then to the encoder default.
        let session = build(Some(ProfileLevel::H264ConstrainedBaselineAutoLevel))
            .or_else(|_| build(Some(ProfileLevel::H264BaselineAutoLevel)))
            .or_else(|_| build(None))
            .map_err(|e| EncodeError::Init(e.to_string()))?;
        Ok(VtEncoder { session })
    }

    /// Encode an IOSurface into an H.264 frame.
    ///
    /// Blocks until VideoToolbox returns the compressed frame.
    /// Keyframes (IDR) include extracted SPS/PPS parameter sets.
    ///
    /// # Arguments
    /// * `surface` — GPU-resident pixel buffer (zero-copy, no CPU readback)
    /// * `frame_num` — sequence number, used as PTS (presentation timestamp)
    /// * `fps` — timescale for `frame_num` (e.g. 30 → pts = frame_num/30)
    ///
    /// # Returns
    /// `H264Frame` with AVCC-format data (4-byte length prefix per NAL unit),
    /// plus SPS/PPS on keyframes.
    pub fn encode(
        &self,
        surface: &apple_cf::iosurface::IOSurface,
        frame_num: u64,
        fps: i32,
    ) -> Result<H264Frame, EncodeError> {
        let encoded = self
            .session
            .encode(surface, CMTime::new(frame_num as i64, fps))
            .map_err(|e| EncodeError::Encode(e.to_string()))?;

        let is_keyframe = (encoded.info_flags & 1) != 0;

        let params = if is_keyframe {
            extract_sps_pps(&encoded)
        } else {
            ParamSets {
                sps: None,
                pps: None,
            }
        };

        Ok(H264Frame {
            data: Bytes::from(encoded.data),
            is_keyframe,
            sps: params.sps,
            pps: params.pps,
        })
    }
}

/// SPS (Sequence Parameter Set) and PPS (Picture Parameter Set) extracted
/// from a VideoToolbox keyframe's format description.
struct ParamSets {
    sps: Option<Bytes>,
    pps: Option<Bytes>,
}

#[allow(unsafe_code)] // SAFETY: documented FFI reads within CMSampleBuffer lifetime.
fn extract_sps_pps(encoded: &EncodedFrame) -> ParamSets {
    let sb = match encoded.cm_sample_buffer() {
        Some(sb) => sb,
        None => {
            return ParamSets {
                sps: None,
                pps: None,
            }
        }
    };

    // SAFETY: CMSampleBufferGetFormatDescription is a CoreMedia C API.
    // `sb` is a valid CMSampleBuffer from the encoder output (checked above).
    let fmt_desc: *mut c_void =
        unsafe { videotoolbox::ffi::CMSampleBufferGetFormatDescription(sb.as_ptr().cast()) }
            as *mut c_void;
    if fmt_desc.is_null() {
        return ParamSets {
            sps: None,
            pps: None,
        };
    }

    // SAFETY: This FFI reads SPS/PPS parameter sets from a CoreMedia format
    // description under the same object lifetime that the buffer is valid.
    // The returned pointers point into the format description's stable backing
    // memory and are safe to dereference within this scope.
    unsafe {
        let mut sps_ptr: *const u8 = std::ptr::null();
        let mut sps_size: usize = 0;
        let mut param_count: usize = 0;
        let mut _nal_len: i32 = 0;

        let mut sps = None;
        let mut pps = None;

        if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            fmt_desc,
            0,
            &mut sps_ptr,
            &mut sps_size,
            &mut param_count,
            &mut _nal_len,
        ) == 0
            && !sps_ptr.is_null()
        {
            sps = Some(Bytes::copy_from_slice(std::slice::from_raw_parts(
                sps_ptr, sps_size,
            )));
        }

        if param_count > 1 {
            let mut pps_ptr: *const u8 = std::ptr::null();
            let mut pps_size: usize = 0;
            let mut _pc: usize = 0;
            if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt_desc,
                1,
                &mut pps_ptr,
                &mut pps_size,
                &mut _pc,
                &mut _nal_len,
            ) == 0
                && !pps_ptr.is_null()
            {
                pps = Some(Bytes::copy_from_slice(std::slice::from_raw_parts(
                    pps_ptr, pps_size,
                )));
            }
        }

        ParamSets { sps, pps }
    }
}

#[cfg(test)]
fn scan_for_idr(data: &[u8]) -> bool {
    let mut pos = 0;
    while pos + 5 <= data.len() {
        let nal_sz =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        if nal_sz == 0 || pos + 4 + nal_sz > data.len() {
            break;
        }
        if (data[pos + 4] & 0x1f) == 5 {
            return true;
        }
        pos += 4 + nal_sz;
    }
    false
}

/// Iterator over AVCC-format data, yielding `(nal_range, is_last_nal)` without
/// copying each NAL unit. Stops at the first malformed length prefix.
pub struct AvccNalRanges<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> AvccNalRanges<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
}

/// Parse the next AVCC length-prefixed NAL unit starting at `*pos`.
///
/// Returns `(nal_range, is_last_nal)` and advances `*pos`. Stops at the first
/// malformed length prefix (empty, truncated, or overflowing).
pub fn next_avcc_nal_range(data: &[u8], pos: &mut usize) -> Option<(std::ops::Range<usize>, bool)> {
    if data.len().saturating_sub(*pos) < 4 {
        return None;
    }
    let nal_size =
        u32::from_be_bytes([data[*pos], data[*pos + 1], data[*pos + 2], data[*pos + 3]]) as usize;
    let start = *pos + 4;
    let Some(end) = start.checked_add(nal_size) else {
        *pos = data.len();
        return None;
    };
    if nal_size == 0 || end > data.len() {
        *pos = data.len();
        return None;
    }
    let is_last = end >= data.len();
    *pos = end;
    Some((start..end, is_last))
}

impl<'a> Iterator for AvccNalRanges<'a> {
    type Item = (std::ops::Range<usize>, bool);

    fn next(&mut self) -> Option<Self::Item> {
        next_avcc_nal_range(self.data, &mut self.pos)
    }
}

/// Parse AVCC-format data into owned NAL units (4-byte length prefix per NAL).
/// Returns `Vec` of `(nal_unit_data, is_last)` pairs.
pub fn avcc_nal_units(data: &[u8]) -> Vec<(Vec<u8>, bool)> {
    AvccNalRanges::new(data)
        .map(|(range, is_last)| (data[range].to_vec(), is_last))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn avcc(nal_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut nal: Vec<u8> = Vec::with_capacity(1 + payload.len());
        nal.push(nal_type);
        nal.extend_from_slice(payload);
        let len = (nal.len() as u32).to_be_bytes();
        [len.as_slice(), &nal].concat()
    }

    #[test]
    fn avcc_nal_units_empty() {
        assert!(avcc_nal_units(&[]).is_empty());
    }

    #[test]
    fn avcc_nal_units_single() {
        let data = avcc(0x41, &[1, 2, 3, 4]);
        let units = avcc_nal_units(&data);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].0, &[0x41, 1, 2, 3, 4]);
        assert!(units[0].1);
    }

    #[test]
    fn avcc_nal_units_multiple() {
        let n1 = avcc(0x41, &[1, 2]);
        let n2 = avcc(0x41, &[3, 4, 5]);
        let data = [n1.as_slice(), n2.as_slice()].concat();
        let units = avcc_nal_units(&data);
        assert_eq!(units.len(), 2);
        assert!(!units[0].1);
        assert_eq!(units[0].0, &[0x41, 1, 2]);
        assert!(units[1].1);
        assert_eq!(units[1].0, &[0x41, 3, 4, 5]);
    }

    #[test]
    fn avcc_nal_units_truncated() {
        let data = [0x00, 0x00, 0x00, 0x0A, 0x41, 0x01, 0x02];
        assert!(avcc_nal_units(&data).is_empty());
    }

    #[test]
    fn avcc_nal_units_zero_length() {
        // Zero-length NAL at the end should stop parsing
        let data = [
            0x00, 0x00, 0x00, 0x05, 0x41, 0x01, 0x02, 0x03, 0x04, 0x00, 0x00, 0x00, 0x00,
        ];
        let units = avcc_nal_units(&data);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].0, &[0x41, 0x01, 0x02, 0x03, 0x04]);
    }

    #[test]
    fn avcc_nal_units_zero_length_mid() {
        // Zero-length NAL in the middle should stop parsing
        let n1 = avcc(0x41, &[1, 2, 3]);
        let zero = [0x00, 0x00, 0x00, 0x00];
        let n2 = avcc(0x41, &[4, 5, 6]);
        let data = [n1.as_slice(), zero.as_slice(), n2.as_slice()].concat();
        let units = avcc_nal_units(&data);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].0, &[0x41, 1, 2, 3]);
    }

    #[test]
    fn scan_for_idr_true() {
        let data = avcc(0x65, &[0x88, 0x84]);
        assert!(scan_for_idr(&data));
    }

    #[test]
    fn scan_for_idr_false() {
        let data = avcc(0x41, &[1, 2, 3, 4]);
        assert!(!scan_for_idr(&data));
    }

    #[test]
    fn scan_for_idr_among_multiple() {
        let n1 = avcc(0x41, &[1, 2]);
        let n2 = avcc(0x65, &[0x88]);
        let data = [n1.as_slice(), n2.as_slice()].concat();
        assert!(scan_for_idr(&data));
    }

    #[test]
    fn scan_for_idr_early_exit() {
        let n1 = avcc(0x65, &[0x88]);
        let n2 = avcc(0x41, &[1, 2, 3]);
        let data = [n1.as_slice(), n2.as_slice()].concat();
        assert!(scan_for_idr(&data));
    }

    #[test]
    fn scan_for_idr_empty() {
        assert!(!scan_for_idr(&[]));
    }
}
