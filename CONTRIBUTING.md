# Contributing to PencilBridge

Thanks for helping improve PencilBridge! Issues, bug reports and pull requests are welcome.

## Reporting bugs / requesting features

- Search existing issues first.
- For bugs, include your OS and version, desktop session (Windows version, or Linux X11/XWayland/Wayland and compositor), display setup, PencilBridge version/commit, what you expected, what happened, and relevant logs from the console.
- For security issues do **not** open a public issue — see [SECURITY.md](SECURITY.md).
- This project follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## Development setup

Requirements:

- Rust **1.99.1** (pinned by `rust-toolchain.toml`; rustup installs it automatically).
- CMake and **NASM** (TurboJPEG SIMD build).
- **Windows:** Visual Studio C++ build tools (rustup prompts for them) and NASM on `PATH` (`winget install NASM.NASM` or `choco install nasm`).
- **Linux (X11/XWayland):** Debian/Ubuntu example packages:

```bash
sudo apt-get install -y build-essential cmake nasm pkg-config \
  libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libx11-dev libxcb1-dev \
  libxcursor-dev libxi-dev libxrandr-dev libxinerama-dev libgl1-mesa-dev libegl1-mesa-dev \
  xvfb x11-utils x11-xserver-utils
```

Build and test:

```bash
cargo test --locked
cargo build --release --locked --bin pencilbridge
node --check web/app.js
```

Linux X11 integration tests are opt-in and must only run against an isolated X server (they move the XTest pointer):

```bash
xvfb-run -a env PENCILBRIDGE_X11_TESTS=1 cargo test --locked
```

Headless benchmarks and UI snapshots (no window focus/cursor movement):

```bash
cargo run --release --example bench_pipeline
cargo run --release --example bench_live -- crisp 3
cargo run -- --snap target/ui.png --scene crisp
```

### Developing on Windows with WSL2 for the Linux backend

The Linux backend builds and tests in WSL2. For speed keep build output on the ext4 filesystem:

```bash
CARGO_TARGET_DIR=$HOME/pb-target cargo test --locked
# WSLg mounts /tmp/.X11-unix read-only, so run Xvfb over loopback TCP:
Xvfb :99 -screen 0 1280x720x24 -listen tcp -ac &
DISPLAY=127.0.0.1:99 PENCILBRIDGE_X11_TESTS=1 CARGO_TARGET_DIR=$HOME/pb-target cargo test --locked
```

## Pull requests

- Keep changes focused and describe the motivation, platform tested, and commands run.
- Preserve wire compatibility: see [docs/PROTOCOL.md](docs/PROTOCOL.md). Legacy clients only understand Full/Tile packets; new packet types or behavior must be negotiated and documented.
- Preserve the 1080p stream ceiling, preset keys/names and the complete-frame pacing unless the PR explicitly changes and benchmarks them.
- Put OS-specific code in `src/*_windows.rs` / `src/*_linux.rs` (or a new `*_<os>.rs` pair with an `*_unsupported.rs` fallback) and guard dependencies with target-specific `[target.'cfg(...)'.dependencies]`.
- Never add tests that move a real desktop pointer or capture private screens. Use `RecordingSink`, synthetic frames, or opt-in Xvfb tests.
- Update `README.md`, `docs/PROTOCOL.md`, `docs/PLATFORMS.md` and `CHANGELOG.md` for user-visible or protocol/platform changes.
- Run `cargo test --locked` and (if you touched JS) `node --check web/app.js` before submitting.

## Adding a platform

See [AGENTS.md](AGENTS.md#adding-a-platform-backend) and [docs/PLATFORMS.md](docs/PLATFORMS.md). A platform backend needs display enumeration, BGRA frame capture and mouse input injection; the streaming, scheduler, web client and tray UI are already shared.
