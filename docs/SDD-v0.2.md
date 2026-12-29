# clipaz v0.2: GUI and Windows

> **Status:** Active. Follows the v0.1 MVP (slices 0–6, merged).

v0.1 is a Linux command-line replay buffer. v0.2 turns it into a windowed app that also runs on Windows.

**Done means:** on Windows 10/11 you open `clipaz.exe`, play a game, press a hotkey, and the last 30 seconds are an `.mp4` in your Videos folder.

## 1. Scope

**In**
- Windows screen capture through `ffmpeg.exe`.
- One window: status, save button, settings. It replaces the CLI on both systems.
- A global save hotkey on Windows, with a sound to confirm the save.
- Settings that survive a restart.

**Out**

| Left out | Why |
|---|---|
| System tray | Minimising the window is enough; recording continues. |
| Desktop notifications | Windows mutes them during fullscreen games. A sound works there. |
| CLI flags, `--headless` | The GUI replaces them. |
| Config file format | `eframe` already stores settings. |
| Key-recorder widget | A text field (`Ctrl+F10`) does the job. |
| Monitor names and list | A monitor number does the job. |
| New Linux features (portal hotkeys, remembered screen choice) | Linux gets the new window and keeps its current capture and `SIGUSR1` save. |
| Audio | Its own version. |

## 2. Design

```text
hotkey / SIGUSR1 ─┐
                  ├─ Command ─► engine thread ─ owns ─► App (v0.1: reader thread + buffer + saver)
window ───────────┘                 │
   ▲                                │
   └──────────── Status ◄───────────┘
```

**One engine thread owns everything that can block:** starting capture, saving, restarting. The window only sends commands and draws the latest status. Two reasons:
- `eframe` does not run UI code while the window is hidden, so a hotkey handled in the UI would do nothing in-game.
- Saves run one after another on this thread, so no separate save worker, queue or callback is needed. The reader thread keeps buffering during a save.

**Files**

| File | Change |
|---|---|
| `src/capture/windows.rs` | New: FFmpeg arguments, encoder choice, `WindowsCapture` |
| `src/settings.rs` | New: what the user can change, and conversion to `Config` |
| `src/engine.rs` | New: engine thread, `Command`, `Status` |
| `src/gui.rs` | New: the window |
| `src/hotkey.rs` | New, Windows only |
| `src/app.rs` | Add `is_capturing()` |
| `src/capture/mod.rs`, `src/saver.rs` | Hide child console windows on Windows |
| `src/main.rs` | Reduced to startup and the `SIGUSR1` watcher |
| `src/cli.rs` | Deleted |

`buffer.rs`, `config.rs`, `error.rs` and the Linux capture files stay as they are.

**New dependencies:** `eframe` (with `persistence`), `serde`, `dirs`, `rfd`. Windows only: `global-hotkey`, `windows-sys`.

## 3. Rules

The hard invariants in [the review rubric](../.gemini/thermo-nuclear-review.md) still apply. v0.2 adds three:

1. **The UI thread never waits** on capture, FFmpeg or a save. The folder picker is the only blocking call allowed.
2. **No console windows:** every child process on Windows is spawned with `CREATE_NO_WINDOW`.
3. **Both systems stay green:** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass on Linux and Windows.

Each slice is one branch and one PR, written test-first, and leaves a working app.

## 4. Slices

### Slice 7: Windows capture

At the end, the existing CLI records and saves clips on Windows.

**Tasks**
- [ ] 7.1 Run CI on `ubuntu-latest` and `windows-latest` with the checks from rule 3
- [ ] 7.2 Add `CREATE_NO_WINDOW` in `ChildStream` and `ProcessCommandRunner`
- [ ] 7.3 Implement `build_args`, `pick_encoder` and `WindowsCapture`
- [ ] 7.4 Use `WindowsCapture` in `main.rs` on Windows
- [ ] 7.5 Point the review rubric at this file instead of `SDD.md`

**Spec**

`build_args(encoder, monitor, &Config) -> Vec<String>` is pure and compiled on every system, so Linux CI tests it too:

```text
-hide_banner -loglevel error
-f lavfi -i ddagrab=output_idx=<monitor>:framerate=<fps>,hwdownload,format=bgra
-vf format=nv12
-c:v <encoder> -b:v <kbps>k -g <fps> -bsf:v dump_extra
-f mpegts pipe:1
```

