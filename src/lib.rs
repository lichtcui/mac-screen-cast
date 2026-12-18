//! mac-screen-cast — library modules shared by the binary and benchmarks.
//!
//! The primary entrypoint is `src/main.rs` (binary). Keeping the H.264
//! parsing/packetization modules here lets the binary and criterion
//! benchmarks compile and test them once.

pub mod h264;
pub mod webrtc;

pub use h264::avcc_nal_units;
pub use webrtc::packetize_nal;
