# `clipaz` v0.2 — Spec-Driven Development & Tasks (`docs/SDD-v0.2.md`)

> **Status:** Active specification for `clipaz` v0.2.0 (supersedes [docs/SDD-v0.1.md](./SDD-v0.1.md)).

Single source of truth for **what** `clipaz` v0.2 must do: specifications, contracts, edge cases, and the canonical v0.2 task checklist (superseding the legacy v0.1 `TASKS.md` tracker).
All implementation and testing MUST follow the canonical TDD & static-check rules in Global Invariant #11 below and [.gemini/thermo-nuclear-review.md](../.gemini/thermo-nuclear-review.md).

---

## 1. v0.2 Scope

### In Scope (v0.2)
- **OS-Native Output Directory & Persistent Settings:**
  - Default output directory resolved per OS: `~/Videos/clipaz` on Linux (`XDG_VIDEOS_DIR`), `%USERPROFILE%\Videos\clipaz` on Windows (`FOLDERID_Videos`), falling back to `./clips` if unavailable.
  - Persistent `config.toml` in OS config directory (`~/.config/clipaz/config.toml` on Linux, `%APPDATA%\clipaz\config.toml` on Windows) with precedence: **CLI flags > `config.toml` > OS defaults**.
  - `Hotkey` domain type (default `Alt+F10`) serialized cleanly in `config.toml` and convertible to platform shortcut representations.
- **Non-Blocking Save Worker & Desktop Notifications:**
  - Asynchronous background save worker so saving clips never freezes the GUI or blocks the capture reader thread.
  - Native OS desktop notification on clip save (Windows toast / Linux freedesktop notification) showing the saved filename, plus inline UI status.
  - Windows `ffmpeg.exe` resolution (`<exe_dir>/ffmpeg.exe` first, then `PATH`) and `CREATE_NO_WINDOW` on Windows child processes.
- **Windows Live Capture Backend (`WindowsCapture`):**
  - `ffmpeg.exe` subprocess using `ddagrab` (DXGI Desktop Duplication) with auto-detected GPU H.264 encoder (`h264_nvenc` -> `h264_amf` -> `h264_qsv` -> `h264_mf` -> `libx264` fallback) streaming remuxable MPEG-TS over stdout via `ChildStream`.
  - Win32 monitor enumeration (`MonitorInfo`) with primary monitor (`0`) default, Windows Monitor dropdown in GUI, and `--monitor <INDEX>` CLI flag.
  - GitHub Actions CI matrix (`ubuntu-latest` + `windows-latest`) running tests, clippy, rustfmt, and uploading a Windows `.exe` artifact for manual Windows verification.
- **Global Hotkeys & Wayland Portal Restore Token:**
  - Windows: Win32 `RegisterHotKey` on a dedicated message-loop thread with live rebinding from the GUI.
  - Linux Wayland: XDG Desktop Portal `GlobalShortcuts` via `ashpd` (reusing `ashpd`), keeping `SIGUSR1` (`pkill -USR1 clipaz`) as fallback when the portal is unavailable.
  - Linux Wayland ScreenCast restore token persistence (`PersistMode::ExplicitlyRevoked`) so the screen picker opens once on first launch and subsequent launches auto-start silently (with an explicit "Change Screen..." action in the UI).
- **Native Desktop GUI (`egui`/`eframe`) & System Tray:**
  - GUI launched by default with **Replay Buffer** auto-starting on launch (Windows: silent on configured monitor; Linux: silent via saved restore token after first pick).
  - System tray icon (closing the window hides to tray; tray menu: Open, Save Clip, Pause/Resume Replay Buffer, Quit).
  - Compact control panel: Replay Buffer Active/Paused toggle, live buffer status (MiB & chunks), Save Clip button, Global Hotkey picker, Output folder picker + Open Folder button, replay settings (duration, max MiB, FPS, bitrate), and platform source selector (Windows Monitor dropdown / Linux Change Screen button).
  - `--headless` CLI flag preserving the v0.1 interactive/daemon CLI + `SIGUSR1` mode and existing automated tests.



---

## 2. Target Architecture & Global Invariants