- `-g <fps>` gives one keyframe per second, and `dump_extra` puts the stream headers on each one. Together they let a buffer that starts mid-stream still become a playable file.
- `libx264` also gets `-preset veryfast`, to keep up in real time.
- All encoders share this one pipeline. It copies frames through main memory, which costs some CPU. Optimise only if the check below fails.

`pick_encoder(works: impl FnMut(&str) -> bool) -> &'static str`
- Returns the first of `h264_nvenc`, `h264_amf`, `h264_qsv` that works, otherwise `libx264`.
- "Works" means a five-frame test encode exits with 0. `ffmpeg -encoders` is not enough: it lists what was compiled in, including NVIDIA encoders on machines with no NVIDIA card.
- The result is kept until the app closes.

`WindowsCapture::start(&Config, monitor)`
- Runs `ffmpeg`. Rust on Windows looks beside `clipaz.exe` before `PATH`, so no lookup code is needed.
- If FFmpeg cannot be run, the error says to put `ffmpeg.exe` next to `clipaz.exe`.
- FFmpeg's stderr goes to `%TEMP%\clipaz-ffmpeg.log`, truncated on each start. If FFmpeg exits without being asked to, `read_chunk` returns `CaptureStart` with the log's last line.

Requires FFmpeg 6.0 or newer, the first version with `ddagrab`.

**Tests**
- `args_contain_monitor_fps_bitrate_and_encoder`
- `args_set_one_second_keyframes_and_repeat_headers`
- `only_libx264_gets_a_preset`
- `pick_encoder_returns_first_working_in_order`
- `pick_encoder_falls_back_to_libx264`
- `unexpected_exit_reports_last_log_line`

**Check on a Windows PC**
- [ ] `s` saves a clip that plays smoothly from start to end
- [ ] After 5 minutes memory is flat, and clipaz plus FFmpeg stay under 10% CPU at 1080p60
- [ ] Quitting leaves no `ffmpeg.exe` running

---

### Slice 8: Settings and engine

At the end, all app behaviour exists and is tested without a window.

**Tasks**
- [ ] 8.1 Add `Settings` and `to_config`
- [ ] 8.2 Add `App::is_capturing()`: false once the reader thread has ended, for any reason
- [ ] 8.3 Implement the engine

**Spec**

`Settings`

| Field | Default | Range in the window |
|---|---|---|
| `duration_secs` | 30 | 5–120 |
| `fps` | 60 | 15–144 |
| `bitrate_mbps` | 12 | 2–50 |
| `monitor` | 0 | 0–9 |
| `output_dir` | `<Videos>/clipaz`, or `clips` if there is no Videos folder | – |
| `hotkey` | `Ctrl+F10` | – |

- The memory cap is not a setting. `to_config` sets it to twice the expected size (`duration × bitrate`), so it only acts as a safety limit.
- The default is not `Alt+F10`, because NVIDIA's own replay feature uses it.

Engine

```rust
enum Command { Start(Settings), Stop, Save, Quit }
enum State   { Stopped, Starting, Recording, Reconnecting, Failed(String) }
struct Status { state: State, buffered_bytes: usize, last_save: Option<Result<PathBuf, String>> }
```

- The logic is two plain methods, `handle(Command)` and `tick(now: Instant)`. The thread only calls them: `handle` on each command, `tick` every 500 ms. Tests call them directly, with no threads or sleeping.
- It receives two functions: one that starts an `App` from `Settings` (tests pass a fake) and one that is called after each status change or save.
- `Start` replaces any running capture. The old buffer is lost.
- `Starting` becomes `Recording` when the first bytes arrive.
- `Save` with nothing buffered, or a failed save, sets `last_save` to an error. Recording continues.
- `Quit` stops capture and ends the thread. The FFmpeg process is gone before the app exits.

When capture ends by itself:

| Situation | Result |
|---|---|
| Before any bytes arrived, after `Start` | `Failed(reason)`. A wrong monitor number or bad driver will not fix itself. |
| While recording, on Windows | `Reconnecting`. Try again every 2 seconds until bytes arrive, or until `Stop` or `Start`. |
| While recording, on Linux | `Failed(reason)`. Restarting would reopen the screen picker. |

