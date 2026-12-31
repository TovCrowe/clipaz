# clipaz v0.2: GUI and Windows

> **Status:** Completed (slices 7–11, merged). Follows the v0.1 MVP (slices 0–6, merged); succeeded by [v0.3](SDD-v0.3.md). All implementation tasks below are merged; manual desktop check boxes were not tracked in-file.

v0.1 is a Linux command-line replay buffer. v0.2 turns it into a windowed app that also runs on Windows.

**Done means:** on Windows 10/11 you open `clipaz.exe`, play a game, press a hotkey, and the last 30 seconds are an `.mp4` in your Videos folder.

## 1. Scope

**In**
- Windows screen capture through `ffmpeg.exe`.
- One window: status, save button, settings. It replaces the CLI on both systems.
- A global save hotkey on Windows (with a sound to confirm the save) and on Linux via the XDG `GlobalShortcuts` portal (keeping `SIGUSR1` as a fallback).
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
| Remembered Linux screen choice | On Linux, the screen picker still opens on every launch. |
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
| `src/engine.rs` | New: engine thread, `Command`, `Status`, `Event` |
| `src/gui.rs` | New: the window |
| `src/hotkey.rs` | New, Windows only |
| `src/hotkey_linux.rs` | New, Linux only: XDG `GlobalShortcuts` portal watcher |
| `src/app.rs` | Add `is_capturing()` |
| `src/capture/mod.rs`, `src/saver.rs` | Hide child console windows on Windows |
| `src/main.rs` | Reduced to startup, the Linux signal watcher and a clean exit |
| `src/cli.rs` | Deleted |

`buffer.rs`, `config.rs`, `error.rs` and the Linux capture files stay as they are.

**New dependencies:** `eframe` (with `persistence`), `serde`, `dirs`, `rfd`. Linux enables the `global_shortcuts` feature on the existing `ashpd` dependency. Windows only: `global-hotkey`, and `windows-sys` for `MessageBeep` only (`CREATE_NO_WINDOW` needs just the standard library).

## 3. Rules

The hard invariants in [the review rubric](../.gemini/thermo-nuclear-review.md) still apply. v0.2 adds three:

1. **The UI thread never waits** on capture, FFmpeg or a save while the window is open. The folder picker is the only blocking call allowed.
2. **No console windows:** from slice 9 on, every child process on Windows is spawned with `CREATE_NO_WINDOW`.
3. **Both systems stay green:** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass on Linux and Windows.

Each slice is one branch and one PR, written test-first, and leaves a working app.

## 4. Slices

### Slice 7: Windows capture

At the end, the existing CLI records and saves clips on Windows.

**Tasks**
- [x] 7.1 Run CI on `ubuntu-latest` and `windows-latest` with the checks from rule 3
- [x] 7.2 Implement `build_args`, `probe_args`, `pick_encoder` and `WindowsCapture`
- [x] 7.3 Use `WindowsCapture` in `main.rs` on Windows, always with monitor 0 (choosing one comes with the window)
- [x] 7.4 Point the review rubric at this file instead of `SDD.md`, and at its **Spec**, **Tests** and **Check** sections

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
- "Works" means a five-frame test encode (`probe_args(encoder)`, also pure) exits with 0 within 5 seconds. A probe that takes longer is killed and counts as not working. `ffmpeg -encoders` is not enough: it lists what was compiled in, including NVIDIA encoders on machines with no NVIDIA card.
- The result is kept until the app closes.

`WindowsCapture::start(&Config, monitor)`
- Runs `ffmpeg`. Rust on Windows looks beside `clipaz.exe` before `PATH`, so no lookup code is needed.
- If FFmpeg cannot be run, the error says to put `ffmpeg.exe` next to `clipaz.exe`.
- FFmpeg's stderr goes to `%TEMP%\clipaz-ffmpeg-<process id>.log`, so two running copies of clipaz don't share a file. If FFmpeg exits without being asked to, `read_chunk` returns `CaptureStart` with the log's last line. The log is deleted when capture is dropped.