### Module Layout
```text
src/
├── lib.rs                      # Public exports for binary & integration tests
├── main.rs                     # Entry point: GUI (default) vs --headless CLI dispatch
├── paths.rs                    # OS Videos/clipaz default dir, config.toml path, ffmpeg resolution
├── config.rs                   # Config, AppSettings, Hotkey, config.toml load/save, precedence
├── cli.rs                      # Pure CLI parser (--headless, --monitor, v0.1 flags)
├── error.rs                    # ClipazError enum (extended for hotkey/config/platform errors)
├── buffer.rs                   # Chunk & ClipBuffer (deterministic RAM ring buffer)
├── saver.rs                    # ClipSaver trait + FfmpegSaver (atomic .mp4 remux, CREATE_NO_WINDOW)
├── notify.rs                   # Notifier trait + OS desktop notifications + NoopNotifier
├── app.rs                      # Coordinator: reader thread, async save worker, stats, shutdown
├── capture/
│   ├── mod.rs                  # CaptureBackend trait + ChildStream (CREATE_NO_WINDOW on Windows)
│   ├── fake.rs                 # In-memory fake backend for deterministic tests
│   ├── test_pattern.rs         # gst-launch-1.0 videotestsrc backend
│   ├── linux_portal.rs         # [Linux] XDG ScreenCast portal + restore token support
│   ├── linux.rs                # [Linux] PipeWire + VA-API backend
│   ├── windows_monitors.rs     # [Windows] Win32 EnumDisplayMonitors + MonitorInfo
│   └── windows.rs              # [Windows] FFmpeg ddagrab + auto-detected HW H.264 backend
├── hotkey/
│   ├── mod.rs                  # HotkeyEvent, HotkeyBackend trait, HotkeyStatus, FakeHotkeyBackend
│   ├── linux.rs                # [Linux] XDG GlobalShortcuts portal (ashpd)
│   └── windows.rs              # [Windows] Win32 RegisterHotKey message-loop thread
├── tray.rs                     # Cross-platform system tray (Windows tray-icon / Linux ksni D-Bus)
└── ui/
    ├── mod.rs                  # eframe/egui compact control panel + hotkey capture widget
    └── state.rs                # Pure, display-free UiModel state machine (unit-tested in Tier 1)
```

### Global Invariants
All v0.1 invariants remain binding, plus v0.2 additions:
1. **Deterministic core:** `ClipBuffer` never calls `Instant::now()` internally; timestamps are supplied by callers via `Chunk.captured_at`.
2. **Lock hygiene:** Saving MUST `lock -> snapshot bytes -> unlock -> dispatch/invoke ClipSaver`. Never hold the buffer mutex during disk, subprocess, or network/portal I/O.
3. **No leaked child processes or threads:** Any backend owning a `std::process::Child` MUST kill and reap it in `Drop`. Background threads (reader, save worker, hotkey watcher, tray) MUST stop and join cleanly on shutdown/`Drop`.
4. **Remuxable MPEG-TS stream:** Every capture pipeline (Linux GStreamer, test-pattern, Windows FFmpeg `ddagrab`) MUST configure frequent keyframes every 1s (`GOP = fps` frames) and inline SPS/PPS headers so sliding-window bytes remux cleanly with `ffmpeg -c copy`.
5. **No panics in production code:** Zero `.unwrap()`, `.expect()`, `panic!()`, `todo!()`, or `unimplemented!()` outside `#[cfg(test)]` / `tests/`. Fallible operations return `Result<_, ClipazError>`.
6. **Non-blocking UI & signal paths:** Neither the `egui` frame loop nor global hotkey / signal / tray callbacks may block on `ffmpeg` remuxing or portal I/O.
7. **No flashing console windows on Windows:** Every `std::process::Command` spawned on Windows (`ffmpeg.exe` capture, encoder probe, and `FfmpegSaver`) MUST set `CREATE_NO_WINDOW` (`0x08000000`).
8. **Minimal, documented `unsafe`:** Any `unsafe` block (Linux `pre_exec`, Win32 FFI for `RegisterHotKey` / `EnumDisplayMonitors` / `AttachConsole`) MUST be minimal and carry a `// SAFETY:` comment justifying every precondition.
9. **Mandatory post-task review:** After implementing each slice (once tests and static checks pass), run the local `code-review` skill and/or a local Gemini CLI audit against [.gemini/thermo-nuclear-review.md](../.gemini/thermo-nuclear-review.md), and resolve valid findings before committing.
10. **Branch & PR per completed slice:** Implement each slice on a dedicated branch (e.g., `feat/slice-7-paths-config`). Once all tasks, tests, static checks, and code review pass, commit, push, and open a PR to `main`. Each new external crate listed in a slice must be justified in that slice's PR rather than treated as pre-approved by this spec.
11. **TDD & static-check discipline:** Write failing tests before production code. Tier 1 unit/concurrency tests MUST use zero `thread::sleep` (inject `Instant`; synchronize threads via `Barrier` / channels / `Condvar`) and test external boundaries (`CaptureBackend`, `ClipSaver`, OS paths/binaries, portal retry, hotkey mapping, `UiModel`) through pure functions or simple fakes. Every slice MUST pass `cargo test`, `cargo clippy --all-targets -- -D warnings`, and `cargo fmt --check`.

---

## 3. v0.2 Specifications & Tasks

> Global Invariants #9 (post-task review), #10 (dedicated branch & PR), and #11 (TDD & static checks) apply to every slice below and are not repeated in each slice's task list.

---

### Slice 7: OS-Native Paths, `Hotkey` Type, `config.toml` Persistence & CLI Precedence (`src/paths.rs`, `src/config.rs`, `src/cli.rs`)

**Tasks:**
- [ ] **7.1** Bump package version to `0.2.0` and add cross-platform config/path crates (`directories`, `serde`, `toml`)
- [ ] **7.2** Implement `src/paths.rs` (`default_output_dir`, `default_config_path`, `resolve_ffmpeg_binary`) with injectable OS-dir / binary-probe seams
- [ ] **7.3** Implement `Hotkey` + `Modifiers` + `KeyCode` domain types in `src/config.rs` (parse/format `"Alt+F10"`, validation, XDG shortcut formatting)
- [ ] **7.4** Implement `AppSettings` (`serde` TOML load/save with atomic temp-file write) and precedence merge (`CLI > config.toml > OS defaults`)
- [ ] **7.5** Extend `src/cli.rs` with `--headless` and `--monitor <INDEX>` while returning sparse `CliOverrides` for precedence merging

