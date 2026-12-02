# `clipaz` Tasks

Legend:
- **`[You]`** — Core Rust practice to write by hand
- **`[Template]`** — OS plumbing / boilerplate you can ask me to generate whenever you want

---

## Milestone 1: Core Cross-Platform Model & RAM Ring Buffer
*Works on both Linux & Windows*
*New Rust concepts to learn as you go (after Ownership): Structs & `impl` (Book Ch. 5), Modules (Ch. 7), `VecDeque` (Ch. 8), `Result` (Ch. 9), Unit Tests (Ch. 11)*

- [x] **1.1** `[You]` Create `src/config.rs` with `Config` struct (`buffer_duration`, `max_buffer_bytes`, `fps`, `bitrate_kbps`, `output_dir`), `Default` impl, and `validate(&self) -> Result<(), String>`
- [ ] **1.2** `[You]` Create `src/buffer.rs` with `Chunk` (`data: Vec<u8>`, `captured_at: Instant`) and `ClipBuffer` (`VecDeque<Chunk>`)
- [ ] **1.3** `[You]` Implement `ClipBuffer::push` with time-based (`max_duration`) and RAM-cap (`max_bytes`) eviction
- [ ] **1.4** `[You]` Implement `ClipBuffer::snapshot`, `total_bytes`, and `chunk_count`
- [ ] **1.5** `[You]` Write unit tests in `src/buffer.rs` and `src/config.rs` and pass `cargo test`

---

## Milestone 2: Cross-Platform Capture Trait, Test Source & Clip Saver
*Works on both Linux & Windows*
*New Rust concepts: Enums & `match` (Book Ch. 6), Traits (Ch. 10), `Drop` (Ch. 15), Threads & `Arc<Mutex<_>>` (Ch. 16)*

- [ ] **2.1** `[You]` Create `src/error.rs` with `ClipazError` enum (`Display` + `From<std::io::Error>`)
- [ ] **2.2** `[You]` Create `src/capture/mod.rs` defining the `CaptureBackend` trait and `#[cfg(target_os = ...)]` platform modules
- [ ] **2.3** `[You]` Create `src/capture/test_pattern.rs` implementing `CaptureBackend` with `gst-launch-1.0` (`videotestsrc`) + `Drop` cleanup
- [ ] **2.4** `[You]` Create `src/saver.rs` to remux buffered MPEG-TS bytes to `./clips/clip_<timestamp>.mp4` via `ffmpeg -c copy`
- [ ] **2.5** `[You]` Wire `src/main.rs` with reader thread + `Arc<Mutex<ClipBuffer>>` and terminal trigger (`s` = save, `q` = quit)
- [ ] **2.6** `[You]` Verify a playable `.mp4` test clip saves cleanly with no leaked child process

---

## Milestone 3A: Linux Backend (KDE Wayland + PipeWire + Intel VA-API)
*Separate Linux track | New concepts: target-specific `Cargo.toml` deps, `OwnedFd`, safe OS boundary wrapping*

- [ ] **3A.1** `[Template]` Add Linux-only deps (`ashpd`, `futures-lite`, `libc`, `signal-hook`) under `[target.'cfg(target_os = "linux")'.dependencies]`
- [ ] **3A.2** `[Template]` Create `src/capture/linux_portal.rs` (`ScreenCastHandle` + `request_screen_cast()`) using KDE's ScreenCast portal
- [ ] **3A.3** `[Template]` Add `pre_exec` FD handoff (`dup2` -> fd 3) in `src/capture/linux.rs`
- [ ] **3A.4** `[You]` Implement `CaptureBackend` in `src/capture/linux.rs` (`pipewiresrc` -> `vapostproc` -> `vah264enc` -> `h264parse` -> `mpegtsmux` -> `fdsink`)
- [ ] **3A.5** `[You]` Add `SIGUSR1` trigger (`pkill -USR1 clipaz`) for KDE global shortcuts
- [ ] **3A.6** `[You]` Verify live gameplay/desktop recording on KDE Wayland (flat RAM, low CPU, valid `.mp4`)

---

## Milestone 3B: Windows Backend (DXGI / WGC + GPU Encoder + Global Hotkey)
*Separate Windows track — build & test when on Windows | New concepts: Windows `#[cfg(target_os = "windows")]`, implementing `CaptureBackend`*

- [ ] **3B.1** `[Template]` Add Windows-only deps under `[target.'cfg(target_os = "windows")'.dependencies]`
- [ ] **3B.2** `[You / Template]` Create `src/capture/windows.rs` implementing `CaptureBackend` (DXGI `ddagrab` or GStreamer `d3d11screencapturesrc` + GPU H.264 encoder -> MPEG-TS stdout)
- [ ] **3B.3** `[Template]` Add Win32 global hotkey trigger (`RegisterHotKey`, e.g., `Alt+F10`) to trigger `save_clip`
- [ ] **3B.4** `[You]` Verify live gameplay/desktop recording on Windows (flat RAM, low CPU, valid `.mp4`)

---

## Milestone 4: Shared CLI & Polish (Cross-Platform)
*Works on both Linux & Windows | New concepts: CLI arg parsing, clean shutdown coordination*

- [ ] **4.1** `[You]` Parse CLI flags (`--duration`, `--fps`, `--bitrate`, `--output`, `--test-pattern`)
- [ ] **4.2** `[You]` Handle clean `Ctrl+C` shutdown across both platforms
- [ ] **4.3** `[You]` Print concise status logs (clip path, size, current RAM buffer MB)

---

## Post-MVP Backlog (v0.2+)
- [ ] Desktop audio + microphone capture (Linux PipeWire/PulseAudio & Windows WASAPI loopback)
- [ ] Parse MPEG-TS packets in Rust to trim cleanly to the earliest keyframe (`RAI` flag)
- [ ] Offload `ffmpeg` saving to a dedicated worker thread so buffering never pauses
- [ ] Config file (`~/.config/clipaz/config.toml` / `%APPDATA%\clipaz\config.toml`)
- [ ] Optional TUI status dashboard or system tray icon
- [ ] Per-game output subfolders