Requires FFmpeg 6.0 or newer, the first version with `ddagrab`.

**Tests**
- `args_contain_monitor_fps_bitrate_and_encoder`
- `args_set_one_second_keyframes_and_repeat_headers`
- `only_libx264_gets_a_preset`
- `probe_args_encode_five_frames_to_null_output`
- `pick_encoder_returns_first_working_in_order`
- `pick_encoder_falls_back_to_libx264`
- `probe_that_times_out_is_killed_and_does_not_work`
- `unexpected_exit_reports_last_log_line`

**Check on a Windows PC**
- [ ] `s` saves a clip that plays smoothly from start to end
- [ ] After 5 minutes memory is flat, and clipaz plus FFmpeg stay under 10% CPU at 1080p60
- [ ] Quitting leaves no `ffmpeg.exe` running

---

### Slice 8: Settings and engine

At the end, all app behaviour exists and is tested without a window.

**Tasks**
- [x] 8.1 Add `Settings` and `to_config`
- [x] 8.2 Add `App::is_capturing()`: false once the reader thread has ended, for any reason
- [x] 8.3 Implement the engine

**Spec**

`Settings`

| Field | Default | Range |
|---|---|---|
| `duration_secs` | 30 | 5–120 |
| `fps` | 60 | 15–144 |
| `bitrate_mbps` | 12 | 2–50 |
| `monitor` | 0 | 0–9 |
| `output_dir` | `<Videos>/clipaz`, or `clips` if there is no Videos folder | – |
| `hotkey` | `Ctrl+F10` | – |

- The window only offers values in range, and stored settings are clamped to the same ranges when loaded, because they may be old or edited.
- The memory cap is not a setting. `to_config` sets it to twice the expected size (`duration × bitrate`), so it only acts as a safety limit. At the defaults that is 90 MB for about 45 MB of video; at the maximum settings, 1.5 GB for about 750 MB. A save briefly needs a second copy of the buffer.
- The default is not `Alt+F10`, because NVIDIA's own replay feature uses it.

Engine

```rust
enum Command { Start(Settings), Stop, Save, Quit }
enum State   { Stopped, Starting, Recording, Reconnecting(String), Failed(String) }
struct Status { state: State, buffered_bytes: usize, last_save: Option<Result<PathBuf, String>> }
enum Event   { Changed, Saved, SaveFailed }
```

- The logic is two plain methods, `handle(Command)` and `tick(now: Instant)`. The thread only calls them: `handle` on each command, `tick` every 500 ms. Tests call them directly, with no threads or sleeping.
- It receives three things: a function that starts an `App` from `Settings` (tests pass a fake), a function to call with each `Event`, and `reconnect: bool`, which `main` sets to true on Windows and false on Linux.
- Every save sends exactly one `Saved` or `SaveFailed`. Every other status change sends `Changed`.
- `Start` stops any running capture before starting the new one. The old buffer is lost.
- `Starting` becomes `Recording` when the first bytes arrive.
- `Save` works in every state and saves whatever is buffered. With nothing buffered, or if the save fails, `last_save` is set to an error. The state does not change.
- While `Reconnecting`, the old buffer can still be saved until the first retry, 2 seconds later, replaces it.
- `Quit` finishes a save already in progress, stops capture and its child process, and ends the thread.

When capture ends by itself:

| Situation | Result |
|---|---|
| The start function returns an error, at any time | `Failed(reason)`. For example, FFmpeg is missing. This also ends `Reconnecting`. |
| Before any bytes arrived, after `Start` | `Failed(reason)`. A wrong monitor number or bad driver will not fix itself. |
| While recording, with `reconnect` on (Windows) | `Reconnecting(reason)`. Try again every 2 seconds until bytes arrive, or until `Stop` or `Start`. |
| While recording, with `reconnect` off (Linux) | `Failed(reason)`. Restarting would reopen the screen picker. |

