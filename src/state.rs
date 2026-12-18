use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use mac_screen_cast::webrtc;

use crate::codec::CodecHub;

/// Immutable stream configuration shared with the HTTP thread.
#[derive(Clone)]
pub(crate) struct StreamInfo {
    pub fps: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub port: u16,
    pub ws_port: u16,
    pub window_name: String,
}

/// Shared runtime state between the capture/encode pipeline, HTTP server,
/// WebCodecs server, and Ctrl+C handler.
pub(crate) struct SharedState {
    pub info: StreamInfo,
    pub stop: AtomicBool,
    pub ctrlc_count: AtomicBool,
    pub frame_count: AtomicU64,
    pub latest_latency: AtomicU64,
    pub ready: AtomicBool,
    pub wr_handle: RwLock<Option<webrtc::WebRtcHandle>>,
    pub wr_version: AtomicU64,
    pub wr_connected: AtomicBool,
    pub webrtc_rt: tokio::runtime::Runtime,
    pub codec: Arc<CodecHub>,
}

impl SharedState {
    pub fn new(info: StreamInfo) -> Self {
        // WebRTC only needs a couple of async workers (ICE timers + RTP send
        // task). `Runtime::new()` would spawn one worker per CPU core.
        let webrtc_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("Failed to create Tokio runtime for WebRTC");
        let codec = Arc::new(CodecHub::new(info.fps, info.out_w, info.out_h));
        Self {
            info,
            stop: AtomicBool::new(false),
            ctrlc_count: AtomicBool::new(false),
            frame_count: AtomicU64::new(0),
            latest_latency: AtomicU64::new(0),
            ready: AtomicBool::new(false),
            wr_handle: RwLock::new(None),
            wr_version: AtomicU64::new(0),
            wr_connected: AtomicBool::new(false),
            webrtc_rt,
            codec,
        }
    }

    /// Build a new WebRTC session, install it, and notify the pipeline.
    ///
    /// The version is bumped on failure too so the pipeline drops any cached
    /// handle that was already removed/closed by the HTTP thread.
    pub fn install_webrtc(&self) -> Result<(), String> {
        match webrtc::WebRtcHandle::new(
            self.webrtc_rt.handle().clone(),
            self.info.fps,
            self.info.out_w,
            self.info.out_h,
        ) {
            Ok(handle) => {
                *rw_write(&self.wr_handle) = Some(handle);
                self.wr_version.fetch_add(1, Ordering::Release);
                Ok(())
            }
            Err(e) => {
                *rw_write(&self.wr_handle) = None;
                self.wr_version.fetch_add(1, Ordering::Release);
                Err(e)
            }
        }
    }
}

// ── RwLock helpers (recover from poisoned locks) ──

pub(crate) fn rw_read<'a, T>(rw: &'a RwLock<T>) -> std::sync::RwLockReadGuard<'a, T> {
    rw.read().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn rw_write<'a, T>(rw: &'a RwLock<T>) -> std::sync::RwLockWriteGuard<'a, T> {
    rw.write().unwrap_or_else(|e| e.into_inner())
}
