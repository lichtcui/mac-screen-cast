use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use crate::webrtc::{self, WebRtcError, WebRtcHandle};

use crate::codec::CodecHub;

/// Immutable stream configuration shared with the HTTP thread.
#[derive(Clone)]
pub struct StreamInfo {
    pub fps: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub port: u16,
    pub ws_port: u16,
    pub window_name: String,
}

/// Errors from initializing shared runtime state.
#[derive(Debug)]
pub enum StateError {
    Runtime(String),
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StateError::Runtime(e) => write!(f, "Failed to create Tokio runtime for WebRTC: {e}"),
        }
    }
}

impl std::error::Error for StateError {}

/// Shared runtime state between the capture/encode pipeline, HTTP server,
/// WebCodecs server, and Ctrl+C handler.
///
/// Fields are private so every state transition (`offer_sdp`, `install_webrtc`,
/// `mark_signal_complete`, `refresh_webrtc`) stays inside one type and the
/// `wr_handle` / `wr_version` / `wr_connected` invariants cannot be broken by
/// callers.
pub struct SharedState {
    info: StreamInfo,
    stop: AtomicBool,
    ctrlc_count: AtomicBool,
    frame_count: AtomicU64,
    latest_latency: AtomicU64,
    ready: AtomicBool,
    wr_handle: RwLock<Option<WebRtcHandle>>,
    wr_version: AtomicU64,
    wr_connected: AtomicBool,
    webrtc_rt: tokio::runtime::Runtime,
    codec: Arc<CodecHub>,
}

impl SharedState {
    pub fn new(info: StreamInfo) -> Result<Self, StateError> {
        // WebRTC only needs a couple of async workers (ICE timers + RTP send
        // task). `Runtime::new()` would spawn one worker per CPU core.
        let webrtc_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| StateError::Runtime(e.to_string()))?;
        let codec = Arc::new(CodecHub::new(info.fps, info.out_w, info.out_h));
        Ok(Self {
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
        })
    }

    pub fn info(&self) -> &StreamInfo {
        &self.info
    }

    pub fn codec(&self) -> &Arc<CodecHub> {
        &self.codec
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Returns `true` when this is the second Ctrl+C (force-exit request).
    pub fn second_ctrlc(&self) -> bool {
        self.ctrlc_count.swap(true, Ordering::Relaxed)
    }

    pub fn next_frame_seq(&self) -> u64 {
        self.frame_count.fetch_add(1, Ordering::Relaxed)
    }

    pub fn frame_count(&self) -> u64 {
        self.frame_count.load(Ordering::Relaxed)
    }

    pub fn set_latency_ms(&self, ms: u64) {
        self.latest_latency.store(ms, Ordering::Relaxed);
    }

    pub fn latency_ms(&self) -> u64 {
        self.latest_latency.load(Ordering::Relaxed)
    }

    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Return the SDP offer, creating a fresh WebRTC session on first use or
    /// after a previous session was signalled (page refresh).
    pub fn offer_sdp(&self) -> Option<String> {
        let was_connected = self.wr_connected.swap(false, Ordering::AcqRel);
        let missing = rw_read(&self.wr_handle).is_none();
        if was_connected || missing {
            let old = rw_write(&self.wr_handle).take();
            if let Some(old) = old {
                old.close();
            }
            match self.install_webrtc() {
                Ok(()) if was_connected => eprintln!("\n  WebRTC offer recreated for refresh"),
                Ok(()) => eprintln!("\n  WebRTC offer ready"),
                Err(e) => eprintln!("\n  WebRTC init failed: {}", e),
            }
        }
        rw_read(&self.wr_handle).as_ref().map(|wr| wr.offer.clone())
    }

    pub fn webrtc_handle(&self) -> Option<WebRtcHandle> {
        rw_read(&self.wr_handle).clone()
    }

    pub fn mark_signal_complete(&self) {
        self.wr_connected.store(true, Ordering::Relaxed);
    }

    /// Refresh the pipeline's cached handle when the session version changed.
    pub fn refresh_webrtc(&self, cached: &mut Option<WebRtcHandle>, seen_version: &mut u64) {
        let version = self.wr_version.load(Ordering::Acquire);
        if version != *seen_version {
            *cached = rw_read(&self.wr_handle).clone();
            *seen_version = version;
        }
    }

    /// Build a new WebRTC session, install it, and notify the pipeline.
    ///
    /// The version is bumped on failure too so the pipeline drops any cached
    /// handle that was already removed/closed by the HTTP thread.
    fn install_webrtc(&self) -> Result<(), WebRtcError> {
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