**Specification:**
- **OS Default Output Directory (`src/paths.rs`):**
  - Pure helper `resolve_output_dir(videos_dir: Option<PathBuf>) -> PathBuf`:
    - When `Some(dir)` (non-empty): returns `dir.join("clipaz")` (Linux: `~/Videos/clipaz`, Windows: `%USERPROFILE%\Videos\clipaz`).
    - When `None` (or empty): falls back to `PathBuf::from("clips")`.
  - `default_output_dir()` queries `directories::UserDirs::new().and_then(|u| u.video_dir().map(Path::to_path_buf))` and delegates to `resolve_output_dir`.
  - `default_config_path()` resolves via `directories::ProjectDirs::from("", "", "clipaz")` -> `config_dir().join("config.toml")` (Linux: `~/.config/clipaz/config.toml`, Windows: `%APPDATA%\clipaz\config.toml`), returning `Option<PathBuf>`.
  - `resolve_ffmpeg_binary_in(exe_dir: Option<&Path>, exists: impl Fn(&Path) -> bool) -> OsString`:
    - On Windows, checks `<exe_dir>/ffmpeg.exe`; if present, returns that full path; otherwise returns `"ffmpeg"`.
    - On non-Windows, checks `<exe_dir>/ffmpeg`; if present, returns that full path; otherwise returns `"ffmpeg"`.
- **`Hotkey` Domain Type (`src/config.rs`):**
  - `Modifiers { pub ctrl: bool, pub alt: bool, pub shift: bool, pub super_key: bool }`.
  - `KeyCode`: supports `F1..=F24`, `A..=Z`, `Digit0..=Digit9`, `Space`, `Insert`, `Delete`, `Home`, `End`, `PageUp`, `PageDown`, `PrintScreen`, `Pause`.
  - `Hotkey { pub modifiers: Modifiers, pub key: KeyCode }` with `Default` = `Alt+F10`.
  - `FromStr` / `Display`: canonical order `Ctrl+Alt+Shift+Super+<Key>` (case-insensitive parse; trims whitespace; rejects empty key, modifier-only input, unknown tokens, duplicate modifiers).
  - `to_xdg_trigger(&self) -> String`: formats per XDG GlobalShortcuts specification (e.g. `ALT+F10`, `CTRL+SHIFT+s`, `LOGO+F9`).
- **Persistent Settings (`AppSettings`):**
  - Fields:
    - `buffer_duration_secs: u64` (default `30`)
    - `max_buffer_mib: usize` (default `256`)
    - `fps: u32` (default `60`)
    - `bitrate_kbps: u32` (default `12_000`)
    - `output_dir: PathBuf` (default `default_output_dir()`)
    - `hotkey: Hotkey` (default `Alt+F10`)
    - `monitor_index: u32` (default `0`)
    - `wayland_restore_token: Option<String>` (default `None`)
  - `load_settings(path: &Path) -> Result<AppSettings, ClipazError>`:
    - Missing file (`ErrorKind::NotFound`) -> returns `Ok(AppSettings::default())`.
    - Partial TOML (missing fields) -> fills omitted fields with defaults via `#[serde(default)]`.
    - Corrupt TOML or invalid values -> returns `Err(ClipazError::InvalidConfig(...))`.
  - `save_settings(path: &Path, settings: &AppSettings) -> Result<(), ClipazError>`:
    - Validates settings first.
    - Creates parent directories if needed.
    - Writes atomically via temp file in same directory + rename; cleans up temp file on error.
  - `AppSettings::to_config(&self) -> Result<Config, ClipazError>` converts cleanly and validates via `Config::validate()`.
- **CLI Overrides & Precedence (`src/cli.rs`):**
  - Preserve all v0.1 flags (`--duration`, `--max-mb`, `--fps`, `--bitrate`, `--output`, `--test-pattern`).
  - Add `--headless` (boolean flag, rejects `--headless=...`) and `--monitor <INDEX>` (`u32`, supports `--monitor=1`).
  - `parse_cli_overrides<I, S>(args: I) -> Result<CliOverrides, ClipazError>` records only explicitly supplied flags so `resolve_options(settings, overrides)` applies **CLI flags > `config.toml` > OS defaults** without clobbering `config.toml` values with CLI defaults!
  - Existing `parse_args` remains backward-compatible (merges overrides onto defaults).

**Acceptance Test Cases:**
- `resolve_output_dir_appends_clipaz_to_videos_dir`
- `resolve_output_dir_falls_back_to_clips_when_none_or_empty`
- `resolve_ffmpeg_binary_prefers_sibling_binary_then_falls_back_to_path`
- `hotkey_parses_and_formats_canonical_combinations`
- `hotkey_rejects_empty_key_and_modifier_only_input`
- `hotkey_rejects_unknown_tokens`
- `hotkey_rejects_duplicate_modifiers`
- `hotkey_formats_xdg_global_shortcuts_trigger`
- `load_settings_returns_defaults_when_file_missing`
- `save_and_load_settings_round_trip_preserves_all_fields`
- `load_settings_fills_missing_toml_fields_with_defaults`
- `load_settings_rejects_corrupt_toml_and_invalid_values`
- `save_settings_writes_atomically_and_leaves_no_temp_file`
- `cli_overrides_take_precedence_over_config_toml_and_os_defaults_pairwise_for_each_flag`
- `cli_parses_headless_and_monitor_flags_and_rejects_invalid_values`

