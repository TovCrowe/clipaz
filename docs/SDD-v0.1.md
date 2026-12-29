# `clipaz` v0.1 — Spec-Driven Development & MVP Tasks (`docs/SDD-v0.1.md`)

> **Status:** Archived (v0.1 MVP complete — superseded by [docs/SDD-v0.2.md](./SDD-v0.2.md)).

Single source of truth for **what** the `clipaz` MVP (v0.1) did: specifications, contracts, edge cases, and task checklist.
All implementation and testing followed the canonical TDD & static-check rules documented in [docs/SDD-v0.2.md](./SDD-v0.2.md) (Global Invariant #11) and [.gemini/thermo-nuclear-review.md](../.gemini/thermo-nuclear-review.md).

---

## 1. MVP Scope

### In Scope (MVP v0.1)
- **Phase A — Cross-Platform Core Vertical Slice (fully testable without GPU/Wayland):**
  - Library + binary crate split (`src/lib.rs` + `src/main.rs`)
  - Validated `Config`
  - Deterministic RAM ring buffer (`ClipBuffer`) with time + byte-cap eviction
  - Typed error enum (`ClipazError`) and `CaptureBackend` trait
  - `ClipSaver` trait + `FfmpegSaver` (atomic `.mp4` remux via `ffmpeg -c copy`)
  - Runtime coordinator (`App`) managing reader thread, non-blocking snapshots, save triggers, and graceful shutdown
  - Test-pattern backend (`gst-launch-1.0 videotestsrc`) + minimal CLI + E2E smoke test
- **Phase B — Linux Live Capture (Primary Target):**
  - KDE Wayland ScreenCast Portal + PipeWire + Intel VA-API H.264 backend (`LinuxCapture`)
  - `SIGUSR1` trigger (`pkill -USR1 clipaz`) + live desktop verification

### Out of Scope (Deferred to v0.2+)
- Windows backend (DXGI/WGC + Win32 hotkeys — enabled later via `CaptureBackend`)
- Desktop/microphone audio capture
- Rust-side MPEG-TS packet / keyframe (`RAI`) trimming
- Async background save worker queue
- Config file (`config.toml`), GUI dashboard, system tray, per-game subfolders

---

## 2. Target Architecture & Global Invariants

### Module Layout
```text
src/
├── lib.rs                 # Public exports for binary & integration tests
├── main.rs                # Thin CLI entry point + signal/stdin wiring
├── cli.rs                 # Pure CLI argument parser
├── config.rs              # Config struct, defaults, validation
├── error.rs               # ClipazError enum
├── buffer.rs              # Chunk & ClipBuffer (ring buffer)
├── saver.rs               # ClipSaver trait + FfmpegSaver
├── app.rs                 # Coordinator: reader thread, save, shutdown
└── capture/
    ├── mod.rs             # CaptureBackend trait + platform modules
    ├── fake.rs            # In-memory fake backend for deterministic tests
    ├── test_pattern.rs    # gst-launch-1.0 videotestsrc backend
    ├── linux_portal.rs    # [Phase B, Linux] KDE ScreenCast portal
    └── linux.rs           # [Phase B, Linux] PipeWire + VA-API backend
```

### Global Invariants
1. **Deterministic core:** `ClipBuffer` never calls `Instant::now()` internally; timestamps are supplied by callers via `Chunk.captured_at`.
2. **Lock hygiene:** Saving MUST `lock -> snapshot bytes -> unlock -> invoke ClipSaver`. Never hold the buffer mutex during disk or subprocess I/O.
3. **No leaked child processes:** Any backend owning a `std::process::Child` MUST kill and reap it in `Drop`.
4. **Remuxable MPEG-TS stream:** Capture pipelines MUST configure frequent keyframes (`key-int-max`) and inline SPS/PPS headers (`h264parse config-interval=-1`) so sliding-window bytes remux cleanly with `ffmpeg -c copy`.
5. **No panics in production code:** Fallible operations return `Result<_, ClipazError>`.
6. **Mandatory post-task review:** After implementing each task/slice (once tests and static checks pass), run the local `code-review` skill and/or a local Gemini CLI audit against [.gemini/thermo-nuclear-review.md](../.gemini/thermo-nuclear-review.md) (automated on PRs via `.github/workflows/gemini-review.yml`), and address valid findings before marking the slice complete or committing.
7. **Branch & PR per completed slice:** Implement each SDD slice on a dedicated branch (e.g., `feat/slice-0-config`). Once all tasks, tests, static checks, and code review pass, commit, push the branch, and open a Pull Request to `main`.

---

## 3. MVP Specifications & Tasks

---

### Slice 0: Crate Wiring & `Config` Spec
**Tasks:**
- [x] **0.1** Add `src/lib.rs` exporting `pub mod config;` and update `src/main.rs` to use `clipaz::config`
- [x] **0.2** Lock `Config` spec with characterization/unit tests in `src/config.rs`
- [x] **0.3** Run `/review` with Gemini Code Review and resolve findings
- [x] **0.4** Commit, push branch, and open a PR to `main`

**Specification:**
- `Config::default()` values:
  - `buffer_duration = 30s`
  - `max_buffer_bytes = 256 * 1024 * 1024` (256 MiB)
  - `fps = 60`
  - `bitrate_kbps = 12_000`
  - `output_dir = PathBuf::from("clips")`
- `Config::validate(&self)`:
  - Succeeds when all fields are positive/non-empty.
  - Fails if `buffer_duration.is_zero()`, `max_buffer_bytes == 0`, `fps == 0`, `bitrate_kbps == 0`, or `output_dir` is empty.
  - *(Migrates return error from `String` to `ClipazError::InvalidConfig(String)` in Slice 2.)*

**Acceptance Test Cases:**
- `default_config_is_valid`
- `rejects_zero_buffer_duration`
- `rejects_zero_max_buffer_bytes`
- `rejects_zero_fps`
- `rejects_zero_bitrate`
- `rejects_empty_output_dir`

---

### Slice 1: Deterministic RAM Ring Buffer (`src/buffer.rs`)
**Tasks:**
- [x] **1.1** Define `Chunk` and `ClipBuffer` public API
- [x] **1.2** Implement `push`, `snapshot`, `total_bytes`, `chunk_count`, `is_empty` with time + byte-cap eviction
- [x] **1.3** Run `/review` with Gemini Code Review and resolve findings
- [x] **1.4** Commit, push branch, and open a PR to `main`

**Specification:**
- `Chunk { pub data: Vec<u8>, pub captured_at: Instant }`
- `ClipBuffer::new(max_duration: Duration, max_bytes: usize) -> Self`
- `push(&mut self, chunk: Chunk)`:
  1. **Empty chunk:** If `chunk.data.is_empty()`, ignore (no-op).
  2. **Append:** Push chunk to back and increment `total_bytes`.
  3. **Time eviction:** Using `now = chunk.captured_at`, pop from front while `now.saturating_duration_since(front.captured_at) > max_duration`. *(Exact `== max_duration` is kept; strictly `>` is evicted.)*
  4. **Byte-cap eviction:** Pop from front while `self.total_bytes > self.max_bytes`.
  5. **Oversized single chunk:** If `chunk.data.len() > self.max_bytes`, byte-cap eviction removes everything including that chunk, preserving the invariant `total_bytes() <= max_bytes` at all times.
  6. **Non-monotonic timestamps:** Never panics (`saturating_duration_since`).
- `snapshot(&self) -> Vec<u8>`: concatenates all buffered chunks in FIFO order without modifying or draining the buffer.
- `total_bytes(&self) -> usize`: O(1) counter always equal to the sum of `chunk.data.len()` in the buffer.
- `chunk_count(&self) -> usize` and `is_empty(&self) -> bool`.

**Acceptance Test Cases:**
- `new_buffer_is_empty`
- `push_and_snapshot_preserves_fifo_order`
- `ignores_empty_chunk`
- `evicts_chunks_older_than_max_duration`
- `keeps_chunk_at_exact_max_duration_boundary`
- `evicts_oldest_chunks_when_exceeding_max_bytes`
- `total_bytes_matches_sum_after_mixed_evictions`
- `oversized_single_chunk_preserves_max_bytes_invariant`
- `snapshot_does_not_drain_buffer`
- `non_monotonic_timestamp_does_not_panic`

---

### Slice 2: Error Model & Capture Abstraction (`src/error.rs`, `src/capture/mod.rs`)
**Tasks:**
- [x] **2.1** Create `src/error.rs` with `ClipazError` (`Display`, `Error`, `From<std::io::Error>`)
- [x] **2.2** Migrate `Config::validate` to return `Result<(), ClipazError>`
- [x] **2.3** Create `src/capture/mod.rs` with `CaptureBackend` trait
- [x] **2.4** Create `src/capture/fake.rs` (`FakeCaptureBackend`) for deterministic tests
- [x] **2.5** Run `/review` with Gemini Code Review and resolve findings
- [x] **2.6** Commit, push branch, and open a PR to `main`

**Specification:**
- `ClipazError` variants:
  - `InvalidConfig(String)`
  - `Io(std::io::Error)`
  - `CaptureStart(String)`
  - `CaptureStopped`
  - `EmptyBuffer`
  - `SaveFailed { exit_code: Option<i32>, stderr: String }`
- `CaptureBackend: Send`:
  - `fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError>` (`Ok(0)` signals EOF)
  - `fn stop(&mut self)` (also invoked on `Drop`)
- `FakeCaptureBackend`: yields scripted chunks/errors/EOF and flips an `Arc<AtomicBool>` flag when `stop()` or `Drop` runs.

**Acceptance Test Cases:**
- `error_display_messages_are_non_empty_and_clear`
- `io_error_converts_into_clipaz_error`
- `config_validate_returns_invalid_config_variant`
- `fake_capture_yields_scripted_chunks_then_eof`
- `fake_capture_propagates_injected_error`
- `fake_capture_marks_stopped_on_drop`

---

### Slice 3: Clip Saver (`src/saver.rs`)
**Tasks:**
- [x] **3.1** Define `ClipMetadata`, `ClipSaver` trait, and filename formatter
- [x] **3.2** Implement `FfmpegSaver` with atomic temp-file write and cleanup on failure
- [x] **3.3** Run `/review` with Gemini Code Review and resolve findings
- [x] **3.4** Commit, push branch, and open a PR to `main`

**Specification:**
- `ClipMetadata { pub path: PathBuf, pub bytes_written: u64 }`
- `ClipSaver: Send + Sync`:
  - `fn save(&self, mpegts_bytes: &[u8], output_dir: &Path) -> Result<ClipMetadata, ClipazError>`
- `FfmpegSaver` contract:
  1. Empty `mpegts_bytes` -> returns `Err(ClipazError::EmptyBuffer)` without touching disk or spawning a process.
  2. Ensures `output_dir` exists (`create_dir_all`).
  3. Final filename format: `clip_<YYYYMMDD_HHMMSS_mmm>.mp4` (pure helper).
  4. Writes to `<output_dir>/.clip_<...>.tmp.mp4`, then renames atomically to final `.mp4` on exit code 0.
  5. Spawns `ffmpeg` (configurable command/runner seam for tests) with:
     `-hide_banner -loglevel error -fflags +discardcorrupt -f mpegts -i pipe:0 -c copy -movflags +faststart <tmp_path>`
  6. Streams `mpegts_bytes` to stdin, closes stdin, waits for exit status.
  7. On spawn failure or non-zero exit: deletes temp file (if created) and returns `Err(ClipazError::SaveFailed { .. })` / `Err(ClipazError::Io(_))`. No partial `.mp4` left behind.

**Acceptance Test Cases:**
- `save_rejects_empty_bytes_without_creating_files`
- `save_creates_missing_output_directory`
- `filename_format_is_valid_and_sortable`
- `ffmpeg_args_include_mpegts_stdin_and_stream_copy`
- `successful_remux_renames_temp_file_to_final_mp4`
- `failed_remux_returns_save_failed_and_deletes_temp_file`
- `missing_binary_returns_error_and_leaves_no_partial_file`

---

### Slice 4: Runtime Coordinator (`src/app.rs`)
**Tasks:**
- [x] **4.1** Implement `App` spawning the capture reader thread with `Arc<Mutex<ClipBuffer>>`
- [x] **4.2** Implement `save_clip()`, `stats()`, terminal error reporting, and idempotent `shutdown()`
- [x] **4.3** Run `/review` with Gemini Code Review and resolve findings
- [x] **4.4** Commit, push branch, and open a PR to `main`

**Specification:**
- Background reader thread loops on `backend.read_chunk(...)`, pushing `Chunk { data, captured_at: Instant::now() }` into `ClipBuffer` until `shutdown` flag is set, EOF (`Ok(0)`), or `Err(_)`.
- `save_clip(&self) -> Result<ClipMetadata, ClipazError>`:
  1. Locks buffer mutex, calls `snapshot()`, **drops lock immediately**.
  2. If snapshot is empty, returns `Err(ClipazError::EmptyBuffer)` without stopping the reader thread.
  3. Calls `saver.save(&bytes, &config.output_dir)` outside the lock.
- `stats(&self) -> BufferStats { pub total_bytes: usize, pub chunk_count: usize }`.
- `shutdown(&mut self)`: signals stop, stops backend, joins reader thread cleanly. Safe to call multiple times (and on `Drop`).
- Unexpected backend error is stored and inspectable via `last_error(&self)` (never panics the main thread).

**Acceptance Test Cases:**
- `reader_thread_ingests_chunks_into_buffer`
- `save_clip_passes_snapshot_to_saver_and_returns_metadata`
- `save_clip_on_empty_buffer_returns_error_and_keeps_running`
- `save_clip_releases_buffer_lock_before_calling_saver`
- `shutdown_is_idempotent_and_joins_reader_thread`
- `backend_error_is_recorded_without_panicking`

---

### Slice 5: Test-Pattern Backend, CLI & E2E Smoke Test (`src/capture/test_pattern.rs`, `src/cli.rs`, `src/main.rs`)
**Tasks:**
- [x] **5.1** Implement pure CLI parser in `src/cli.rs` (`--duration`, `--max-mb`, `--fps`, `--bitrate`, `--output`, `--test-pattern`)
- [x] **5.2** Implement `TestPatternCapture` in `src/capture/test_pattern.rs` (pure `build_pipeline_args` + `gst-launch-1.0` child + `Drop` cleanup)
- [x] **5.3** Wire `src/main.rs` with terminal controls (`s` = save, `q` / `Ctrl+C` = quit) and concise status logs
- [x] **5.4** Add `#[ignore]` E2E integration test in `tests/e2e_test_pattern.rs` verifying a real playable `.mp4` via `ffprobe`
- [x] **5.5** Run `/review` with Gemini Code Review and resolve findings
- [x] **5.6** Commit, push branch, and open a PR to `main`

**Specification:**
- `build_pipeline_args(config: &Config) -> Vec<String>` builds a live `videotestsrc` -> H.264 (`key-int-max=<fps>`) -> `h264parse config-interval=-1` -> `mpegtsmux` -> `fdsink fd=1` pipeline.
- `TestPatternCapture::drop` kills and waits on `gst-launch-1.0` so no child process leaks.
- `parse_args<I, S>(args: I) -> Result<CliOptions, ClipazError>` validates flags and delegates to `Config::validate()`.
- E2E test records ~3s of test pattern, saves clip, confirms `.mp4` exists, is non-empty, and `ffprobe` reports a valid H.264 stream with duration > 0.

**Acceptance Test Cases:**
- `cli_uses_defaults_when_no_flags_passed`
- `cli_parses_all_supported_flags`
- `cli_rejects_unknown_flags_and_invalid_values`
- `test_pattern_pipeline_args_match_config`
- `[#[ignore]] e2e_records_test_pattern_and_saves_playable_mp4`

---

### Slice 6 (Phase B): Linux Live Capture Backend (`src/capture/linux_portal.rs`, `src/capture/linux.rs`)
**Tasks:**
- [x] **6.1** Add Linux-only deps (`ashpd`, `futures-lite`, `libc`, `signal-hook`) under `[target.'cfg(target_os = "linux")'.dependencies]`
- [x] **6.2** Implement `src/capture/linux_portal.rs` (`ScreenCastHandle`, `request_screen_cast()`)
- [x] **6.3** Implement `src/capture/linux.rs` (`build_linux_pipeline_args`, `pre_exec` `dup2` to fd 3, `CaptureBackend`, `Drop` cleanup)
- [x] **6.4** Wire `SIGUSR1` trigger (`pkill -USR1 clipaz`) in `src/main.rs` on Linux
- [x] **6.5** Complete manual KDE Wayland live verification checklist
- [x] **6.6** Run `/review` with Gemini Code Review and resolve findings
- [x] **6.7** Commit, push branch, and open a PR to `main`

**Specification:**
- `build_linux_pipeline_args(node_id: u32, fd: i32, config: &Config) -> Vec<String>` produces:
  `pipewiresrc fd=<fd> path=<node_id> do-timestamp=true ! vapostproc ! vah264enc bitrate=<kbps> key-int-max=<fps> ! h264parse config-interval=-1 ! mpegtsmux ! fdsink fd=1`
- `pre_exec` safely duplicates PipeWire `OwnedFd` onto fd 3 with `FD_CLOEXEC` cleared; `unsafe` block is kept minimal and documented.
- `Drop` kills/reaps `gst-launch-1.0` and drops `ScreenCastHandle`.
- `SIGUSR1` triggers `app.save_clip()` without blocking the signal handler.

**Acceptance Test Cases & Manual Verification:**
- `linux_pipeline_args_bind_pipewire_fd_and_node_id`
- `linux_pipeline_args_include_keyframe_and_header_intervals`
- Manual KDE Wayland checks:
  - [x] Portal picker opens and starts capture cleanly
  - [x] 2+ minutes running -> flat RSS RAM (capped at `max_buffer_bytes`) and low CPU (VA-API active)
  - [x] `pkill -USR1 clipaz` writes a smoothly playable `.mp4`
  - [x] `Ctrl+C` exits cleanly with no leftover `gst-launch-1.0` processes