Reconnecting is required, not a nicety: `ddagrab` exits whenever Windows takes the screen away, which includes the lock screen, UAC prompts, resolution changes and some fullscreen switches. Retries have no limit on purpose, since a screen can stay locked for hours. Each one is cheap (the encoder is already chosen), and the window shows the reason and a Stop button.

**Tests**
- `memory_cap_is_twice_expected_size`
- `loaded_settings_are_clamped_to_range`
- `is_capturing_turns_false_after_eof_and_after_error`
- `start_becomes_recording_on_first_bytes`
- `capture_ending_before_first_bytes_fails`
- `capture_ending_while_recording_reconnects_every_two_seconds`
- `capture_ending_while_recording_fails_when_reconnect_is_off`
- `start_error_while_reconnecting_fails`
- `save_while_reconnecting_uses_old_buffer_until_retry`
- `stop_cancels_reconnecting`
- `save_reports_path_and_failed_save_keeps_recording`
- `each_save_sends_one_saved_or_save_failed_event`
- `start_replaces_running_capture`
- `quit_while_recording_stops_capture`
- `quit_while_reconnecting_stops_retrying`

---

### Slice 9: The window

At the end, clipaz is a GUI app on both systems and the CLI is gone.

**Tasks**
- [x] 9.1 Implement `gui.rs`
- [x] 9.2 Reduce `main.rs`, keep the Linux signal watcher, and delete `cli.rs`
- [x] 9.3 Set `windows_subsystem = "windows"`, and `CREATE_NO_WINDOW` on every child process (capture, encoder probe, save)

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
- Stop becomes Start when `Stopped` or `Failed`. Save clip is disabled when nothing is buffered.
- `Failed` and `Reconnecting` show their reason in place of "Recording". A failed save shows its error where the file name goes.
- Apply is enabled when something changed. It stores the settings, and sends `Start` if anything other than the hotkey changed.
- Closing the window closes it at once. `main` then sends `Quit` and waits for the engine, so nothing on screen freezes. It waits as long as a save needs. Only if capture is still `Starting` does it give up after 20 seconds, because an open Linux screen picker could block the engine forever.
- On Linux, `SIGUSR1` sends `Save`. `SIGINT` and `SIGTERM` close the window, so `Ctrl+C`, `pkill` and logging out take the same clean exit.
- Settings are stored through `eframe`. If they are missing or unreadable, defaults are used.
- Monitor is hidden on Linux, where the portal picks the screen. The editable Hotkey text field is Windows-only; Slice 11 adds the Linux portal hotkey row.

**Tests**
- `settings_survive_a_round_trip`
- `missing_settings_fields_use_defaults`

The window holds no logic worth unit testing; behaviour is covered in slice 8.

**Tests removed with the CLI**

| Removed | Why |
|---|---|
| All five `cli_*` tests, `parse_os_args_rejects_non_utf8_without_panicking` | There are no arguments left to parse. |
| `interactive_loop_*`, `control_loop_*`, `stdin_mode_*` | There is no terminal input left. Slice 8 tests cover saving, empty buffers, failed saves and capture errors. |

`map_signal_*` and `sigusr1_triggers_save_clip_without_blocking` stay, adapted to the new commands.

**Check on Windows and on KDE Wayland**
- [ ] First launch records with no setup (Linux: after choosing a screen)
- [ ] Changed settings are still there after a restart
- [ ] The window stays responsive during a save
- [ ] Windows: no console window ever appears
- [ ] Linux: `pkill -USR1 clipaz` saves while the window is minimised
- [ ] Linux: `pkill clipaz` and `Ctrl+C` leave no `gst-launch-1.0` running
- [ ] Closing the window during a save still produces a playable clip

---

### Slice 10: Hotkey, sound and release

At the end, v0.2.0 can be handed to someone else.

**Tasks**
- [x] 10.1 Register the hotkey and send `Save` when it is pressed
- [x] 10.2 Play a Windows system sound on save, and a different one on failure
- [x] 10.3 Upload `clipaz.exe` from the Windows CI job
- [x] 10.4 Write a short `README.md` (install FFmpeg, run, known limits) and set the version to 0.2.0