---

### Slice 8: Async Background Save Worker, Desktop Notifications & Windows Subprocess Polish (`src/app.rs`, `src/notify.rs`, `src/saver.rs`, `src/capture/mod.rs`)

**Tasks:**
- [ ] **8.1** Add `notify-rust` dependency and implement `src/notify.rs` (`Notifier` trait, `DesktopNotifier`, `NoopNotifier`, formatting helper)
- [ ] **8.2** Add non-blocking bounded `SaveWorker` / `App::request_save_clip()` reporting `SaveOutcome` via callback without blocking caller or holding buffer lock
- [ ] **8.3** Wire `FfmpegSaver::with_resolved_binary()` using `paths::resolve_ffmpeg_binary()`
- [ ] **8.4** Add Windows `CREATE_NO_WINDOW` (`0x08000000`) creation flag to `ProcessCommandRunner` (`src/saver.rs`) and `ChildStream` (`src/capture/mod.rs`) under `#[cfg(target_os = "windows")]`

**Specification:**
- **Async Save Worker (`src/app.rs`):**
  - `SaveOutcome`: `Result<ClipMetadata, ClipazError>`.
  - Bounded FIFO worker queue using `std::sync::mpsc::sync_channel` with explicit capacity (`pub const MAX_PENDING_SAVES: usize = 8`).
  - `App::request_save_clip(&self, on_complete: impl FnOnce(SaveOutcome) + Send + 'static) -> Result<(), ClipazError>`:
    1. **Shutdown check:** If `App::shutdown()` has already closed the save queue, immediately returns `Err(ClipazError::SaveFailed("save worker shut down".into()))` **without invoking `on_complete`**.
    2. **Snapshot:** Locks `ClipBuffer`, snapshots bytes, **releases lock immediately**. If empty -> immediately returns `Err(ClipazError::EmptyBuffer)` **without invoking `on_complete`** or queueing work.
    3. **Non-blocking enqueue:** Calls `try_send((bytes, output_dir, on_complete))` to the dedicated `clipaz-saver` worker thread (single worker serializes `ffmpeg` disk remuxes cleanly without spawning unbounded concurrent `ffmpeg` processes). If the bounded queue is full -> immediately returns `Err(ClipazError::SaveFailed("save queue full".into()))` **without blocking or invoking `on_complete`**.
    4. **Completion & callback isolation:** On `Ok(())`, the background worker runs `ClipSaver::save` and invokes `on_complete(outcome)` inside `std::panic::catch_unwind(AssertUnwindSafe(...))` so a panicking callback cannot kill the saver worker thread or drop subsequent queued saves.
    5. **Graceful shutdown:** `App::shutdown()` closes the save queue channel and joins the `clipaz-saver` worker thread cleanly after any in-flight/queued saves complete (no dropped/partial `.mp4` on clean quit; idempotent on repeated calls).
  - Existing synchronous `App::save_clip(&self)` stays intact for headless CLI and backward compatibility.
- **Desktop Notifications (`src/notify.rs`):**
  - `Notifier: Send + Sync`:
    - `fn notify_clip_saved(&self, meta: &ClipMetadata)`
    - `fn notify_save_error(&self, err: &ClipazError)`
  - Pure formatters:
    - `format_saved_notification(meta: &ClipMetadata) -> (String, String)` -> title `"Clip saved"`, body `<filename> (<human size>)`.
    - `format_error_notification(err: &ClipazError) -> (String, String)` -> title `"Failed to save clip"`, body concise error string.
  - `DesktopNotifier` dispatches via `notify_rust::Notification` and swallows notification daemon errors (never panics or fails a clip save if a notification daemon is absent).
  - `NoopNotifier` for headless/test mode.
- **Windows `CREATE_NO_WINDOW`:**
  - On `#[cfg(target_os = "windows")]`, `std::os::windows::process::CommandExt::creation_flags(0x0800_0000)` is applied in `ProcessCommandRunner::run` and `ChildStream::spawn_command`.

**Acceptance Test Cases:**
- `request_save_clip_returns_immediately_while_saver_blocks_in_background`
- `request_save_clip_releases_buffer_lock_before_invoking_saver`
- `request_save_clip_on_empty_buffer_returns_err_without_invoking_callback_or_saver`
- `request_save_clip_after_shutdown_returns_err_without_invoking_callback`
- `request_save_clip_when_queue_full_returns_err_without_blocking_or_invoking_callback`
- `request_save_clip_isolates_panicking_callback_and_continues_processing_subsequent_saves`
- `request_save_clip_serializes_concurrent_saves_in_fifo_order`
- `shutdown_drains_in_flight_async_save_and_joins_saver_thread`
- `format_saved_notification_includes_filename_and_readable_size`
- `format_error_notification_includes_error_summary`
- `noop_notifier_is_send_sync_and_never_panics`

