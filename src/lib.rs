//! mac-screen-cast — library modules shared by the binary, benchmarks, and
//! integration tests.
//!
//! The binary entrypoint is `src/main.rs`; putting the pipeline modules here
//! lets tests exercise the HTTP/WebCodecs/TLS stack without Screen Recording
//! permission.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod codec;
pub mod h264;
pub mod server;
pub mod state;
pub mod tls;
pub mod update_checker;
pub mod webrtc;

pub use h264::avcc_nal_units;
pub use webrtc::packetize_nal;
