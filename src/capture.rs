use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use screencapturekit::prelude::*;
use screencapturekit::screenshot_manager::SCScreenshotManager;

/// Number of consecutive blank frames before falling back to `SCScreenshotManager`.
const BLANK_PROBE_FRAMES: u32 = 3;

/// Maximum time to wait for the first usable `SCStream` frame before falling back.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

const PROBE_STATUS_PROBING: u8 = 0;
const PROBE_STATUS_STREAMING: u8 = 1;
const PROBE_STATUS_STOPPED: u8 = 2;

/// Coordinates the initial `SCStream` probe.
///
/// macOS 26's `SCStream` with `desktopIndependentWindow` returns nil/blank
/// pixel buffers for certain native-app windows (e.g. Ghostty, Clash Verge).
/// We start `SCStream` first for its persistent, low-overhead capture path and
/// validate the initial frames. If they are blank/invalid (or never arrive),
/// capture falls back to `SCScreenshotManager` polling.
struct ProbeState {
    status: AtomicU8,
    blank_frames: AtomicU32,
}

impl ProbeState {
    fn new() -> Self {
        Self {
            status: AtomicU8::new(PROBE_STATUS_PROBING),
            blank_frames: AtomicU32::new(0),
        }
    }

    fn status(&self) -> u8 {
        self.status.load(Ordering::Acquire)
    }

    fn stop(&self) {
        self.status.store(PROBE_STATUS_STOPPED, Ordering::Release);
    }

    /// Record a probed frame. Returns `true` when the frame should be forwarded
    /// to the user handler (i.e. the stream has been confirmed usable).
    fn on_probe_frame(&self, blank: bool) -> bool {
        if blank {
            let count = self.blank_frames.fetch_add(1, Ordering::AcqRel) + 1;
            if count >= BLANK_PROBE_FRAMES {
                let _ = self.status.compare_exchange(
                    PROBE_STATUS_PROBING,
                    PROBE_STATUS_STOPPED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            false
        } else {
            match self.status.compare_exchange(
                PROBE_STATUS_PROBING,
                PROBE_STATUS_STREAMING,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => true,
                // Another callback may have already confirmed the stream.
                Err(PROBE_STATUS_STREAMING) => true,
                Err(_) => false,
            }
        }
    }
}

/// Returns `true` if the sample has no usable image or the entire pixel area is
/// blank (nil surface, missing image buffer, or all RGB channels zero). Stride
/// padding bytes are ignored.
fn sample_is_blank(sample: &CMSampleBuffer) -> bool {
    let Some(pixel_buffer) = sample.pixel_buffer() else {
        return true;
    };
    let Some(surface) = pixel_buffer.io_surface() else {
        return true;
    };
    let Ok(guard) = surface.lock_read_only() else {
        return true;
    };
    let Some(bytes) = locked_surface_bytes(&guard) else {
        return true;
    };
    surface_bytes_are_blank(bytes, guard.width(), guard.height(), guard.bytes_per_row())
}

#[allow(unsafe_code)]
fn locked_surface_bytes<'a>(
    guard: &'a apple_cf::iosurface::IOSurfaceLockGuard<'_>,
) -> Option<&'a [u8]> {
    // SAFETY: `guard` keeps the surface read-only locked for the duration of
    // the borrow, the allocation cannot be remapped while locked, and the
    // returned slice does not outlive `guard`.
    unsafe { guard.as_slice() }
}

fn surface_bytes_are_blank(
    bytes: &[u8],
    width: usize,
    height: usize,
    bytes_per_row: usize,
) -> bool {
    if width == 0 || height == 0 {
        return true;
    }
    let Some(row_bytes) = width.checked_mul(4) else {
        return true;
    };
    if bytes_per_row < row_bytes {
        return true;
    }
    let Some(total) = height.checked_mul(bytes_per_row) else {
        return true;
    };
    if bytes.len() < total {
        return true;
    }
    for y in 0..height {
        let start = y * bytes_per_row;
        let row = &bytes[start..start + row_bytes];
        let pixels = row.as_chunks::<4>().0;
        for px in pixels {
            if (px[0] | px[1] | px[2]) != 0 {
                return false;
            }
        }
    }
    true
}