---

### Slice 9: Windows Live Capture Backend & Cross-Platform CI (`src/capture/windows.rs`, `src/capture/windows_monitors.rs`, `.github/workflows/rust.yml`)

**Tasks:**
- [ ] **9.1** Add Windows-only Win32 deps (`windows-sys` with `Win32_Graphics_Gdi`, `Win32_Foundation`, `Win32_UI_WindowsAndMessaging`, `Win32_System_Console`) under `[target.'cfg(target_os = "windows")'.dependencies]`
- [ ] **9.2** Implement `src/capture/windows_monitors.rs` (`MonitorInfo`, pure sorting/labeling helpers, Win32 `EnumDisplayMonitors` implementation)
- [ ] **9.3** Implement `src/capture/windows.rs` (`WindowsEncoder`, pure encoder selector, pure `build_windows_pipeline_args`, `probe_windows_encoder`, `WindowsCapture` using `ChildStream`)
- [ ] **9.4** Wire `WindowsCapture` in `src/main.rs` (`start_app`) under `#[cfg(target_os = "windows")]`
- [ ] **9.5** Update `.github/workflows/rust.yml` to run an `ubuntu-latest` + `windows-latest` CI matrix (`cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`) and upload Windows `.exe` artifact

**Specification:**
- **Monitor Enumeration (`src/capture/windows_monitors.rs`):**
  - `MonitorInfo { pub index: u32, pub name: String, pub width: u32, pub height: u32, pub is_primary: bool }`.
  - Pure `normalize_monitors(raw: Vec<MonitorInfo>) -> Vec<MonitorInfo>`: orders primary monitor first (`index = 0`), assigns sequential `0..n` indices, guarantees at least a fallback `Monitor 1 (Primary)` entry if enumeration returns empty.
  - Pure `format_monitor_label(info: &MonitorInfo) -> String` -> e.g. `"Monitor 1 — 1920x1080 (Primary)"`.
  - `list_monitors() -> Vec<MonitorInfo>`: on Windows calls `EnumDisplayMonitors` + `GetMonitorInfoW`; safe wrapper with minimal documented `unsafe`.
- **Windows Hardware Encoder Detection (`src/capture/windows.rs`):**
  - `WindowsEncoder`: `Nvenc`, `Amf`, `Qsv`, `MediaFoundation`, `Libx264`.
  - Pure `select_windows_encoder(encoders_stdout: &str) -> WindowsEncoder`:
    - Priority order: `h264_nvenc` -> `h264_amf` -> `h264_qsv` -> `h264_mf` -> `libx264`.
    - Matches exact encoder tokens in `ffmpeg -hide_banner -encoders` output (avoids false positives on substrings).
  - Runtime probe `probe_windows_encoder(ffmpeg_bin: &OsStr) -> WindowsEncoder`: runs `ffmpeg -hide_banner -encoders` (with `CREATE_NO_WINDOW`), falls back to `WindowsEncoder::Libx264` on probe error.
- **Windows `ddagrab` Pipeline (`build_windows_pipeline_args`):**
  - Pure, total (non-panicking) function `build_windows_pipeline_args(monitor_index: u32, encoder: WindowsEncoder, config: &Config) -> Vec<String>` (compiled and unit-tested on ALL platforms so Linux CI tests Windows pipeline generation too!). Callers validate `config.validate()?` before spawning; `build_windows_pipeline_args` formats any `u32` `monitor_index`, `fps`, and `bitrate_kbps` without panicking, and an out-of-range `monitor_index` fails cleanly in `WindowsCapture::start` / `ddagrab` with `ClipazError::CaptureStart`.
  - Captures monitor via DXGI Desktop Duplication:
    `-hide_banner -loglevel error -init_hw_device d3d11va=dxgi -filter_hw_device dxgi -f lavfi -i ddagrab=output_idx=<monitor_index>:framerate=<fps>:draw_mouse=1`
  - Pixel format conversion appropriate to the encoder (`hwdownload,format=bgra,format=nv12` / `yuv420p` for `h264_mf`/`libx264`; direct D3D11 / NV12 conversion for hardware encoders so NVENC/AMF/QSV work reliably across Windows GPU drivers).
  - Enforces Global Invariant #4 (remuxable MPEG-TS):
    - Keyframe interval: `-g <fps>` (`GOP = fps` frames, i.e. 1s)
    - Bitrate: `-b:v <bitrate_kbps>k`
    - Inline SPS/PPS headers on keyframes (`-bsf:v dump_extra=freq=keyframe` + `-mpegts_flags +resend_headers`)
    - Output: `-f mpegts pipe:1`
- **`WindowsCapture` (`CaptureBackend`):**
  - Uses `paths::resolve_ffmpeg_binary()` and `ChildStream::spawn_command()` (inherits `CREATE_NO_WINDOW`, `StopHandle`, and `Drop` kill+reap).
  - Validates `config.validate()?` before spawning.