**Spec**
- `global-hotkey` parses the text field and registers the key. Create its manager on the UI thread, because it needs that thread's Windows event loop. That loop should keep running while the window is minimised; if the check below shows otherwise, move the manager to its own thread with a small message loop.
- Its event handler sends `Save` straight to the engine and never goes through the UI. React to `Pressed` only.
- Apply calls `rebind`, which registers the new hotkey first and removes the old one only if that worked. If the new one is invalid or already taken, show the error beside the field, and keep and store the old hotkey. Other changed settings still apply.
- `rebind` receives its register and unregister steps as functions, so tests need no real hotkeys.
- The sound comes from `MessageBeep`, called on the engine's `Saved` and `SaveFailed` events.

**Tests**
These run in the Windows CI job:
- `default_hotkey_is_valid`
- `rebind_switches_to_the_new_hotkey`
- `rebind_keeps_old_hotkey_when_new_one_is_invalid`
- `rebind_keeps_old_hotkey_when_new_one_is_taken`

**Check on a Windows PC**
- [ ] The hotkey saves with a sound while clipaz is minimised and a fullscreen game has focus
- [ ] A hotkey used by another app shows an error, and the old one still works
- [ ] After Win+L and unlocking, recording resumes by itself
- [ ] A monitor number that does not exist shows an error, not a restart loop

---

### Slice 11: Linux portal hotkey

Planned follow-up: only this spec is part of the Slice 10 PR. The code gets its own branch and PR, and is not in the 0.2.0 release.

At the end, Linux (KDE Wayland and other desktops supporting `org.freedesktop.portal.GlobalShortcuts`) has a built-in global save hotkey without requiring manual `pkill -USR1 clipaz` setup.

**Tasks**
- [x] 11.1 Install the desktop entry and register the app ID with the portal
- [x] 11.2 Enable `global_shortcuts` on `ashpd` and implement `src/hotkey_linux.rs`
- [x] 11.3 Wire the portal hotkey watcher in `src/main.rs` and display/configure the shortcut in `src/gui.rs` on Linux
- [x] 11.4 Update `README.md` with Linux portal hotkey behaviour and the desktop entry it installs (keeping `SIGUSR1` documented as fallback)

**Spec**
- `src/hotkey_linux.rs` opens an `org.freedesktop.portal.GlobalShortcuts` session on a dedicated background thread using `futures_lite::future::block_on` (never blocking the UI thread).
- **App ID:** the portal stores shortcuts per app, and `xdg-desktop-portal` 1.21 and newer refuses a session without an app ID. A binary started from a terminal has none, or gets the terminal's, so clipaz registers `io.github.TovCrowe.clipaz` itself:
  1. Write `io.github.TovCrowe.clipaz.desktop` to `$XDG_DATA_HOME/applications` (default `~/.local/share/applications`) if it is missing or its content differs. Registration fails without this file. `Exec` is the quoted absolute path of the running binary, because the portal ignores an entry whose program it cannot find. A path containing `%` is reported as `Unavailable`, because GLib cannot find such a program. The entry is written once per launch, not again after a portal restart.
  2. Open a D-Bus connection used only by the hotkey, and call `ashpd::register_host_app_with_connection` on it before any other portal call. The portal fixes a connection's app ID at its first call, so sharing `ashpd`'s global connection would race with screen capture.
  3. If registration fails, retry for up to 2 seconds, since the portal may not have noticed a new file yet. If it still fails, the status is `Unavailable`; never continue without the app ID. A registration or session call that gets no reply within 5 seconds also ends in `Unavailable`; only the bind dialog, which waits for the user, has no time limit.
