# clipaz

A lightweight replay-buffer screen recorder for Windows and Linux. `clipaz` keeps a rolling in-memory buffer of the last 30 seconds (configurable) of your desktop and saves it to an `.mp4` clip on demand.

## Requirements

### Windows (Windows 10/11)

- **FFmpeg 6.0 or newer** (required for `ddagrab` desktop capture).
  1. Download a Windows build of FFmpeg (for example, from [gyan.dev](https://www.gyan.dev/ffmpeg/builds/) or [BtbN](https://github.com/BtbN/FFmpeg-Builds/releases), or install via `winget install Gyan.FFmpeg`).
  2. Either place `ffmpeg.exe` in the same folder as `clipaz.exe` or add its `bin` folder to your system `PATH`.

`clipaz` automatically probes hardware H.264 encoders (`h264_nvenc`, `h264_amf`, `h264_qsv`) and falls back to `libx264` if none is available.

### Linux (KDE Wayland)

- PipeWire + XDG Desktop Portal (ScreenCast)
- GStreamer (`gst-launch-1.0`) with VA-API H.264 plugins (`pipewiresrc`, `vapostproc`, `vah264enc`, `h264parse`, `mpegtsmux`, `fdsink`)
- `ffmpeg` on `PATH` (used to remux saved clips to `.mp4`)

## Run

### Windows

1. Download `clipaz.exe`:
   - From the latest [GitHub Release](https://github.com/TovCrowe/clipaz/releases) when available, or
   - From the latest passing run on the [Rust CI workflow](https://github.com/TovCrowe/clipaz/actions/workflows/rust.yml) under **Artifacts** (`clipaz-windows` — requires signing in to GitHub, downloads as a `.zip` containing `clipaz.exe`, and expires after GitHub's artifact retention period), or
   - Build from source with `cargo build --release`.
2. Make sure `ffmpeg.exe` is beside `clipaz.exe` or on `PATH`.
3. Double-click `clipaz.exe`. Recording starts automatically. If Windows shows a SmartScreen warning (the exe is not signed), choose **More info → Run anyway**.
4. Minimize the window and play or work normally.
5. Press **`Ctrl+F10`** (or click **Save clip**) to save the rolling buffer to `<Videos>\clipaz\clip_<timestamp>.mp4`. Windows plays a system confirmation sound on save and an error sound if saving fails.
6. Adjust length, FPS, quality, monitor index, hotkey, or output folder in the window and click **Apply**. Settings are saved automatically across restarts.

### Linux

1. Build and run with `cargo run --release` (or run the compiled `clipaz` binary).
2. Choose a screen in the system ScreenCast portal dialog.
3. On the first launch, your desktop may also ask you to allow the **Save replay clip** shortcut. `Ctrl+F10` is suggested; you can pick another key.
4. Press the shortcut (or click **Save clip**) to save the rolling buffer. It works while the window is minimized.
5. To change the key, click **Configure…** in the window, or use your desktop's shortcut settings.

The shortcut needs a desktop with the `GlobalShortcuts` portal, such as KDE Plasma, and an `xdg-desktop-portal` recent enough to register app IDs. If the window says the hotkey is unavailable, hover over the message for the reason, and bind this command to a key in your desktop settings instead:

```sh
pkill -USR1 clipaz
```

At startup, `clipaz` writes `io.github.TovCrowe.clipaz.desktop` to `~/.local/share/applications` (or `$XDG_DATA_HOME/applications`). The portal needs it to recognize the app, and it also adds `clipaz` to your application menu. Delete the file if you remove `clipaz`.

## Known limits (v0.2)

- No audio.
- Changing any setting except the hotkey, or Windows interrupting capture (lock screen, UAC prompts, resolution changes), empties the buffer.
- Only monitors attached to the main graphics adapter can be recorded.
- On Linux, the screen picker opens on every launch.
- FFmpeg is a separate download.