Reconnecting is required, not a nicety: `ddagrab` exits whenever Windows takes the screen away, which includes the lock screen, UAC prompts, resolution changes and some fullscreen switches.

**Tests**
- `memory_cap_is_twice_expected_size`
- `is_capturing_turns_false_after_eof_and_after_error`
- `start_becomes_recording_on_first_bytes`
- `capture_ending_before_first_bytes_fails`
- `capture_ending_while_recording_reconnects_every_two_seconds`
- `capture_ending_while_recording_fails_when_reconnect_is_off`
- `stop_cancels_reconnecting`
- `save_reports_path_and_failed_save_keeps_recording`
- `start_replaces_running_capture`

---

### Slice 9: The window

At the end, clipaz is a GUI app on both systems and the CLI is gone.

**Tasks**
- [ ] 9.1 Implement `gui.rs`
- [ ] 9.2 Reduce `main.rs` to startup, keep the `SIGUSR1` watcher (it now sends `Save`), and delete `cli.rs`
- [ ] 9.3 Set `windows_subsystem = "windows"` so no console opens

**Spec**

```text
┌ clipaz ──────────────────────────────┐
│ ● Recording          43 MB  [ Stop ] │
│                                      │
│ [            Save clip             ] │
│ Saved clip_20270103_201502_114.mp4   │
│                                      │
│ Length    [ 30 s ]   FPS   [ 60 ]    │
│ Quality   [ 12 Mbps] Monitor [ 0 ]   │
│ Hotkey    [ Ctrl+F10 ]               │
│ Folder    C:\Users\me\Videos\clipaz  │
│           [ Change… ] [ Open ]       │
│                          [ Apply ]   │
└──────────────────────────────────────┘
```

- Recording starts when the app opens.
- Stop becomes Start when not recording. Save clip is disabled when nothing is buffered.
- `Failed` and `Reconnecting` show their reason or status in place of "Recording". A failed save shows its error where the file name goes.
- Apply is enabled when something changed. It stores the settings and sends `Start`.
- Closing the window sends `Quit` and waits for the engine to finish.
- Settings are stored through `eframe`. If they are missing or unreadable, defaults are used.
- Monitor and Hotkey are hidden on Linux, where the portal picks the screen and `SIGUSR1` triggers the save.

**Tests**
- `settings_survive_a_round_trip`
- `missing_settings_fields_use_defaults`

The window holds no logic worth unit testing; behaviour is covered in slice 8.

**Check on Windows and on KDE Wayland**
- [ ] First launch records with no setup (Linux: after choosing a screen)
- [ ] Changed settings are still there after a restart
- [ ] The window stays responsive during a save
- [ ] Windows: no console window ever appears
- [ ] Linux: `pkill -USR1 clipaz` saves while the window is minimised

---

### Slice 10: Hotkey, sound and release

At the end, v0.2.0 can be handed to someone else.

**Tasks**
- [ ] 10.1 Register the hotkey and send `Save` when it is pressed
- [ ] 10.2 Play a Windows system sound on save, and a different one on failure
- [ ] 10.3 Upload `clipaz.exe` from the Windows CI job
- [ ] 10.4 Write a short `README.md` (install FFmpeg, run, known limits) and set the version to 0.2.0

**Spec**
- `global-hotkey` parses the text field and registers the key. Create its manager on the UI thread, because it needs that thread's Windows event loop.
- Its event handler sends `Save` straight to the engine and never goes through the UI. React to `Pressed` only.
- Apply registers the new hotkey. If it is invalid or already taken, show the error beside the field, keep the old hotkey, and keep recording.
- The sound comes from `MessageBeep`, called from the engine's "something changed" function.

**Tests**
- `[windows] default_hotkey_is_valid`

**Check on a Windows PC**
- [ ] The hotkey saves with a sound while clipaz is minimised and a fullscreen game has focus
- [ ] A hotkey used by another app shows an error, and the old one still works
- [ ] After Win+L and unlocking, recording resumes by itself
- [ ] A monitor number that does not exist shows an error, not a restart loop

## 5. Known limits

Accepted for v0.2 and listed in the README:
- No audio.
- Changing settings, or Windows interrupting capture, empties the buffer.
- Only monitors attached to the main graphics adapter can be recorded.
- On Linux the screen picker opens on every launch.
- FFmpeg is a separate download.
