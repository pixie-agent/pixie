//! 远程办公 (remote office) — screen sharing + remote control built into Pixie.
//!
//! Protocol-compatible with p2p-screen v2; `~/projects/p2p-screen/PROTOCOL.md`
//! is the only contract. Split:
//!   * `srp.rs`       — SRP-6a pairing arithmetic (port of `src/shared/srp.js`).
//!   * `protocol.rs`  — wire-message validation (port of the used parts of `src/shared/protocol.js`).
//!   * `signal.rs`    — signaling WebSocket client (LAN + cloud), host side.
//!   * `room.rs`      — LAN signaling room state machine (port of `signaling/core.js`).
//!   * `host.rs`      — host session state machine: pairing, devices, routing glue.
//!   * `input.rs`     — input router (port of `src/main/input-router.js`): order,
//!     merge, rate limit, safe release.
//!   * `injector.rs`  — Swift injector helper process bridge (sidecar).
//!   * `capture.rs`   — macOS screen capture (ScreenCaptureKit; snapshot poll first).
//!   * `encoder.rs`   — H.264 encoding (VideoToolbox primary, openh264 fallback).
//!   * `webrtc.rs`    — PeerConnection plumbing: placeholder track → real screen,
//!     DTLS fingerprints for the channel binding.
//!   * `filex.rs`     — file transfer gateway (protocol 9.4, port of `filex-host.js`).
//!   * `clipboard.rs` — clipboard sharing (protocol 9.1/9.5).
//!   * `lan.rs`       — LAN signaling server + /pair, /view, /status HTTP endpoints.
//!   * `viewer.rs`    — controller side: embedded /view assets, bridge window, assets serving.
//!   * `commands.rs`  — Tauri commands exposed to the frontend.
//!
//! Everything here is cross-platform except `capture.rs`/`encoder.rs`' VideoToolbox
//! path and `injector.rs`' process spawn details, which are cfg-gated to macOS.

pub mod clipboard;
pub mod commands;
#[cfg(test)]
pub mod e2e;
pub mod encoder;
pub mod filex;
pub mod host;
pub mod injector;
pub mod input;
pub mod lan;
pub mod pairing;
pub mod protocol;
pub mod room;
pub mod signal;
pub mod signal_core;
pub mod srp;
pub mod view;
pub mod viewer;
pub mod webrtc;

#[cfg(target_os = "macos")]
pub mod capture;
#[cfg(target_os = "macos")]
pub mod vpx;