fn invoke_handler<H>(handler: &Mutex<H>, sample: CMSampleBuffer, output_type: SCStreamOutputType)
where
    H: FnMut(CMSampleBuffer, SCStreamOutputType),
{
    let mut handler = handler.lock().unwrap_or_else(|e| e.into_inner());
    handler(sample, output_type);
}

/// Polling fallback using `SCScreenshotManager`.
fn run_screenshot_polling<H>(
    filter: &SCContentFilter,
    config: &SCStreamConfiguration,
    fps: u32,
    stop: &AtomicBool,
    handler: &Mutex<H>,
) where
    H: FnMut(CMSampleBuffer, SCStreamOutputType) + Send + 'static,
{
    let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
    let mut next_frame = Instant::now();
    let mut last_error_log = Instant::now();
    const CAPTURE_ERROR_THROTTLE: Duration = Duration::from_secs(5);

    while !stop.load(Ordering::Relaxed) {
        match SCScreenshotManager::capture_sample_buffer(filter, config) {
            Ok(sample) => {
                invoke_handler(handler, sample, SCStreamOutputType::Screen);
            }
            Err(e) => {
                let now = Instant::now();
                if now - last_error_log >= CAPTURE_ERROR_THROTTLE {
                    eprintln!("  Screenshot capture error: {}", e);
                    last_error_log = now;
                }
            }
        }
        // Drift-compensated frame timing:
        // targets `interval` between frames, resets if we fall behind
        // (e.g. a slow screenshot). This avoids accumulating delay.
        next_frame += interval;
        let now = Instant::now();
        if next_frame > now {
            spin_sleep::sleep(next_frame - now);
        } else {
            next_frame = now;
        }
    }
}

fn run_capture_supervisor<H>(
    filter: SCContentFilter,
    config: SCStreamConfiguration,
    fps: u32,
    stop: Arc<AtomicBool>,
    handler: Arc<Mutex<H>>,
) where
    H: FnMut(CMSampleBuffer, SCStreamOutputType) + Send + 'static,
{
    let probe = Arc::new(ProbeState::new());
    let probe_cb = Arc::clone(&probe);
    let handler_cb = Arc::clone(&handler);

    let mut stream = match SCStream::new(&filter, &config) {
        Ok(stream) => stream,
        Err(e) => {
            eprintln!("  SCStream init failed: {e} — falling back to SCScreenshotManager polling");
            run_screenshot_polling(&filter, &config, fps, &stop, handler.as_ref());
            return;
        }
    };
    if let Err(e) = stream.add_output_handler(
        move |sample: CMSampleBuffer, output_type: SCStreamOutputType| match probe_cb.status() {
            PROBE_STATUS_STREAMING => {
                invoke_handler(&handler_cb, sample, output_type);
            }
            PROBE_STATUS_PROBING => {
                let blank = sample_is_blank(&sample);
                if probe_cb.on_probe_frame(blank) {
                    invoke_handler(&handler_cb, sample, output_type);
                }
            }
            _ => {}
        },
        SCStreamOutputType::Screen,
    ) {
        eprintln!(
            "  SCStream output handler registration failed: {e} — falling back to SCScreenshotManager polling"
        );
        drop(stream);
        run_screenshot_polling(&filter, &config, fps, &stop, handler.as_ref());
        return;
    }

    if let Err(e) = stream.start_capture() {
        eprintln!("  SCStream start failed: {e} — falling back to SCScreenshotManager polling");
        drop(stream);
        run_screenshot_polling(&filter, &config, fps, &stop, handler.as_ref());
        return;
    }

    let deadline = Instant::now() + PROBE_TIMEOUT;
    let active = loop {
        if stop.load(Ordering::Relaxed) {
            probe.stop();
            let _ = stream.stop_capture();
            drop(stream);
            return;
        }
        match probe.status() {
            PROBE_STATUS_STREAMING => break true,
            PROBE_STATUS_STOPPED => break false,
            _ => {}
        }
        if Instant::now() >= deadline {
            let _ = probe.status.compare_exchange(
                PROBE_STATUS_PROBING,
                PROBE_STATUS_STOPPED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            break probe.status() == PROBE_STATUS_STREAMING;
        }
        thread::sleep(Duration::from_millis(2));
    };

    if active {
        // Persistent SCStream is delivering frames; stay alive to own the
        // stream and stop it cleanly on shutdown.
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(20));
        }
        probe.stop();
        let _ = stream.stop_capture();
        drop(stream);
        return;
    }

    probe.stop();
    let blank_frames = probe.blank_frames.load(Ordering::Relaxed);
    let _ = stream.stop_capture();
    drop(stream);

    if stop.load(Ordering::Relaxed) {
        return;
    }
    if blank_frames >= BLANK_PROBE_FRAMES {
        eprintln!("  SCStream returned blank frames — falling back to SCScreenshotManager polling");
    } else {
        eprintln!(
            "  SCStream produced no usable frames — falling back to SCScreenshotManager polling"
        );
    }
    run_screenshot_polling(&filter, &config, fps, &stop, handler.as_ref());
}