- The window's own app ID stays `clipaz`, because `eframe` uses it to find the saved settings. The desktop entry sets `StartupWMClass=clipaz` to match it.
- The shortcut uses ID `"save-clip"`, description `"Save replay clip"`, and preferred trigger `"CTRL+F10"` (XDG Shortcuts syntax).
- Every launch creates a session, subscribes to `Activated`, `ShortcutsChanged`, the session's `Closed` and the portal's bus name owner, then calls `BindShortcuts` exactly once. The status comes from its response.
- `ListShortcuts` is not used to skip binding: it also returns shortcuts from earlier sessions, which are not active until bound again. Rebinding does not repeat the dialog on KDE, which only asks about shortcut IDs it has not seen for this app ID, and it keeps a trigger the user has changed.
- If the portal restarts, its sessions are gone without a `Closed` signal. When its bus name changes owner, the status returns to `Binding` and the watcher registers and binds again on a new connection.
- When the portal emits `Activated` for `"save-clip"`, the watcher sends `Command::Save` straight to the engine and never goes through the UI. Unknown shortcut IDs are ignored.
- When the portal emits `ShortcutsChanged`, the watcher updates its shared `LinuxHotkeyStatus` and requests a UI repaint.
- `LinuxHotkeyStatus` is one of `Binding`, `Bound { trigger: Option<String>, can_configure: bool, configure_error: Option<String> }`, or `Unavailable(String)`. If the portal is absent, registration or binding fails, or the user declines the dialog, startup still succeeds, status becomes `Unavailable`, and `SIGUSR1` continues to work.
- In `src/gui.rs` on Linux, the Hotkey row displays the active trigger description (e.g. `Ctrl+F10`, or `Not set` when bound with an empty trigger) or the `Unavailable` fallback note. When `can_configure` is true (portal version >= 2), a **Configure…** button sends a non-blocking request to the background thread to call `ConfigureShortcuts`, and a failure is shown in the row; on v1 portals, show a short hint to change it in System Settings.
- Closing the window signals the watcher to stop and closes the portal session cleanly without hanging exit.
- Helpers (`desktop_entry`, `start_shortcuts`, `status_from_shortcuts`, `dispatch_activation`) take injectable closures / plain data so unit tests need no live D-Bus portal.

**Tests**
These run in the Linux CI job:
- `app_id_is_accepted_by_ashpd`
- `desktop_entry_quotes_absolute_exec_path_and_sets_wm_class`
- `start_registers_app_id_before_creating_session`
- `start_does_not_create_session_when_registration_fails`
- `start_binds_even_when_shortcut_was_bound_in_an_earlier_session`
- `start_reports_unavailable_when_bind_fails`
- `status_from_shortcuts_reports_bound_trigger_or_not_set`
- `dispatch_activation_sends_save_only_for_save_clip_id`
- `stop_ends_a_watcher_whose_setup_never_completes`
- `portal_restart_binds_again_but_failure_does_not`
- `session_end_tells_a_restart_from_a_closed_session`
- `retry_repeats_errors_until_the_deadline`
- `retry_gives_up_when_the_portal_never_replies`
- `configure_is_supported_from_portal_version_2`
- `configure_error_is_shown_on_a_bound_hotkey_and_cleared`

**Check on KDE Wayland**
- [ ] Pressing the bound shortcut saves a clip while clipaz is minimised and another app or fullscreen game has focus
- [ ] After restarting clipaz, pressing the shortcut still saves a clip, and the bind dialog does not appear again
- [ ] Both checks above pass when clipaz is started with `cargo run --release` from a terminal, and System Settings lists the shortcut under clipaz, not the terminal
- [ ] Clicking **Configure…** (or changing the shortcut in KDE System Settings) updates the displayed hotkey live
- [ ] `pkill -USR1 clipaz` still saves as a fallback
- [ ] Closing the window exits cleanly with no hanging background thread

## 5. Known limits

Accepted for v0.2 and listed in the README:
- No audio.
- Changing any setting except the hotkey, or Windows interrupting capture, empties the buffer.
- Only monitors attached to the main graphics adapter can be recorded.
- On Linux the screen picker opens on every launch.
- FFmpeg is a separate download.