- **CI Matrix (`.github/workflows/rust.yml`):**
  - Matrix OS: `[ubuntu-latest, windows-latest]`.
  - Runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --verbose`.
  - On `windows-latest`, builds release `clipaz.exe` and uploads it via `actions/upload-artifact` for manual Windows verification.

**Acceptance Test Cases:**
- `select_windows_encoder_follows_nvenc_amf_qsv_mf_libx264_priority`
- `select_windows_encoder_falls_back_to_libx264_when_none_found`
- `select_windows_encoder_does_not_false_match_unrelated_encoder_names`
- `windows_pipeline_args_bind_monitor_index_fps_and_bitrate`
- `windows_pipeline_args_enforce_keyframe_interval_and_inline_headers_for_all_encoders`
- `windows_pipeline_args_emit_mpegts_to_stdout`
- `windows_pipeline_args_handles_boundary_fps_bitrate_and_high_monitor_index_without_panicking`
- `normalize_monitors_places_primary_first_and_handles_empty_list`
- `format_monitor_label_shows_resolution_and_primary_tag`
- `[windows] windows_capture_start_rejects_invalid_config`
- `[windows] windows_capture_missing_binary_returns_capture_start_error`

---

### Slice 10: Wayland ScreenCast Restore Token & Cross-Platform Global Hotkeys (`src/capture/linux_portal.rs`, `src/hotkey/`)

**Tasks:**
- [ ] **10.1** Update `src/capture/linux_portal.rs` to use `PersistMode::ExplicitlyRevoked`, accept `restore_token: Option<&str>`, expose `ScreenCastHandle::restore_token() -> Option<&str>`, and auto-retry without token if a stale token fails
- [ ] **10.2** Create `src/hotkey/mod.rs` (`HotkeyEvent`, `HotkeyStatus`, `HotkeyBackend` trait, `FakeHotkeyBackend`)
- [ ] **10.3** Implement `src/hotkey/windows.rs` (Win32 `RegisterHotKey`/`UnregisterHotKey` on dedicated message-loop thread with live rebind and clean `Drop`; pure `to_win32_hotkey` mapper tested on all platforms)
- [ ] **10.4** Implement `src/hotkey/linux.rs` (XDG `GlobalShortcuts` portal via `ashpd` with `global_shortcuts` feature, listening to `Activated` stream, graceful `PortalUnavailable` fallback to `SIGUSR1`)
- [ ] **10.5** Add `ClipazError::Hotkey(String)` variant if needed

**Specification:**
- **Linux ScreenCast Restore Token (`src/capture/linux_portal.rs`):**
  - Pure injectable retry seam `request_screen_cast_with_retry<T, F>(restore_token: Option<&str>, mut attempt: F) -> Result<T, ClipazError>` where `F: FnMut(Option<&str>) -> Result<T, ClipazError>`:
    - Calls `attempt(restore_token)` first (treating `Some("")` as `None`).
    - If a non-empty `restore_token` was supplied and `attempt` returns `Err(_)`, retries **exactly once** with `attempt(None)` (opening the picker cleanly) instead of failing startup.
    - If the retry also fails, or if no token was supplied, returns that error without looping.
  - `request_screen_cast_with_token(restore_token: Option<&str>) -> Result<ScreenCastHandle, ClipazError>` delegates to `request_screen_cast_with_retry`:
    - Configures `SelectSourcesOptions` with `.set_persist_mode(PersistMode::ExplicitlyRevoked)` and `.set_restore_token(token)`.
    - Extracts `response.restore_token()` and stores it on `ScreenCastHandle` (`handle.restore_token() -> Option<&str>`).
  - Existing `request_screen_cast()` delegates to `request_screen_cast_with_token(None)`.
  - `LinuxCapture::start_with_token(config: &Config, restore_token: Option<&str>) -> Result<(Self, Option<String>), ClipazError>` returns the updated restore token for persistence in `config.toml`.
- **Cross-Platform Hotkey Abstraction (`src/hotkey/mod.rs`):**
  - `HotkeyEvent`: `SaveClip`.
  - `HotkeyStatus`:
    - `Active { bound_trigger: String }` (shows actual bound shortcut, including portal-assigned trigger on Wayland)
    - `PortalUnavailable { fallback_hint: String }` (e.g., Linux compositor without GlobalShortcuts portal -> `"Use SIGUSR1 (pkill -USR1 clipaz) in your desktop shortcut settings"`)
    - `Failed(String)` (e.g., hotkey already registered by another app on Windows)
  - `HotkeyBackend: Send`:
    - `fn status(&self) -> HotkeyStatus`
    - `fn rebind(&mut self, hotkey: &Hotkey) -> HotkeyStatus`
    - `fn shutdown(&mut self)` (idempotent, also called on `Drop`)
- **Windows Global Hotkeys (`src/hotkey/windows.rs`):**
  - Pure mapping helper `to_win32_hotkey(hotkey: &Hotkey) -> (u32, u32)` returning `(MOD_* | MOD_NOREPEAT, VK_*)` (compiled and unit-tested cross-platform).
  - Dedicated `clipaz-hotkey` thread runs a Win32 message loop (`GetMessageW`), registers the hotkey via `RegisterHotKey`, forwards `WM_HOTKEY` as `HotkeyEvent::SaveClip` over `mpsc::Sender`, handles custom rebind messages (`WM_APP + 1`) by calling `UnregisterHotKey` + `RegisterHotKey`, and exits cleanly on `WM_QUIT` in `Drop`.
- **Linux Global Hotkeys (`src/hotkey/linux.rs`):**
  - Uses `ashpd::desktop::global_shortcuts::GlobalShortcuts` on a dedicated `clipaz-hotkey` thread (`futures_lite::future::block_on`).
  - Creates session, binds shortcut id `"save-clip"` with description `"Save Replay Clip"` and `preferred_trigger` from `hotkey.to_xdg_trigger()`.
  - Listens for `Activated` signals matching `"save-clip"` and emits `HotkeyEvent::SaveClip`.
  - `rebind(&mut self, hotkey: &Hotkey)` invokes portal `configure_shortcuts` (or recreates/rebinds session with new `preferred_trigger` when portal version doesn't support `configure_shortcuts`).
  - If the portal D-Bus interface is absent or denied, returns `HotkeyStatus::PortalUnavailable` without crashing or blocking app startup (`SIGUSR1` continues to work!).

**Acceptance Test Cases:**
- `win32_hotkey_mapping_sets_modifiers_norepeat_and_virtual_key_codes`
- `portal_retry_retries_once_without_token_when_stale_token_fails_and_succeeds`
- `portal_retry_returns_error_without_looping_when_retry_also_fails`
- `portal_retry_does_not_retry_when_no_or_empty_token_was_supplied`
- `fake_hotkey_backend_emits_save_event_and_rebinds_cleanly`
- `fake_hotkey_backend_shutdown_is_idempotent_on_drop`
- `hotkey_status_reports_active_portal_unavailable_and_failed_states`

---

### Slice 11: Native Desktop GUI (`egui`/`eframe`), System Tray & Entry Point (`src/ui/`, `src/tray.rs`, `src/main.rs`)

> *Note:* Slice 11 may optionally be delivered as two sequential PRs (`11a`: `UiModel` + system tray; `11b`: `eframe` GUI + entry point) to keep review diffs small.

**Tasks:**
- [ ] **11.1** Add GUI & tray dependencies (`eframe`, `rfd`, `open`; Windows: `tray-icon`; Linux: `ksni`)
- [ ] **11.2** Implement pure `UiModel` state machine in `src/ui/state.rs` (replay buffer lifecycle, settings editing/validation/apply, hotkey recording state, async save toast/status updates, tray actions) with comprehensive Tier 1 unit tests
- [ ] **11.3** Implement cross-platform system tray in `src/tray.rs` (`TrayEvent`: `Open`, `SaveClip`, `ToggleReplayBuffer`, `Quit`; Windows `tray-icon`, Linux `ksni` pure D-Bus StatusNotifierItem)
- [ ] **11.4** Implement `eframe`/`egui` compact control panel in `src/ui/mod.rs` (auto-start Replay Buffer on launch, close-to-tray interception, live buffer stats, Save Clip button, Hotkey recorder widget, Output folder picker + Open Folder, Replay settings form, Windows Monitor dropdown / Linux Change Screen button)
- [ ] **11.5** Update `src/main.rs` to launch GUI by default and route `--headless` to the existing CLI/`SIGUSR1` loop (plus Windows `windows_subsystem` + `AttachConsole` for `--headless`/errors)
- [ ] **11.6** Complete Tier 3 manual verification on KDE Wayland (Linux) and Windows 10/11

**Specification:**
- **Pure UI State Machine (`src/ui/state.rs`):**
  - `ReplayState`: `Active`, `Paused`, `Starting`, `Error(String)`.
  - `HotkeyCaptureState`: `Idle`, `Listening`.
  - `UiCommand` (emitted by pure `UiModel` transitions for the runtime shell to execute):
    - `StartReplay { config: Config, monitor_index: u32, force_picker: bool }`
    - `StopReplay`
    - `SaveClip`
    - `RebindHotkey(Hotkey)`
    - `PersistSettings(AppSettings)`
    - `OpenFolder(PathBuf)`
    - `ShowWindow` / `HideToTray` / `Quit`
  - Key state rules:
    - Launching GUI emits `StartReplay { force_picker: false }` automatically (auto-start Replay Buffer).
    - Closing the window emits `HideToTray` (keeps Replay Buffer running in background); clicking Tray → Quit emits `StopReplay` + `Quit`.
    - Pressing a key combo while `HotkeyCaptureState::Listening`: `Esc` cancels without changing hotkey; valid modifier+key or function key updates `settings.hotkey`, persists `config.toml`, and emits `RebindHotkey`.
    - Changing output folder updates `settings.output_dir`, persists `config.toml`, and applies immediately (restarts replay or updates active config cleanly).
    - Editing Duration / Max MiB / FPS / Bitrate / Monitor validates via `AppSettings::to_config()`; on error shows inline validation error without stopping the active Replay Buffer; on valid Apply persists `config.toml` and restarts Replay Buffer if currently `Active`.
    - Receiving `SaveOutcome::Ok(meta)` updates inline status (`"Saved clip_...mp4 (X.X MiB)"`) and triggers `Notifier::notify_clip_saved`.
    - Receiving `SaveOutcome::Err(err)` updates inline error status and triggers `Notifier::notify_save_error` without stopping the Replay Buffer.
- **GUI Rendering (`src/ui/mod.rs`):**
  - Compact single window (~420×520 logical px, non-bloated layout) with clear **"Replay Buffer"** terminology (never "Recording full video").
  - Sections:
    1. **Header & Status:** Replay Buffer badge (`Active` / `Paused` / `Error`), live `XX.X / 256 MiB` buffer usage, **Pause / Enable Replay Buffer** toggle, prominent **Save Clip** button.
    2. **Global Hotkey:** Active shortcut badge + **Set Hotkey** button (switches to *"Press key combo… (Esc to cancel)"*) + status line (on Linux Wayland shows portal-bound trigger or `SIGUSR1` fallback hint).
    3. **Output Folder:** Current path (`~/Videos/clipaz` or `%USERPROFILE%\Videos\clipaz`), **Browse…** (`rfd::FileDialog::pick_folder`), **Open Folder** (`open::that_detached`).
    4. **Capture Source:** Windows: Monitor dropdown (`Monitor 1 — 1920x1080 (Primary)` …); Linux: **Change Screen…** button (`force_picker: true`).
    5. **Replay Settings:** Duration (s), Max Buffer (MiB), FPS, Bitrate (kbps), **Apply** button (enabled when dirty).
    6. **Footer:** Last status / error message.
  - Background events (hotkey press, tray clicks, async save results, Linux `SIGUSR1`) wake the UI (`ctx.request_repaint()`) and are processed even while hidden in the tray!
- **System Tray (`src/tray.rs`):**
  - Embedded monochrome/brand icon bytes compiled into the binary (no external icon file dependency at runtime).
  - Menu items: **Open clipaz**, **Save Clip**, **Pause / Resume Replay Buffer**, **Quit**.
  - On Linux, uses `ksni` (StatusNotifierItem over D-Bus — native KDE Plasma tray support with zero GTK dependency).
  - On Windows, uses `tray-icon` (native Win32 `Shell_NotifyIconW`).
  - If system tray initialization fails (e.g. minimal WM without tray), logs warning and keeps normal window-close = Quit fallback so the user is never stranded with an invisible app!
- **Entry Point (`src/main.rs`):**
  - Parses CLI overrides, loads `config.toml`, resolves final settings (`CLI > config.toml > OS defaults`).
  - If `--headless` -> runs existing v0.1 CLI/`SIGUSR1` loop (with `--test-pattern` and `--monitor` support).
  - Otherwise -> launches `eframe` GUI + tray + global hotkey manager + async save worker + OS notifier.
  - On Windows (`#[cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`), attaches to parent console (`AttachConsole(ATTACH_PARENT_PROCESS)`) before printing CLI usage/errors or running `--headless`.