/// Window capture session using a persistent `SCStream` when healthy,
/// falling back to `SCScreenshotManager` polling for windows affected by the
/// macOS 26 `desktopIndependentWindow` blank-buffer issue.
pub struct CaptureSession {
    stop: Arc<AtomicBool>,
    join_handle: Option<thread::JoinHandle<()>>,
}

impl CaptureSession {
    pub fn new<H>(
        filter: SCContentFilter,
        output_width: u32,
        output_height: u32,
        fps: u32,
        handler: H,
    ) -> Self
    where
        H: FnMut(CMSampleBuffer, SCStreamOutputType) + Send + 'static,
    {
        let config = SCStreamConfiguration::new()
            .with_width(output_width)
            .with_height(output_height)
            .with_pixel_format(PixelFormat::BGRA)
            .with_shows_cursor(false)
            .with_fps(fps);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handler = Arc::new(Mutex::new(handler));

        let join_handle = thread::spawn(move || {
            run_capture_supervisor(filter, config, fps, stop_c, handler);
        });

        CaptureSession {
            stop,
            join_handle: Some(join_handle),
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_surface_all_zero() {
        assert!(surface_bytes_are_blank(&vec![0u8; 16 * 4 * 4], 4, 4, 16));
    }

    #[test]
    fn blank_surface_opaque_black() {
        let mut data = vec![0u8; 4 * 4 * 4];
        for px in data.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        assert!(surface_bytes_are_blank(&data, 4, 4, 16));
    }

    #[test]
    fn non_blank_surface_any_rgb_pixel() {
        let mut data = vec![0u8; 4 * 4 * 4];
        data[(2 * 16) + 2 * 4 + 1] = 1;
        assert!(!surface_bytes_are_blank(&data, 4, 4, 16));
    }

    #[test]
    fn blank_surface_ignores_row_padding() {
        // 2x2 image, 4 bytes per pixel, with padded rows (stride 16).
        let mut data = vec![0u8; 2 * 16];
        data[9] = 0xFF; // padding after first row
        assert!(surface_bytes_are_blank(&data, 2, 2, 16));
    }

    #[test]
    fn invalid_or_short_surfaces_are_blank() {
        assert!(surface_bytes_are_blank(&[], 0, 0, 0));
        assert!(surface_bytes_are_blank(&[0u8; 8], 4, 4, 16));
        assert!(surface_bytes_are_blank(&[0u8; 64], 4, 4, 8));
    }

    #[test]
    fn probe_confirms_on_first_non_blank() {
        let probe = ProbeState::new();
        assert!(probe.on_probe_frame(false));
        assert_eq!(probe.status(), PROBE_STATUS_STREAMING);
    }

    #[test]
    fn probe_aborts_after_blank_threshold() {
        let probe = ProbeState::new();
        for _ in 0..BLANK_PROBE_FRAMES - 1 {
            assert!(!probe.on_probe_frame(true));
            assert_eq!(probe.status(), PROBE_STATUS_PROBING);
        }
        assert!(!probe.on_probe_frame(true));
        assert_eq!(probe.status(), PROBE_STATUS_STOPPED);
        // Frames arriving after abort are still dropped.
        assert!(!probe.on_probe_frame(false));
    }

    #[test]
    fn probe_ignores_frames_after_explicit_stop() {
        let probe = ProbeState::new();
        probe.stop();
        assert!(!probe.on_probe_frame(false));
        assert_eq!(probe.status(), PROBE_STATUS_STOPPED);
    }
}
