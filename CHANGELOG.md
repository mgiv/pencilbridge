# Changelog

All notable changes to PencilBridge are documented here.

## [Unreleased]

### Added

- **Linux / X11 backend** (XWayland supported): display enumeration through RandR 1.5
  (fallback to the X screen root), screen capture through X11 `GetImage` with
  TrueColor conversion to BGRA, and mouse input through the XTest extension.
  Native Wayland capture/input is not implemented yet.
- **Cross-platform project structure**: platform backends split into
  `capture_*.rs`, `monitors_*.rs` and `input_*.rs` with `*_unsupported.rs`
  fallbacks; target-specific dependencies in `Cargo.toml`.
- Open-source project scaffolding: MIT license, contributing guide, code of
  conduct, security policy, agent/contributor guide (`AGENTS.md`), protocol and
  platform docs, GitHub issue/PR templates and a Windows+Linux CI workflow.
- Linux desktop-entry installer script (`scripts/install-linux-desktop.sh`).
- Portable headless live benchmark memory reporting on Linux (`/proc/self/status`).

### Fixed

- Forced-capture/keyframe requests are consumed only after a frame is actually
  captured, so a busy capture pool or failed blit cannot lose a wake frame.
- Rapid complete frames (Full/band) are paced to at most ~33 fps while tile
  updates keep the 60 fps pen cadence.

## [0.1.0] - 2026-12-18

### Added

- Initial Windows release: Rune desktop app with tray, Start Menu helper,
  single-instance, embedded iPad PWA, six-character pairing, LAN WebSocket
  streaming, pen-prioritised foveated tile streaming (PPTD), SendInput mouse
  injection, QR pairing, idle sleep with 10 s heartbeats and custom icons.

### Performance and quality

- Hard 1080p ceiling (Saver 1024×576, Balanced 1440×810, Crisp ≤1920×1080).
- Replaced the pure-Rust JPEG encoder with TurboJPEG (libjpeg-turbo SIMD) at
  higher quality and 4:4:4 chroma; complete frames split into four parallel
  horizontal JPEG bands for `v=2` clients (`PACKET_BAND`, type 3).
- Pooled top-down DIB capture with direct `BitBlt` writes and a fixed
  `ChangeMap` (no `GetDIBits` copy, no per-frame allocation in the native hot
  path); reused resize/JPEG buffers; zero-copy `bytes::Bytes` broadcast ring.
- Preview runs at 5 Hz only while the window is visible; hidden windows with no
  client park capture; idle sleep trims the working set.
- Measured on Ryzen 5 5600: single-frame JPEG encode 2.57× faster at 1440×810
  (9.69 → 3.77 ms, 34.68 → 41.55 dB PSNR) and 2.63× at 1080p (17.54 → 6.66 ms,
  34.71 → 43.01 dB PSNR); 1080p banded full-frame pipeline 9.49 → 3.60 ms on a
  synthetic desktop. 1080p streaming around 23 MB private / 42 MB working set
  on Windows, dropping to ~0.6 MB working set after idle sleep.