**Acceptance Test Cases & Manual Verification:**
- Unit tests (`src/ui/state.rs`, Tier 1 — no display server required):
  - `ui_model_auto_starts_replay_buffer_on_init`
  - `ui_model_close_window_hides_to_tray_when_tray_available_else_quits`
  - `ui_model_hotkey_capture_records_combo_persists_and_rebinds`
  - `ui_model_hotkey_capture_escape_cancels_without_changes`
  - `ui_model_apply_invalid_settings_shows_error_and_keeps_replay_active`
  - `ui_model_apply_valid_settings_persists_and_restarts_active_replay`
  - `ui_model_save_outcome_updates_status_and_keeps_replay_running`
  - `ui_model_tray_quit_stops_replay_and_exits`
- Manual Tier 3 verification — **Linux (KDE Wayland)**:
  - [ ] Launching `clipaz` opens GUI, prompts ScreenCast picker once on first run, and saves restore token in `~/.config/clipaz/config.toml`
  - [ ] Relaunching `clipaz` auto-starts Replay Buffer silently without reopening the ScreenCast picker; *Change Screen…* reopens it on demand
  - [ ] Global hotkey via KDE GlobalShortcuts portal saves `.mp4` into `~/Videos/clipaz` and triggers desktop notification (even when hidden in tray)
  - [ ] Closing window hides to KDE system tray; tray menu Open / Save Clip / Pause / Quit work cleanly with zero leftover `gst-launch-1.0` processes
  - [ ] `clipaz --headless` preserves v0.1 terminal + `pkill -USR1 clipaz` workflow
- Manual Tier 3 verification — **Windows 10/11**:
  - [ ] Launching `clipaz.exe` (with `ffmpeg.exe` sibling or on `PATH`) opens GUI without any console window and silently auto-starts Replay Buffer on primary monitor
  - [ ] Recording a new hotkey in GUI rebinds Win32 `RegisterHotKey` immediately and triggers clip save while another app/game is focused
  - [ ] Saved `.mp4` appears in `%USERPROFILE%\Videos\clipaz`, plays smoothly, and fires a Windows toast notification
  - [ ] Switching monitor in Monitor dropdown captures the selected monitor cleanly
  - [ ] Closing window hides to Windows system tray; Tray → Quit exits cleanly with zero leftover `ffmpeg.exe` processes
